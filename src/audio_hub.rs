//! The sound a host offers its viewers, shared by the server, its client
//! sessions, and the host's audio devices. Nothing is buffered for a viewer
//! that has not turned it on. See `specs/030-audio-forwarding/spec.md`.

use crate::{ServerSessions, lock_sessions};
use std::collections::{HashMap, VecDeque};
use std::io;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use topvnc_rfb::protocol::{MICROPHONE_BLOCK_BYTES, SOUND_BLOCK_BYTES};
use topvnc_rfb::{
    AudioEncoder, AudioSet, JitterBuffer, MICROPHONE_BLOCK_SAMPLES, SOUND_BLOCK_SAMPLES,
    decode_microphone,
};

/// The most blocks waiting for one viewer: 100 ms. The oldest are dropped.
const MAX_WAITING_BLOCKS: usize = 10;

pub(crate) type SoundBlock = Arc<[u8; SOUND_BLOCK_BYTES]>;

/// A viewer that turned something on.
struct Listener {
    selected: AudioSet,
    waiting: VecDeque<SoundBlock>,
    microphone: JitterBuffer,
}

#[derive(Default)]
struct HubState {
    offer: AudioSet,
    listeners: HashMap<u64, Listener>,
    encoder: AudioEncoder<2>,
}

impl HubState {
    fn demand(&self) -> AudioSet {
        let any = |on: fn(AudioSet) -> bool| self.listeners.values().any(|one| on(one.selected));
        AudioSet {
            sound: any(|set| set.sound),
            microphone: any(|set| set.microphone),
        }
        .and(self.offer)
    }
}

#[derive(Default)]
pub(crate) struct AudioHub {
    state: Mutex<HubState>,
    changed: Condvar,
}

impl AudioHub {
    /// The state is valid after every assignment, so a poisoned lock is
    /// still usable.
    fn state(&self) -> MutexGuard<'_, HubState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn offer(&self) -> AudioSet {
        self.state().offer
    }

    /// Turn on exactly `selected` for a viewer and free what is off.
    pub fn select(&self, client_id: u64, selected: AudioSet) {
        let mut state = self.state();
        if selected.is_empty() {
            state.listeners.remove(&client_id);
        } else {
            let listener = state
                .listeners
                .entry(client_id)
                .or_insert_with(|| Listener {
                    selected,
                    waiting: VecDeque::new(),
                    microphone: JitterBuffer::new(MICROPHONE_BLOCK_SAMPLES),
                });
            listener.selected = selected;
            if !selected.sound {
                listener.waiting = VecDeque::new();
            }
            if !selected.microphone {
                listener.microphone.clear();
            }
        }
        self.changed.notify_all();
    }

    /// The sound waiting for a viewer, oldest first.
    pub fn take_sound(&self, client_id: u64) -> VecDeque<SoundBlock> {
        self.state()
            .listeners
            .get_mut(&client_id)
            .map(|listener| std::mem::take(&mut listener.waiting))
            .unwrap_or_default()
    }

    /// A viewer's microphone block. It is dropped while the microphone is
    /// off: it may have been on its way when it was turned off.
    pub fn receive(&self, client_id: u64, block: &[u8; MICROPHONE_BLOCK_BYTES]) -> io::Result<()> {
        let samples = decode_microphone(block)?;
        let mut state = self.state();
        if state.offer.microphone
            && let Some(listener) = state.listeners.get_mut(&client_id)
            && listener.selected.microphone
        {
            listener.microphone.push(&samples);
        }
        Ok(())
    }
}

/// The host's side of its viewers' sound, for the threads that own its audio
/// devices.
#[derive(Clone)]
pub struct HostAudio {
    pub(crate) hub: Arc<AudioHub>,
    pub(crate) sessions: Arc<Mutex<ServerSessions>>,
}

impl HostAudio {
    /// Offer sound to viewers that logged in with a password. They are told
    /// promptly, also when an offer is withdrawn.
    pub fn set_offer(&self, offer: AudioSet) {
        let mut state = self.hub.state();
        if state.offer == offer {
            return;
        }
        state.offer = offer;
        for listener in state.listeners.values_mut() {
            if !offer.sound {
                listener.waiting = VecDeque::new();
            }
            if !offer.microphone {
                listener.microphone.clear();
            }
        }
        drop(state);
        self.hub.changed.notify_all();
        lock_sessions(&self.sessions).wake_all();
    }

    /// What viewers have turned on. Open the devices for exactly this.
    pub fn demand(&self) -> AudioSet {
        self.hub.state().demand()
    }

    /// Wait at most `timeout` for the demand to differ from `current`.
    pub fn wait_demand(&self, current: AudioSet, timeout: Duration) -> AudioSet {
        self.hub
            .changed
            .wait_timeout_while(self.hub.state(), timeout, |state| state.demand() == current)
            .unwrap_or_else(PoisonError::into_inner)
            .0
            .demand()
    }

    /// Send 10 ms of the host's sound to the viewers listening. It never
    /// waits for a viewer.
    pub fn send_sound(&self, samples: &[i16; SOUND_BLOCK_SAMPLES]) {
        let mut listening = Vec::new();
        {
            let mut state = self.hub.state();
            if !state.demand().sound {
                return;
            }
            let block = Arc::new(state.encoder.encode(samples));
            for (client_id, listener) in &mut state.listeners {
                if listener.selected.sound {
                    if listener.waiting.len() >= MAX_WAITING_BLOCKS {
                        listener.waiting.pop_front();
                    }
                    listener.waiting.push_back(Arc::clone(&block));
                    listening.push(*client_id);
                }
            }
        }
        let sessions = lock_sessions(&self.sessions);
        for client_id in listening {
            sessions.wake(client_id);
        }
    }

    /// Fill `output` with the viewers' microphones, mixed, at 48 kHz.
    pub fn mix_microphones(&self, output: &mut [i16; MICROPHONE_BLOCK_SAMPLES]) {
        output.fill(0);
        let mut samples = [0; MICROPHONE_BLOCK_SAMPLES];
        for listener in self.hub.state().listeners.values_mut() {
            if listener.selected.microphone {
                listener.microphone.pull(&mut samples);
                for (output, sample) in output.iter_mut().zip(samples) {
                    *output = output.saturating_add(sample);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SOUND: AudioSet = AudioSet {
        sound: true,
        microphone: false,
    };
    const MICROPHONE: AudioSet = AudioSet {
        sound: false,
        microphone: true,
    };
    const BOTH: AudioSet = AudioSet {
        sound: true,
        microphone: true,
    };
    const QUIET: AudioSet = AudioSet {
        sound: false,
        microphone: false,
    };

    fn host() -> HostAudio {
        HostAudio {
            hub: Arc::default(),
            sessions: Arc::default(),
        }
    }

    #[test]
    fn nothing_is_buffered_until_a_viewer_turns_it_on() {
        let host = host();
        host.set_offer(BOTH);
        let block = AudioEncoder::<1>::default().encode(&[1_000; MICROPHONE_BLOCK_SAMPLES]);
        host.send_sound(&[1; SOUND_BLOCK_SAMPLES]);
        host.hub.receive(1, &block).unwrap();
        assert_eq!(host.demand(), QUIET);
        assert!(host.hub.state().listeners.is_empty());

        // Sound alone neither buffers nor asks for the microphone.
        host.hub.select(1, SOUND);
        assert_eq!(host.demand(), SOUND);
        host.hub.receive(1, &block).unwrap();
        host.send_sound(&[1; SOUND_BLOCK_SAMPLES]);
        assert!(host.hub.state().listeners[&1].microphone.is_empty());
        assert_eq!(host.hub.take_sound(1).len(), 1);
        assert!(host.hub.take_sound(2).is_empty());

        // Turning it off frees what was waiting.
        host.hub.select(1, BOTH);
        host.send_sound(&[1; SOUND_BLOCK_SAMPLES]);
        host.hub.receive(1, &block).unwrap();
        host.hub.select(1, MICROPHONE);
        assert!(host.hub.take_sound(1).is_empty());
        host.hub.select(1, QUIET);
        assert!(host.hub.state().listeners.is_empty());
    }

    #[test]
    fn a_viewer_that_falls_behind_keeps_only_the_newest_sound() {
        let host = host();
        host.set_offer(SOUND);
        host.hub.select(1, SOUND);
        for _ in 0..50 {
            host.send_sound(&[0; SOUND_BLOCK_SAMPLES]);
        }
        assert_eq!(host.hub.take_sound(1).len(), MAX_WAITING_BLOCKS);
    }

    #[test]
    fn microphones_are_mixed_without_overflow() {
        let host = host();
        host.set_offer(MICROPHONE);
        for client in 1..=2 {
            host.hub.select(client, MICROPHONE);
            let mut encoder = AudioEncoder::<1>::default();
            for _ in 0..4 {
                let block = encoder.encode(&[30_000; MICROPHONE_BLOCK_SAMPLES]);
                host.hub.receive(client, &block).unwrap();
            }
        }
        let mut output = [0; MICROPHONE_BLOCK_SAMPLES];
        for _ in 0..4 {
            host.mix_microphones(&mut output);
        }
        assert_eq!(output[MICROPHONE_BLOCK_SAMPLES - 1], i16::MAX);
        host.mix_microphones(&mut output);
        assert_eq!(output, [0; MICROPHONE_BLOCK_SAMPLES]);
    }

    #[test]
    fn a_withdrawn_offer_ends_the_demand() {
        let host = host();
        host.set_offer(BOTH);
        host.hub.select(1, BOTH);
        assert_eq!(host.wait_demand(QUIET, Duration::from_secs(5)), BOTH);
        host.set_offer(SOUND);
        assert_eq!(host.wait_demand(BOTH, Duration::from_secs(5)), SOUND);
        assert_eq!(host.wait_demand(SOUND, Duration::ZERO), SOUND);
    }
}
