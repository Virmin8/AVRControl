//! Audio keep-alive: plays an inaudible signal to the receiver's audio
//! output so the HDMI audio link never goes idle. Without it the PC stops
//! sending audio when nothing plays, and the receiver drops the first
//! second or so of the next sound while it locks onto the stream again.
//!
//! The signal is a ±1 LSB (16-bit) square wave at 1 Hz rather than digital
//! silence, because some drivers and receivers treat all-zero audio as no
//! audio at all.
//!
//! Linux plays through `pacat` (PulseAudio or PipeWire's pulse server) to a
//! sound card rather than one of its sinks, so it keeps working when another
//! app switches the card's profile; Windows plays through WASAPI.

use std::sync::Mutex;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::config::AudioConfig;

const RATE: u32 = 48_000;
/// How long to wait before trying again when the device is missing or the
/// stream failed (e.g. the receiver is off and its HDMI output is gone).
const RETRY: Duration = Duration::from_secs(5);

/// An audio output, as offered in the settings window.
#[derive(Debug, Clone, PartialEq)]
pub struct Device {
    /// What goes in the config (sink name on Linux, endpoint name on Windows).
    pub id: String,
    /// Human-readable name.
    pub label: String,
}

struct Running {
    settings: AudioConfig,
    stop: mpsc::Sender<()>,
    thread: JoinHandle<()>,
}

/// What should be playing: the settings, and whether the receiver is on
/// (None when unknown, e.g. unreachable).
struct Wanted {
    settings: AudioConfig,
    receiver_on: Option<bool>,
}

static WANTED: Mutex<Option<Wanted>> = Mutex::new(None);
static RUNNING: Mutex<Option<Running>> = Mutex::new(None);

/// Starts, stops or retargets the keep-alive to match the settings.
pub fn apply(settings: &AudioConfig) {
    let mut wanted = WANTED.lock().unwrap();
    let receiver_on = wanted.as_ref().and_then(|w| w.receiver_on);
    *wanted = Some(Wanted {
        settings: settings.clone(),
        receiver_on,
    });
    reconcile(wanted.as_ref().unwrap());
}

/// Tells the keep-alive whether the receiver is on, so it can pause while
/// it's in standby.
pub fn set_receiver_power(on: Option<bool>) {
    let mut wanted = WANTED.lock().unwrap();
    let Some(w) = wanted.as_mut() else {
        return;
    };
    if w.receiver_on != on {
        w.receiver_on = on;
        reconcile(w);
    }
}

fn reconcile(wanted: &Wanted) {
    let settings = &wanted.settings;
    let play =
        settings.keep_alive && !(settings.pause_in_standby && wanted.receiver_on == Some(false));
    let mut guard = RUNNING.lock().unwrap();
    let current = guard.as_ref().map(|r| &r.settings);
    if (play && current == Some(settings)) || (!play && current.is_none()) {
        return;
    }
    if let Some(r) = guard.take() {
        let _ = r.stop.send(());
        let _ = r.thread.join();
    }
    if !play {
        return;
    }
    let (stop, stop_rx) = mpsc::channel();
    let device = settings.device.clone();
    let thread = thread::Builder::new()
        .name("audio-keepalive".into())
        .spawn(move || imp::run(&device, &stop_rx))
        .expect("spawning the audio keep-alive thread");
    *guard = Some(Running {
        settings: settings.clone(),
        stop,
        thread,
    });
}

/// Brings an output id from an older config up to date (Linux: a sink
/// name becomes its sound card's name).
pub fn upgrade_device_id(id: &str) -> String {
    #[cfg(target_os = "linux")]
    return imp::upgrade_device_id(id);
    #[cfg(not(target_os = "linux"))]
    return id.to_string();
}

/// Audio outputs that can be kept alive.
pub fn devices() -> anyhow::Result<Vec<Device>> {
    imp::devices()
}

/// Sample `n` of the keep-alive signal: +1 for half a second, then -1.
fn sample(n: u64) -> i16 {
    if (n / (RATE as u64 / 2)).is_multiple_of(2) {
        1
    } else {
        -1
    }
}

/// Waits up to `timeout`; true if the keep-alive should stop.
fn stopped(stop: &mpsc::Receiver<()>, timeout: Duration) -> bool {
    !matches!(stop.recv_timeout(timeout), Err(RecvTimeoutError::Timeout))
}

#[cfg(target_os = "linux")]
mod imp {
    use std::io::Write;
    use std::process::{Child, Command, Stdio};
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    use anyhow::{Context, Result, bail};

    use super::{Device, RATE, RETRY, sample, stopped};

    /// How often to check that the chosen card's sink is still the one being
    /// played to. Another app (e.g. Proton Manager switching to HDMI 5.1)
    /// can change the card's profile, which replaces its sink with one under
    /// a new name; PipeWire then moves the stream elsewhere, so it is
    /// restarted on the card's new sink.
    const SINK_CHECK: Duration = Duration::from_secs(5);

    /// A PulseAudio/PipeWire sink and the sound card it belongs to.
    struct Sink {
        name: String,
        label: String,
        /// Card name (`device.name`, e.g. `alsa_card.pci-0000_09_00.1`).
        card: Option<String>,
        /// Card description, without the profile (e.g. "Navi 48 HDMI/DP
        /// Audio Controller" rather than "... Digital Stereo (HDMI 4)").
        card_label: Option<String>,
    }

    fn sinks() -> Result<Vec<Sink>> {
        let out = Command::new("pactl")
            .args(["-f", "json", "list", "sinks"])
            .stderr(Stdio::null())
            .output()
            .context("running pactl (install libpulse / pulseaudio-utils)")?;
        if !out.status.success() {
            bail!("pactl failed; is PipeWire or PulseAudio running?");
        }
        let sinks: Vec<serde_json::Value> =
            serde_json::from_slice(&out.stdout).context("reading pactl's sink list")?;
        Ok(sinks
            .iter()
            .filter_map(|s| {
                let name = s.get("name")?.as_str()?.to_string();
                let prop = |key: &str| {
                    s.get("properties")
                        .and_then(|p| p.get(key))
                        .and_then(|v| v.as_str())
                        .filter(|v| !v.is_empty())
                        .map(str::to_string)
                };
                let label = s
                    .get("description")
                    .and_then(|d| d.as_str())
                    .filter(|d| !d.is_empty())
                    .unwrap_or(&name)
                    .to_string();
                Some(Sink {
                    card: prop("device.name"),
                    card_label: prop("device.description"),
                    name,
                    label,
                })
            })
            .collect())
    }

    /// One entry per sound card, so the choice survives profile changes
    /// (stereo / 5.1 / another HDMI port). Sinks without a card are listed
    /// by sink name.
    pub fn devices() -> Result<Vec<Device>> {
        let mut list: Vec<Device> = Vec::new();
        for s in sinks()? {
            let (id, label) = match s.card {
                Some(card) => (card, s.card_label.unwrap_or(s.label)),
                None => (s.name, s.label),
            };
            if !list.iter().any(|d| d.id == id) {
                list.push(Device { id, label });
            }
        }
        Ok(list)
    }

    /// The sink to play to for a configured card (or sink) name: the sink of
    /// that name, else the card's current sink. None if there is none.
    fn resolve(device: &str) -> Result<Option<String>> {
        let list = sinks()?;
        if let Some(s) = list.iter().find(|s| s.name == device) {
            return Ok(Some(s.name.clone()));
        }
        Ok(list
            .into_iter()
            .find(|s| s.card.as_deref() == Some(device))
            .map(|s| s.name))
    }

    /// Before 1.6 the config held a sink name such as
    /// `alsa_output.pci-0000_09_00.1.hdmi-stereo-extra3`, which changes with
    /// the card's profile; this turns it into the card's name
    /// (`alsa_card.pci-0000_09_00.1`).
    pub fn upgrade_device_id(id: &str) -> String {
        match id.strip_prefix("alsa_output.").and_then(|rest| rest.rsplit_once('.')) {
            Some((card, _profile)) => format!("alsa_card.{card}"),
            None => id.to_string(),
        }
    }

    fn spawn_pacat(device: &str) -> std::io::Result<Child> {
        let mut cmd = Command::new("pacat");
        cmd.args([
            "--playback",
            "--raw",
            "--format=s16le",
            "--channels=2",
            "--client-name=AVR Control",
            "--stream-name=Receiver keep-alive",
            "--latency-msec=500",
        ])
        .arg(format!("--rate={RATE}"))
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
        if !device.is_empty() {
            cmd.arg(format!("--device={device}"));
        }
        cmd.spawn()
    }

    pub fn run(device: &str, stop: &mpsc::Receiver<()>) {
        let mut n: u64 = 0;
        // A tenth of a second of stereo s16 per write.
        let frames = RATE as usize / 10;
        let mut buf = vec![0u8; frames * 4];
        let mut warned = false;
        loop {
            // Empty: the default output, which pacat follows on its own.
            let sink = if device.is_empty() {
                String::new()
            } else {
                match resolve(device) {
                    Ok(Some(sink)) => sink,
                    Ok(None) => {
                        if stopped(stop, RETRY) {
                            return;
                        }
                        continue;
                    }
                    Err(e) => {
                        if !warned {
                            eprintln!("audio keep-alive: {e:#}");
                            warned = true;
                        }
                        if stopped(stop, RETRY * 6) {
                            return;
                        }
                        continue;
                    }
                }
            };
            let mut child = match spawn_pacat(&sink) {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("audio keep-alive: could not run pacat: {e}");
                    if stopped(stop, RETRY * 6) {
                        return;
                    }
                    continue;
                }
            };
            let mut stdin = child.stdin.take().expect("piped stdin");
            let mut checked = Instant::now();
            // pacat reads in real time, so each write blocks until there is
            // room and the loop runs at the playback rate.
            let quit = loop {
                for frame in buf.as_chunks_mut::<4>().0 {
                    let s = sample(n).to_le_bytes();
                    frame[..2].copy_from_slice(&s);
                    frame[2..].copy_from_slice(&s);
                    n += 1;
                }
                if stdin.write_all(&buf).is_err() {
                    break false;
                }
                if stopped(stop, Duration::ZERO) {
                    break true;
                }
                if !sink.is_empty() && checked.elapsed() > SINK_CHECK {
                    checked = Instant::now();
                    // Unknown (pactl failing) keeps playing.
                    if matches!(resolve(device), Ok(r) if r.as_deref() != Some(sink.as_str())) {
                        break false;
                    }
                }
            };
            drop(stdin);
            let _ = child.kill();
            let _ = child.wait();
            // Straight on to the card's new sink after a profile change.
            if quit || stopped(stop, Duration::from_millis(500)) {
                return;
            }
        }
    }
}

#[cfg(windows)]
mod imp {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::mpsc;
    use std::time::Duration;

    use anyhow::{Context, Result, bail};
    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};

    use super::{Device, RETRY, sample, stopped};

    /// How often to check whether the default output changed (when keeping
    /// the default output alive), so the stream follows it.
    const DEFAULT_CHECK: Duration = Duration::from_secs(5);

    pub fn devices() -> Result<Vec<Device>> {
        let host = cpal::default_host();
        Ok(host
            .output_devices()
            .context("listing audio outputs")?
            .filter_map(|d| d.name().ok())
            .map(|name| Device {
                id: name.clone(),
                label: name,
            })
            .collect())
    }

    fn find(device: &str) -> Option<cpal::Device> {
        let host = cpal::default_host();
        if device.is_empty() {
            return host.default_output_device();
        }
        host.output_devices()
            .ok()?
            .find(|d| d.name().is_ok_and(|n| n == device))
    }

    fn default_name() -> Option<String> {
        cpal::default_host().default_output_device()?.name().ok()
    }

    /// Builds a playing stream; `failed` is set when it breaks (e.g. the
    /// device was unplugged or the receiver turned off).
    fn start(dev: &cpal::Device, failed: Arc<AtomicBool>) -> Result<cpal::Stream> {
        let supported = dev
            .default_output_config()
            .context("reading the output format")?;
        let format = supported.sample_format();
        let config: cpal::StreamConfig = supported.into();
        let channels = config.channels as usize;
        // Scale the signal's timing to the device rate.
        let step = 48_000.0 / config.sample_rate.0 as f64;
        let pos = Arc::new(AtomicU64::new(0));
        let next = move || {
            let n = pos.fetch_add(1, Ordering::Relaxed);
            sample((n as f64 * step) as u64)
        };
        let on_error = move |e: cpal::StreamError| {
            eprintln!("audio keep-alive: {e}");
            failed.store(true, Ordering::Relaxed);
        };
        let stream = match format {
            cpal::SampleFormat::F32 => dev.build_output_stream(
                &config,
                move |data: &mut [f32], _| {
                    for frame in data.chunks_mut(channels) {
                        frame.fill(next() as f32 / 32768.0);
                    }
                },
                on_error,
                None,
            )?,
            cpal::SampleFormat::I16 => dev.build_output_stream(
                &config,
                move |data: &mut [i16], _| {
                    for frame in data.chunks_mut(channels) {
                        frame.fill(next());
                    }
                },
                on_error,
                None,
            )?,
            cpal::SampleFormat::I32 => dev.build_output_stream(
                &config,
                move |data: &mut [i32], _| {
                    for frame in data.chunks_mut(channels) {
                        frame.fill((next() as i32) << 16);
                    }
                },
                on_error,
                None,
            )?,
            other => bail!("unsupported output format {other:?}"),
        };
        stream.play().context("starting playback")?;
        Ok(stream)
    }

    pub fn run(device: &str, stop: &mpsc::Receiver<()>) {
        loop {
            let Some(dev) = find(device) else {
                if stopped(stop, RETRY) {
                    return;
                }
                continue;
            };
            let name = dev.name().ok();
            let failed = Arc::new(AtomicBool::new(false));
            let stream = match start(&dev, failed.clone()) {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("audio keep-alive: {e:#}");
                    if stopped(stop, RETRY) {
                        return;
                    }
                    continue;
                }
            };
            // The stream plays on its own thread; watch it from here.
            loop {
                if stopped(stop, DEFAULT_CHECK) {
                    return;
                }
                if failed.load(Ordering::Relaxed) || (device.is_empty() && default_name() != name) {
                    break;
                }
            }
            drop(stream);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signal_is_tiny_and_never_silent() {
        let half = RATE as u64 / 2;
        assert_eq!(sample(0), 1);
        assert_eq!(sample(half - 1), 1);
        assert_eq!(sample(half), -1);
        assert_eq!(sample(2 * half), 1);
        assert!((0..4 * half).all(|n| sample(n).abs() == 1));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn old_sink_names_become_cards() {
        assert_eq!(
            upgrade_device_id("alsa_output.pci-0000_09_00.1.hdmi-stereo-extra3"),
            "alsa_card.pci-0000_09_00.1"
        );
        assert_eq!(
            upgrade_device_id("alsa_output.usb-Astro_Gaming_Astro_A50-00.stereo-game"),
            "alsa_card.usb-Astro_Gaming_Astro_A50-00"
        );
        assert_eq!(
            upgrade_device_id("alsa_card.pci-0000_09_00.1"),
            "alsa_card.pci-0000_09_00.1"
        );
        assert_eq!(upgrade_device_id(""), "");
        assert_eq!(upgrade_device_id("bluez_output.AA_BB.1"), "bluez_output.AA_BB.1");
    }
}
