//! A Windows host's audio devices: what its default output plays, for the
//! viewers listening, and a virtual microphone for theirs: TopVNC's own driver,
//! or else a virtual audio cable, whose other end apps select as a microphone.
//! Devices are open only while a viewer has them turned on.
//! See `specs/030-audio-forwarding/spec.md`.

use crate::audio_device::{self, Device, Stream};
use crate::virtual_microphone::{self, Feed};
use cpal::traits::HostTrait;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use topvnc::{AudioSet, HostAudio, MICROPHONE_BLOCK_SAMPLES, SOUND_BLOCK_SAMPLES};

/// How often to look for stopping, failed devices, and a new default output.
const CHECK_INTERVAL: Duration = Duration::from_millis(500);
/// How often to look for a virtual microphone that was installed or removed.
const OFFER_INTERVAL: Duration = Duration::from_secs(10);
/// How long to wait before opening a device again that did not work.
const RETRY_INTERVAL: Duration = Duration::from_secs(3);

/// Whether an output device is the playback side of a common virtual audio
/// cable. Apps record from the other side.
fn is_cable(name: &str) -> bool {
    let name = name.to_lowercase();
    // Until Windows restarts, VB-CABLE's is "Speakers (VB-Audio Virtual Cable)".
    let made_by_vb_audio = name
        .split_once("(vb-audio")
        .is_some_and(|(_, product)| product.contains("cable"));
    !name.contains("cable output")
        && (made_by_vb_audio
            || ["cable input", "cable-a input", "cable-b input"]
                .iter()
                .any(|cable| name.contains(cable)))
}

/// Which of these output devices to play microphones into. There is none while
/// the default output is a cable: viewers would hear themselves, or apps would
/// record the host's sound with the microphone.
fn choose_cable(names: &[String], default: Option<&str>) -> Option<usize> {
    if default.is_some_and(is_cable) {
        return None;
    }
    let cables = || (0..names.len()).filter(|&at| is_cable(&names[at]));
    // VB-CABLE has a second, 16-channel way in. Prefer the ordinary one.
    cables()
        .find(|&at| !names[at].to_lowercase().contains("cable in 16"))
        .or_else(|| cables().next())
}

/// The virtual cable for microphones.
fn cable(default: Option<&Device>) -> Option<Device> {
    let mut devices: Vec<Device> = cpal::default_host().output_devices().ok()?.collect();
    let names: Vec<String> = devices.iter().map(ToString::to_string).collect();
    let default = default.map(ToString::to_string);
    choose_cable(&names, default.as_deref()).map(|at| devices.swap_remove(at))
}

/// An open device, and whether it stopped working.
struct Open {
    device: Device,
    failed: Arc<AtomicBool>,
    _stream: Stream,
}

impl Open {
    fn new(
        device: Device,
        open: impl FnOnce(&Device, Arc<AtomicBool>) -> Result<Stream, String>,
    ) -> Result<Self, String> {
        let failed = Arc::new(AtomicBool::new(false));
        let stream = open(&device, Arc::clone(&failed))?;
        Ok(Self {
            device,
            failed,
            _stream: stream,
        })
    }

    fn works_with(&self, device: Option<&Device>) -> bool {
        !self.failed.load(Ordering::Acquire) && Some(&self.device) == device
    }
}

/// Where the viewers' microphones are played.
enum Microphone {
    Driver(Feed),
    Cable(Open),
}

impl Microphone {
    /// Open TopVNC's driver, or else a cable. `None` if there is neither.
    fn open(audio: &HostAudio, output: Option<&Device>) -> Option<Result<(Self, String), String>> {
        if virtual_microphone::installed() {
            let name = "TopVNC Microphone".to_owned();
            return Some(match Feed::start(audio) {
                Ok(feed) => Ok((Self::Driver(feed), name)),
                Err(error) => Err(format!("play a microphone into {name}: {error}")),
            });
        }
        let device = cable(output)?;
        let name = device.to_string();
        Some(match speak(audio, device) {
            Ok(open) => Ok((Self::Cable(open), name)),
            Err(error) => Err(format!("play a microphone into {name}: {error}")),
        })
    }

    fn works(&self, output: Option<&Device>) -> bool {
        match self {
            Self::Driver(feed) => feed.works(),
            Self::Cable(open) => {
                open.works_with(Some(&open.device)) && Some(&open.device) != output
            }
        }
    }
}

fn listen(audio: &HostAudio, device: Device) -> Result<Open, String> {
    let audio = audio.clone();
    Open::new(device, |device, failed| {
        audio_device::capture::<SOUND_BLOCK_SAMPLES>(
            device,
            move |samples| audio.send_sound(samples),
            move |_| failed.store(true, Ordering::Release),
        )
    })
}

fn speak(audio: &HostAudio, device: Device) -> Result<Open, String> {
    let audio = audio.clone();
    Open::new(device, |device, failed| {
        audio_device::play::<MICROPHONE_BLOCK_SAMPLES>(
            device,
            move |samples| audio.mix_microphones(samples),
            move |_| failed.store(true, Ordering::Release),
        )
    })
}

/// Offer sound and serve it until `shutdown`.
pub fn run(audio: &HostAudio, shutdown: &AtomicBool, report: &dyn Fn(String)) {
    let mut sound: Option<Open> = None;
    let mut microphone: Option<Microphone> = None;
    let mut offered: Option<Instant> = None;
    let mut retry_at = Instant::now();
    let mut demand = AudioSet::default();
    let mut last_error = String::new();
    while !shutdown.load(Ordering::Acquire) {
        let refresh = offered.is_none_or(|at| at.elapsed() >= OFFER_INTERVAL);
        // Devices are looked up only for a new offer or an open stream.
        if refresh || !demand.is_empty() {
            let output = audio_device::speakers().ok();
            if refresh {
                offered = Some(Instant::now());
                audio.set_offer(AudioSet {
                    sound: output.is_some(),
                    microphone: virtual_microphone::installed() || cable(output.as_ref()).is_some(),
                });
            }
            demand = audio.demand();
            // Follow the default output to another device.
            sound = sound.filter(|open| demand.sound && open.works_with(output.as_ref()));
            microphone = microphone.filter(|open| demand.microphone && open.works(output.as_ref()));
            if Instant::now() >= retry_at {
                let mut failed = None;
                if demand.sound
                    && sound.is_none()
                    && let Some(device) = output.clone()
                {
                    match listen(audio, device) {
                        Ok(open) => {
                            report("A viewer is listening to this computer's sound.".into());
                            sound = Some(open);
                        }
                        Err(error) => {
                            failed = Some(format!("capture this computer's sound: {error}"))
                        }
                    }
                }
                if demand.microphone
                    && microphone.is_none()
                    && let Some(opened) = Microphone::open(audio, output.as_ref())
                {
                    match opened {
                        Ok((open, name)) => {
                            report(format!("A viewer's microphone is live on {name}."));
                            microphone = Some(open);
                        }
                        Err(error) => failed = Some(error),
                    }
                }
                if let Some(error) = failed {
                    retry_at = Instant::now() + RETRY_INTERVAL;
                    if last_error != error {
                        report(format!("Could not {error}"));
                        last_error = error;
                    }
                }
            }
        }
        demand = audio.wait_demand(demand, CHECK_INTERVAL);
        if demand.is_empty() {
            // Release the devices at once.
            (sound, microphone) = (None, None);
        }
    }
    audio.set_offer(AudioSet::default());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_playback_side_of_a_cable_is_used() {
        assert!(is_cable("CABLE Input (VB-Audio Virtual Cable)"));
        assert!(is_cable("CABLE-A Input (VB-Audio Cable A)"));
        for name in [
            "Speakers (Realtek Audio)",
            "CABLE Output (VB-Audio Virtual Cable)",
        ] {
            assert!(!is_cable(name), "{name}");
        }
        assert!(is_cable("Speakers (VB-Audio Virtual Cable)"));
        assert!(!is_cable("Voicemeeter Input (VB-Audio Voicemeeter VAIO)"));
    }

    #[test]
    fn the_ordinary_cable_is_used_unless_a_cable_is_the_default_output() {
        let names = [
            "CABLE In 16ch (VB-Audio Virtual Cable)",
            "Speakers (VB-Audio Virtual Cable)",
            "Speakers (Realtek Audio)",
        ]
        .map(String::from);
        assert_eq!(choose_cable(&names, Some(&names[2])), Some(1));
        assert_eq!(choose_cable(&names, None), Some(1));
        assert_eq!(choose_cable(&names[..1], None), Some(0));
        assert_eq!(choose_cable(&names[2..], None), None);
        assert_eq!(choose_cable(&names, Some(&names[0])), None);
        assert_eq!(choose_cable(&names, Some(&names[1])), None);
    }

    /// A tone played into the cable is recorded from its other side. Nothing is
    /// heard on this computer.
    #[test]
    #[ignore = "requires a virtual audio cable"]
    fn a_cable_carries_sound_to_its_microphone_side() {
        use std::sync::atomic::AtomicUsize;
        let into = cable(None).expect("no virtual cable");
        let from = cpal::default_host()
            .input_devices()
            .unwrap()
            .find(|device| device.to_string().to_lowercase().contains("cable output"))
            .expect("no microphone side");
        println!("{into} -> {from}");
        let heard = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&heard);
        let recording = audio_device::capture::<MICROPHONE_BLOCK_SAMPLES>(
            &from,
            move |samples| {
                let loud = samples.iter().filter(|s| s.unsigned_abs() > 1_000).count();
                counter.fetch_add(loud, Ordering::Relaxed);
            },
            |error| eprintln!("{error}"),
        )
        .unwrap();
        let mut frame = 0usize;
        let tone = audio_device::play::<MICROPHONE_BLOCK_SAMPLES>(
            &into,
            move |samples| {
                for sample in samples {
                    let at = frame as f32 * 440.0 * std::f32::consts::TAU / 48_000.0;
                    *sample = (at.sin() * 10_000.0) as i16;
                    frame += 1;
                }
            },
            |error| eprintln!("{error}"),
        )
        .unwrap();
        std::thread::sleep(Duration::from_secs(2));
        drop((tone, recording));
        let heard = heard.load(Ordering::Relaxed);
        println!("{heard} loud samples");
        assert!(heard > 24_000, "only {heard} loud samples arrived");
    }

    /// Plays a barely audible tone on this computer and checks that its own sound
    /// arrives, then that the devices are released.
    #[test]
    #[ignore = "plays a sound and requires an audio output device"]
    fn this_computers_sound_is_captured() {
        let peak = Arc::new(std::sync::atomic::AtomicU16::new(0));
        let device = audio_device::speakers().unwrap();
        let heard = Arc::clone(&peak);
        let capture = audio_device::capture::<SOUND_BLOCK_SAMPLES>(
            &device,
            move |samples| {
                let loudest = samples.iter().map(|sample| sample.unsigned_abs()).max();
                heard.fetch_max(loudest.unwrap_or_default(), Ordering::Relaxed);
            },
            |error| eprintln!("{error}"),
        )
        .unwrap();
        let mut frame = 0usize;
        let tone = audio_device::play::<MICROPHONE_BLOCK_SAMPLES>(
            &device,
            move |samples| {
                for sample in samples {
                    let at = frame as f32 * 440.0 * std::f32::consts::TAU / 48_000.0;
                    *sample = (at.sin() * 60.0) as i16;
                    frame += 1;
                }
            },
            |error| eprintln!("{error}"),
        )
        .unwrap();
        std::thread::sleep(Duration::from_secs(1));
        drop((tone, capture));
        let peak = peak.load(Ordering::Relaxed);
        println!("captured peak {peak} on {device}");
        assert!(peak > 0, "nothing was captured; is the output muted?");
    }

    /// The whole path but the viewer's speakers: a viewer turns sound on,
    /// hears a barely audible tone this computer plays, and turns it off.
    #[test]
    #[ignore = "plays a sound and requires an audio output device"]
    fn a_viewer_hears_this_computer_only_while_sound_is_on() {
        use std::sync::atomic::AtomicUsize;
        use topvnc::{Encoding, Framebuffer, ServerConfig, Session, VncServer};

        let config = ServerConfig {
            password: Some("sound".into()),
            ..ServerConfig::default()
        };
        let image = Framebuffer::new(4, 2).unwrap();
        let server = VncServer::bind("127.0.0.1:0", image, config).unwrap();
        let address = server.local_addr().unwrap().to_string();
        let audio = server.audio();
        let shutdown = AtomicBool::new(false);
        let reports = std::sync::Mutex::new(Vec::new());
        std::thread::scope(|scope| {
            scope.spawn(|| server.run());
            scope.spawn(|| {
                run(&audio, &shutdown, &|text| {
                    reports.lock().unwrap().push(text)
                })
            });
            let mut session =
                Session::connect_with_encoding(&address, false, Encoding::Raw, || {
                    Ok("sound".into())
                })
                .unwrap();
            let writer = session.writer();
            let heard = Arc::new(AtomicUsize::new(0));
            let counter = Arc::clone(&heard);
            writer
                .on_sound(move |samples| {
                    if samples.iter().any(|sample| *sample != 0) {
                        counter.fetch_add(1, Ordering::Relaxed);
                    }
                })
                .unwrap();
            writer.request_update(false, 4, 2).unwrap();
            scope.spawn(move || {
                let mut scratch = Vec::new();
                while session
                    .read_update_pipelined(&mut scratch, |_, _, _, _, _| Ok(()))
                    .is_ok()
                {}
            });
            let wait = |what: &str, done: &dyn Fn() -> bool| {
                let deadline = Instant::now() + Duration::from_secs(8);
                while !done() && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(5));
                }
                println!("{what}: {}", done());
                done()
            };
            let mut frame = 0usize;
            let _tone = audio_device::play::<MICROPHONE_BLOCK_SAMPLES>(
                &audio_device::speakers().unwrap(),
                move |samples| {
                    for sample in samples {
                        let at = frame as f32 * 440.0 * std::f32::consts::TAU / 48_000.0;
                        *sample = (at.sin() * 60.0) as i16;
                        frame += 1;
                    }
                },
                |error| eprintln!("{error}"),
            );
            let offered = wait("offered", &|| writer.audio_offer().sound);
            std::thread::sleep(Duration::from_millis(300));
            let before = heard.load(Ordering::Relaxed);
            let opened_early = !reports.lock().unwrap().is_empty();
            let sound = AudioSet {
                sound: true,
                microphone: false,
            };
            writer.select_audio(sound).unwrap();
            let on = wait("heard", &|| heard.load(Ordering::Relaxed) >= 50);
            writer.select_audio(AudioSet::default()).unwrap();
            let off = wait("off", &|| audio.demand().is_empty());
            std::thread::sleep(Duration::from_millis(100));
            let after = heard.load(Ordering::Relaxed);
            std::thread::sleep(Duration::from_millis(300));
            let quiet = heard.load(Ordering::Relaxed) == after;
            // End every thread before a failed check can leave one behind.
            shutdown.store(true, Ordering::Release);
            let _ = writer.shutdown();
            server.stop();
            println!("{:?}", reports.lock().unwrap());
            assert!(offered && on && off && quiet);
            assert!(before == 0 && !opened_early);
        });
    }
}
