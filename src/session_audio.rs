//! The host's sound and this computer's microphone during a viewer session.
//! Devices are opened and closed on a thread of their own, which starts only
//! when something is turned on: a slow audio driver must not delay input or
//! drawing. See `specs/030-audio-forwarding/spec.md`.

use crate::audio_device::{self, Stream};
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use topvnc::{
    AudioEncoder, AudioSet, InputWriter, JitterBuffer, MICROPHONE_BLOCK_SAMPLES,
    SOUND_BLOCK_SAMPLES,
};

/// Microphone blocks waiting for the connection: 100 ms. When it cannot keep
/// up, new blocks are dropped.
const MAX_WAITING_BLOCKS: usize = 10;

enum Event {
    /// What the user wants, or a device, changed.
    Changed,
    Microphone(Box<[i16; MICROPHONE_BLOCK_SAMPLES]>),
}

#[derive(Default)]
struct State {
    wanted: AudioSet,
    /// The devices that are open.
    live: AudioSet,
    /// Devices that stopped working, until the thread closes them.
    failed: AudioSet,
    /// Why something could not be turned on or stopped working.
    problem: Option<String>,
    stopped: bool,
}

#[derive(Clone, Default)]
struct Shared(Arc<Mutex<State>>);

impl Shared {
    fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Everything is off when it starts, and stops when it is dropped.
pub struct SessionAudio {
    writer: InputWriter,
    shared: Shared,
    events: Option<SyncSender<Event>>,
    changed: Arc<dyn Fn() + Send + Sync>,
}

impl SessionAudio {
    /// `changed` runs on another thread when a device starts or stops.
    pub fn new(writer: &InputWriter, changed: impl Fn() + Send + Sync + 'static) -> Self {
        Self {
            writer: writer.clone(),
            shared: Shared::default(),
            events: None,
            changed: Arc::new(changed),
        }
    }

    /// What the user turned on, which may still be starting.
    pub fn wanted(&self) -> AudioSet {
        self.shared.state().wanted
    }

    /// Whether the microphone is open.
    pub fn microphone_live(&self) -> bool {
        self.shared.state().live.microphone
    }

    pub fn problem(&self) -> Option<String> {
        self.shared.state().problem.clone()
    }

    /// Turn on exactly `wanted`.
    pub fn set(&mut self, wanted: AudioSet) {
        {
            let mut state = self.shared.state();
            if state.wanted == wanted {
                return;
            }
            state.wanted = wanted;
            state.problem = None;
        }
        if self.events.is_none() {
            match self.start() {
                Ok(events) => self.events = Some(events),
                Err(error) => {
                    let mut state = self.shared.state();
                    state.wanted = AudioSet::default();
                    state.problem = Some(format!("audio could not start: {error}"));
                    return;
                }
            }
        }
        self.notify();
    }

    /// Turn off what the host no longer offers. It stays off when it is
    /// offered again.
    pub fn limit(&mut self, offer: AudioSet) {
        self.set(self.wanted().and(offer));
    }

    fn notify(&self) {
        if let Some(events) = &self.events {
            // A full queue already makes the thread look at the state.
            let _ = events.try_send(Event::Changed);
        }
    }

    fn start(&self) -> std::io::Result<SyncSender<Event>> {
        let (events, receiver) = mpsc::sync_channel(MAX_WAITING_BLOCKS);
        let mut devices = Devices {
            writer: self.writer.clone(),
            shared: self.shared.clone(),
            events: events.clone(),
            sound: None,
            microphone: None,
        };
        let changed = Arc::clone(&self.changed);
        thread::Builder::new()
            .name("topvnc-audio".into())
            .spawn(move || {
                let mut encoder = AudioEncoder::<1>::default();
                let mut shown = (AudioSet::default(), AudioSet::default(), None);
                for event in receiver {
                    let ended = match event {
                        Event::Microphone(samples) if devices.microphone.is_some() => devices
                            .writer
                            .send_microphone(&encoder.encode(&samples))
                            .is_err(),
                        _ => false,
                    };
                    if ended || devices.follow().is_err() {
                        // The session ended; the devices close here.
                        devices.shared.state().live = AudioSet::default();
                        return;
                    }
                    let now = {
                        let state = devices.shared.state();
                        (state.wanted, state.live, state.problem.clone())
                    };
                    if shown != now {
                        shown = now;
                        changed();
                    }
                }
            })?;
        Ok(events)
    }
}

impl Drop for SessionAudio {
    fn drop(&mut self) {
        self.shared.state().stopped = true;
        self.notify();
    }
}

/// The open devices, on the audio thread.
struct Devices {
    writer: InputWriter,
    shared: Shared,
    events: SyncSender<Event>,
    sound: Option<Stream>,
    microphone: Option<Stream>,
}

impl Devices {
    /// Open and close devices to match what is wanted. An error means that
    /// the session ended.
    fn follow(&mut self) -> std::io::Result<()> {
        let (wanted, failed) = {
            let mut state = self.shared.state();
            if state.stopped {
                return Err(std::io::ErrorKind::NotConnected.into());
            }
            let failed = std::mem::take(&mut state.failed);
            // A microphone that stopped working stays off: turning it on is
            // always the user's own act.
            state.wanted.microphone &= !failed.microphone;
            (state.wanted, failed)
        };
        if !wanted.sound || failed.sound {
            self.sound = None;
        }
        if !wanted.microphone {
            self.microphone = None;
        }
        // The host stops before anything new is opened.
        self.publish()?;
        if wanted.sound && self.sound.is_none() {
            match self.open_sound() {
                Ok(stream) => {
                    self.sound = Some(stream);
                    if failed.sound {
                        // Another output took over.
                        self.shared.state().problem = None;
                    }
                }
                Err(error) => {
                    let mut state = self.shared.state();
                    state.wanted.sound = false;
                    state.problem = Some(format!("host audio is off: {error}"));
                }
            }
        }
        if wanted.microphone && self.microphone.is_none() {
            match self.open_microphone() {
                Ok(stream) => self.microphone = Some(stream),
                Err(error) => {
                    let mut state = self.shared.state();
                    state.wanted.microphone = false;
                    state.problem = Some(format!("the microphone is off: {error}"));
                }
            }
        }
        self.publish()
    }

    /// Show what is open, and tell the host.
    fn publish(&self) -> std::io::Result<()> {
        let live = AudioSet {
            sound: self.sound.is_some(),
            microphone: self.microphone.is_some(),
        };
        self.shared.state().live = live;
        self.writer.select_audio(live)
    }

    /// Called on a device's thread when it stops working.
    fn on_failure(&self, failed: AudioSet, what: &'static str) -> impl FnMut(String) + use<> {
        let (shared, events) = (self.shared.clone(), self.events.clone());
        move |error| {
            {
                let mut state = shared.state();
                state.failed.sound |= failed.sound;
                state.failed.microphone |= failed.microphone;
                state.problem = Some(format!("{what} stopped: {error}"));
            }
            let _ = events.try_send(Event::Changed);
        }
    }

    fn open_sound(&self) -> Result<Stream, String> {
        let buffer = Arc::new(Mutex::new(JitterBuffer::new(SOUND_BLOCK_SAMPLES)));
        let received = Arc::clone(&buffer);
        self.writer
            .on_sound(move |samples| {
                received
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(samples);
            })
            .map_err(|error| error.to_string())?;
        let failed = AudioSet {
            sound: true,
            microphone: false,
        };
        audio_device::play::<SOUND_BLOCK_SAMPLES>(
            &audio_device::speakers()?,
            move |samples| {
                buffer
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .pull(samples);
            },
            self.on_failure(failed, "the audio output"),
        )
    }

    fn open_microphone(&self) -> Result<Stream, String> {
        let events = self.events.clone();
        let failed = AudioSet {
            sound: false,
            microphone: true,
        };
        audio_device::capture::<MICROPHONE_BLOCK_SAMPLES>(
            &audio_device::microphone()?,
            move |samples| {
                let _ = events.try_send(Event::Microphone(Box::new(*samples)));
            },
            self.on_failure(failed, "the microphone"),
        )
    }
}
