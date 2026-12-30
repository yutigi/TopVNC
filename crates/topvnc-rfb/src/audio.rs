//! Host sound and the viewer's microphone, without any transport or audio
//! device. See `specs/030-audio-forwarding/spec.md`.
//!
//! Sound is 48 kHz IMA ADPCM in blocks of 10 ms. Every block carries its own
//! decoder state, so a block that is dropped does not damage the next one,
//! and has a fixed size, so no length from the other side is trusted.

use crate::invalid;
use crate::protocol::{
    AUDIO_BLOCK_FRAMES, AUDIO_MESSAGE, AUDIO_MICROPHONE_OPERATION, AUDIO_SELECT_OPERATION,
    AUDIO_SOUND_OPERATION, MICROPHONE_BLOCK_BYTES, SOUND_BLOCK_BYTES,
};
use std::collections::VecDeque;
use std::io;

/// Samples in a block of host sound: two channels, interleaved.
pub const SOUND_BLOCK_SAMPLES: usize = 2 * AUDIO_BLOCK_FRAMES;
/// Samples in a block of microphone sound, which has one channel.
pub const MICROPHONE_BLOCK_SAMPLES: usize = AUDIO_BLOCK_FRAMES;

/// Host sound and the microphone: what a host offers, or what a viewer has
/// turned on. Neither ever implies the other.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AudioSet {
    /// The viewer hears the host.
    pub sound: bool,
    /// Apps on the host hear the viewer's microphone.
    pub microphone: bool,
}

impl AudioSet {
    pub fn is_empty(self) -> bool {
        self == Self::default()
    }

    /// What is in both.
    pub fn and(self, other: Self) -> Self {
        Self {
            sound: self.sound && other.sound,
            microphone: self.microphone && other.microphone,
        }
    }

    pub fn code(self) -> u8 {
        u8::from(self.sound) | u8::from(self.microphone) << 1
    }

    /// `None` when `code` has unknown bits.
    pub fn from_code(code: u8) -> Option<Self> {
        (code < 4).then_some(Self {
            sound: code & 1 != 0,
            microphone: code & 2 != 0,
        })
    }
}

/// A message from a viewer, after its type byte.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioRequest {
    Select(AudioSet),
    /// A microphone block follows.
    Microphone,
}

/// Read the operation and length that follow the type byte. `body` returns
/// the next byte, for the operation that has a one-byte body.
pub fn parse_audio_request(
    header: [u8; 3],
    body: impl FnOnce() -> io::Result<u8>,
) -> io::Result<AudioRequest> {
    let length = usize::from(u16::from_be_bytes([header[1], header[2]]));
    match (header[0], length) {
        (AUDIO_SELECT_OPERATION, 1) => AudioSet::from_code(body()?)
            .map(AudioRequest::Select)
            .ok_or_else(|| invalid("invalid audio selection")),
        (AUDIO_MICROPHONE_OPERATION, MICROPHONE_BLOCK_BYTES) => Ok(AudioRequest::Microphone),
        _ => Err(invalid("invalid audio message")),
    }
}

fn message(operation: u8, body: &[u8], out: &mut Vec<u8>) {
    out.extend_from_slice(&[AUDIO_MESSAGE, operation]);
    out.extend_from_slice(&(body.len() as u16).to_be_bytes());
    out.extend_from_slice(body);
}

pub fn select_message(selected: AudioSet, out: &mut Vec<u8>) {
    message(AUDIO_SELECT_OPERATION, &[selected.code()], out);
}

pub fn sound_message(block: &[u8; SOUND_BLOCK_BYTES], out: &mut Vec<u8>) {
    message(AUDIO_SOUND_OPERATION, block, out);
}

pub fn microphone_message(block: &[u8; MICROPHONE_BLOCK_BYTES], out: &mut Vec<u8>) {
    message(AUDIO_MICROPHONE_OPERATION, block, out);
}

const STEPS: [i32; 89] = [
    7, 8, 9, 10, 11, 12, 13, 14, 16, 17, 19, 21, 23, 25, 28, 31, 34, 37, 41, 45, 50, 55, 60, 66,
    73, 80, 88, 97, 107, 118, 130, 143, 157, 173, 190, 209, 230, 253, 279, 307, 337, 371, 408, 449,
    494, 544, 598, 658, 724, 796, 876, 963, 1060, 1166, 1282, 1411, 1552, 1707, 1878, 2066, 2272,
    2499, 2749, 3024, 3327, 3660, 4026, 4428, 4871, 5358, 5894, 6484, 7132, 7845, 8630, 9493,
    10442, 11487, 12635, 13899, 15289, 16818, 18500, 20350, 22385, 24623, 27086, 29794, 32767,
];

/// One channel's prediction, which the encoder and the decoder keep in step.
#[derive(Clone, Copy, Debug, Default)]
struct Predictor {
    sample: i32,
    index: usize,
}

impl Predictor {
    fn decode(&mut self, code: u8) -> i16 {
        let step = STEPS[self.index];
        let mut change = step >> 3;
        for (bit, part) in [(4, step), (2, step >> 1), (1, step >> 2)] {
            if code & bit != 0 {
                change += part;
            }
        }
        if code & 8 != 0 {
            change = -change;
        }
        self.sample = (self.sample + change).clamp(i16::MIN.into(), i16::MAX.into());
        self.index = match code & 7 {
            large @ 4..=7 => (self.index + usize::from(large - 3) * 2).min(STEPS.len() - 1),
            _ => self.index.saturating_sub(1),
        };
        self.sample as i16
    }

    fn encode(&mut self, sample: i16) -> u8 {
        let mut step = STEPS[self.index];
        let mut left = i32::from(sample) - self.sample;
        let mut code = 0;
        if left < 0 {
            code = 8;
            left = -left;
        }
        for bit in [4, 2, 1] {
            if left >= step {
                code |= bit;
                left -= step;
            }
            step >>= 1;
        }
        self.decode(code);
        code
    }
}

/// Encodes one direction's sound. `CHANNELS` samples are interleaved.
#[derive(Clone, Debug)]
pub struct AudioEncoder<const CHANNELS: usize> {
    channels: [Predictor; CHANNELS],
}

impl<const CHANNELS: usize> Default for AudioEncoder<CHANNELS> {
    fn default() -> Self {
        Self {
            channels: [Predictor::default(); CHANNELS],
        }
    }
}

const CHANNEL_BYTES: usize = MICROPHONE_BLOCK_BYTES;

impl<const CHANNELS: usize> AudioEncoder<CHANNELS> {
    fn encode_into(&mut self, samples: &[i16], block: &mut [u8]) {
        for (channel, (state, bytes)) in self
            .channels
            .iter_mut()
            .zip(block.as_chunks_mut::<CHANNEL_BYTES>().0)
            .enumerate()
        {
            bytes[..2].copy_from_slice(&(state.sample as i16).to_be_bytes());
            bytes[2] = state.index as u8;
            let mut samples = samples.iter().skip(channel).step_by(CHANNELS);
            for byte in &mut bytes[3..] {
                let mut next = || state.encode(samples.next().copied().unwrap_or_default());
                *byte = next() | next() << 4;
            }
        }
    }
}

impl AudioEncoder<2> {
    pub fn encode(&mut self, samples: &[i16; SOUND_BLOCK_SAMPLES]) -> [u8; SOUND_BLOCK_BYTES] {
        let mut block = [0; SOUND_BLOCK_BYTES];
        self.encode_into(samples, &mut block);
        block
    }
}

impl AudioEncoder<1> {
    pub fn encode(
        &mut self,
        samples: &[i16; MICROPHONE_BLOCK_SAMPLES],
    ) -> [u8; MICROPHONE_BLOCK_BYTES] {
        let mut block = [0; MICROPHONE_BLOCK_BYTES];
        self.encode_into(samples, &mut block);
        block
    }
}

fn decode_into(channels: usize, block: &[u8], samples: &mut [i16]) -> io::Result<()> {
    for (channel, bytes) in block.as_chunks::<CHANNEL_BYTES>().0.iter().enumerate() {
        let mut state = Predictor {
            sample: i16::from_be_bytes([bytes[0], bytes[1]]).into(),
            index: bytes[2].into(),
        };
        if state.index >= STEPS.len() {
            return Err(invalid("invalid audio block"));
        }
        let codes = bytes[3..].iter().flat_map(|byte| [byte & 15, byte >> 4]);
        for (sample, code) in samples
            .iter_mut()
            .skip(channel)
            .step_by(channels)
            .zip(codes)
        {
            *sample = state.decode(code);
        }
    }
    Ok(())
}

pub fn decode_sound(block: &[u8; SOUND_BLOCK_BYTES]) -> io::Result<[i16; SOUND_BLOCK_SAMPLES]> {
    let mut samples = [0; SOUND_BLOCK_SAMPLES];
    decode_into(2, block, &mut samples)?;
    Ok(samples)
}

pub fn decode_microphone(
    block: &[u8; MICROPHONE_BLOCK_BYTES],
) -> io::Result<[i16; MICROPHONE_BLOCK_SAMPLES]> {
    let mut samples = [0; MICROPHONE_BLOCK_SAMPLES];
    decode_into(1, block, &mut samples)?;
    Ok(samples)
}

/// Blocks buffered before playing starts, to bridge uneven arrival.
const START_BLOCKS: usize = 3;
/// The most blocks buffered. Past it, the oldest are dropped, so sound never
/// falls further behind the picture.
const MAX_BLOCKS: usize = 12;

/// Received sound waiting to be played.
#[derive(Debug)]
pub struct JitterBuffer {
    samples: VecDeque<i16>,
    block: usize,
    playing: bool,
}

impl JitterBuffer {
    /// For sound in blocks of `block` samples.
    pub fn new(block: usize) -> Self {
        Self {
            samples: VecDeque::new(),
            block,
            playing: false,
        }
    }

    pub fn push(&mut self, samples: &[i16]) {
        self.samples.extend(samples);
        if self.samples.len() > MAX_BLOCKS * self.block {
            let extra = self.samples.len() - START_BLOCKS * self.block;
            self.samples.drain(..extra);
        }
    }

    /// Fill `output` with the next samples, and silence once they run out.
    pub fn pull(&mut self, output: &mut [i16]) {
        self.playing |= self.samples.len() >= START_BLOCKS * self.block;
        let ready = if self.playing {
            self.samples.len().min(output.len())
        } else {
            0
        };
        for (output, sample) in output.iter_mut().zip(self.samples.drain(..ready)) {
            *output = sample;
        }
        output[ready..].fill(0);
        // After a gap, wait for a few blocks again instead of stuttering.
        self.playing &= ready == output.len();
    }

    pub fn clear(&mut self) {
        self.samples = VecDeque::new();
        self.playing = false;
    }

    pub fn is_empty(&self) -> bool {
        self.samples.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(frame: usize, hertz: f64) -> i16 {
        ((frame as f64 * hertz * std::f64::consts::TAU / 48_000.0).sin() * 12_000.0) as i16
    }

    /// Signal to noise in decibels.
    fn quality(pairs: impl Iterator<Item = (i16, i16)>) -> f64 {
        let (signal, noise) = pairs.fold((0.0, 0.0), |(signal, noise), (sent, received)| {
            let (sent, received) = (f64::from(sent), f64::from(received));
            (signal + sent * sent, noise + (sent - received).powi(2))
        });
        10.0 * (signal / noise).log10()
    }

    #[test]
    fn channels_survive_encoding_apart_from_each_other() {
        let mut encoder = AudioEncoder::<2>::default();
        let (mut left, mut right) = (Vec::new(), Vec::new());
        for block in 0..20 {
            let sent: [i16; SOUND_BLOCK_SAMPLES] = std::array::from_fn(|at| {
                let frame = block * AUDIO_BLOCK_FRAMES + at / 2;
                tone(frame, if at % 2 == 0 { 440.0 } else { 1_000.0 })
            });
            let received = decode_sound(&encoder.encode(&sent)).unwrap();
            // The step size settles during the first block.
            if block > 0 {
                let pairs = sent.into_iter().zip(received).collect::<Vec<_>>();
                left.extend(pairs.iter().step_by(2).copied());
                right.extend(pairs.iter().skip(1).step_by(2).copied());
            }
        }
        for channel in [left, right] {
            let quality = quality(channel.into_iter());
            assert!(quality > 25.0, "{quality} dB");
        }
    }

    #[test]
    fn a_lost_block_does_not_damage_the_next() {
        let mut encoder = AudioEncoder::<1>::default();
        let blocks = [0, 1, 2].map(|block| {
            let sent = std::array::from_fn(|at| tone(block * AUDIO_BLOCK_FRAMES + at, 700.0));
            (sent, encoder.encode(&sent))
        });
        let (sent, block) = &blocks[2];
        let received = decode_microphone(block).unwrap();
        let quality = quality(sent.iter().copied().zip(received));
        assert!(quality > 25.0, "{quality} dB");
    }

    #[test]
    fn extreme_samples_and_every_code_stay_in_range() {
        let mut encoder = AudioEncoder::<1>::default();
        for _ in 0..4 {
            let sent = std::array::from_fn(|at| if at % 2 == 0 { i16::MIN } else { i16::MAX });
            decode_microphone(&encoder.encode(&sent)).unwrap();
        }
        for byte in 0..=u8::MAX {
            let mut block = [byte; MICROPHONE_BLOCK_BYTES];
            block[2] = 88;
            decode_microphone(&block).unwrap();
        }
    }

    #[test]
    fn unknown_step_sizes_are_rejected_in_either_channel() {
        for channel in 0..2 {
            let mut block = [0; SOUND_BLOCK_BYTES];
            block[channel * CHANNEL_BYTES + 2] = 89;
            assert!(decode_sound(&block).is_err());
        }
    }

    #[test]
    fn requests_have_exact_lengths_and_known_bits() {
        let parse = |header, body| parse_audio_request(header, || Ok(body));
        for code in 0..4 {
            let selected = AudioSet::from_code(code).unwrap();
            assert_eq!(selected.code(), code);
            assert_eq!(
                parse([0, 0, 1], code).unwrap(),
                AudioRequest::Select(selected)
            );
        }
        assert_eq!(parse([2, 0, 243], 0).unwrap(), AudioRequest::Microphone);
        assert!(parse([0, 0, 1], 4).is_err());
        for header in [
            [0, 0, 0],
            [0, 0, 2],
            [1, 1, 230],
            [2, 0, 242],
            [2, 255, 255],
            [3, 0, 1],
        ] {
            assert!(parse(header, 0).is_err(), "{header:?}");
        }
    }

    #[test]
    fn playing_waits_for_a_few_blocks_and_again_after_a_gap() {
        let mut buffer = JitterBuffer::new(2);
        let mut output = [9; 2];
        buffer.push(&[1, 2, 3, 4]);
        buffer.pull(&mut output);
        assert_eq!(output, [0, 0]);
        buffer.push(&[5, 6]);
        for expected in [[1, 2], [3, 4], [5, 6], [0, 0]] {
            buffer.pull(&mut output);
            assert_eq!(output, expected);
        }
        buffer.push(&[7, 8]);
        buffer.pull(&mut output);
        assert_eq!(output, [0, 0]);
    }

    #[test]
    fn late_sound_is_dropped_instead_of_delayed() {
        let mut buffer = JitterBuffer::new(1);
        for sample in 0..1_000 {
            buffer.push(&[sample]);
            assert!(buffer.samples.len() <= MAX_BLOCKS);
        }
        assert_eq!(buffer.samples.back(), Some(&999));
        buffer.clear();
        assert!(buffer.is_empty());
        assert_eq!(buffer.samples.capacity(), 0);
    }
}
