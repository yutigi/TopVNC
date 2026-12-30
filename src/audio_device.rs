//! Audio device streams, converted between each device's own format and the
//! 48 kHz blocks of a session. Dropping a stream releases its device.

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{ErrorKind, FromSample, Sample, SampleFormat, SizedSample, SupportedStreamConfig};
use topvnc_rfb::protocol::{AUDIO_BLOCK_FRAMES, AUDIO_SAMPLE_RATE};

pub use cpal::{Device, Stream};

pub fn speakers() -> Result<Device, String> {
    cpal::default_host()
        .default_output_device()
        .ok_or_else(|| "no audio output device".into())
}

pub fn microphone() -> Result<Device, String> {
    cpal::default_host()
        .default_input_device()
        .ok_or_else(|| "no microphone".into())
}

fn describe(error: cpal::Error) -> String {
    match error.kind() {
        ErrorKind::PermissionDenied => "the operating system denied access".into(),
        _ => error.to_string(),
    }
}

/// Whether a stream that reported `error` has ended.
fn is_fatal(error: &cpal::Error) -> bool {
    !matches!(
        error.kind(),
        ErrorKind::Xrun | ErrorKind::RealtimeDenied | ErrorKind::DeviceChanged
    )
}

/// Moves along a stream of frames at one rate to give frames at another, by
/// linear interpolation. At equal rates, samples pass through unchanged.
#[derive(Clone, Copy)]
struct Resampler {
    /// Input frames per output frame.
    step: f64,
    /// The next output frame's place between the last two input frames.
    position: f64,
    last: [f32; 2],
    current: [f32; 2],
}

impl Resampler {
    fn new(from: u32, to: u32) -> Self {
        Self {
            step: f64::from(from) / f64::from(to),
            // Take an input frame before giving the first output frame.
            position: 1.0,
            last: [0.0; 2],
            current: [0.0; 2],
        }
    }

    fn needs_input(&self) -> bool {
        self.position >= 1.0
    }

    fn input(&mut self, frame: [f32; 2]) {
        self.last = self.current;
        self.current = frame;
        self.position -= 1.0;
    }

    fn output(&mut self) -> [f32; 2] {
        let at = self.position as f32;
        self.position += self.step;
        [0, 1].map(|side| self.last[side] + (self.current[side] - self.last[side]) * at)
    }
}

/// The left and right of a device frame. Surround channels are mixed in, so
/// that speech in the center is not lost.
fn stereo(frame: &[f32]) -> [f32; 2] {
    match *frame {
        [] => [0.0; 2],
        [mono] => [mono; 2],
        // Front left and right, center, subwoofer, and the surrounds.
        [left, right, center, _, back_left, back_right, ..] => [
            left + 0.7 * (center + back_left),
            right + 0.7 * (center + back_right),
        ],
        [left, right, ..] => [left, right],
    }
}

/// Gathers device samples into session blocks of `CHANNELS` channels.
struct BlockBuilder<const SAMPLES: usize> {
    device_channels: usize,
    resampler: Resampler,
    block: [i16; SAMPLES],
    filled: usize,
}

impl<const SAMPLES: usize> BlockBuilder<SAMPLES> {
    const CHANNELS: usize = SAMPLES / AUDIO_BLOCK_FRAMES;

    fn new(device_channels: usize, rate: u32) -> Self {
        Self {
            device_channels,
            resampler: Resampler::new(rate, AUDIO_SAMPLE_RATE),
            block: [0; SAMPLES],
            filled: 0,
        }
    }

    fn push(&mut self, samples: &[f32], deliver: &mut impl FnMut(&[i16; SAMPLES])) {
        for frame in samples.chunks_exact(self.device_channels) {
            self.resampler.input(stereo(frame));
            while !self.resampler.needs_input() {
                let [left, right] = self.resampler.output();
                let frame = if Self::CHANNELS == 1 {
                    [(left + right) / 2.0, 0.0]
                } else {
                    [left, right]
                };
                for sample in &frame[..Self::CHANNELS] {
                    self.block[self.filled] = i16::from_sample(sample.clamp(-1.0, 1.0));
                    self.filled += 1;
                }
                if self.filled == SAMPLES {
                    deliver(&self.block);
                    self.filled = 0;
                }
            }
        }
    }
}

/// Spreads session blocks over a device's channels, at its rate.
struct BlockPlayer<const SAMPLES: usize> {
    device_channels: usize,
    resampler: Resampler,
    block: [i16; SAMPLES],
    used: usize,
}

impl<const SAMPLES: usize> BlockPlayer<SAMPLES> {
    const CHANNELS: usize = SAMPLES / AUDIO_BLOCK_FRAMES;

    fn new(device_channels: usize, rate: u32) -> Self {
        Self {
            device_channels,
            resampler: Resampler::new(AUDIO_SAMPLE_RATE, rate),
            block: [0; SAMPLES],
            used: SAMPLES,
        }
    }

    fn fill(&mut self, output: &mut [f32], source: &mut impl FnMut(&mut [i16; SAMPLES])) {
        for frame in output.chunks_exact_mut(self.device_channels) {
            while self.resampler.needs_input() {
                if self.used == SAMPLES {
                    source(&mut self.block);
                    self.used = 0;
                }
                let samples = &self.block[self.used..self.used + Self::CHANNELS];
                self.used += Self::CHANNELS;
                let left = f32::from_sample(samples[0]);
                let right = samples
                    .get(1)
                    .map_or(left, |right| f32::from_sample(*right));
                self.resampler.input([left, right]);
            }
            let [left, right] = self.resampler.output();
            match frame {
                [mono] => *mono = (left + right) / 2.0,
                [first, second, rest @ ..] => {
                    (*first, *second) = (left, right);
                    rest.fill(0.0);
                }
                [] => {}
            }
        }
    }
}

/// Run `$run::<T>` for the sample type of `$format`.
macro_rules! with_sample_type {
    ($format:expr, $run:ident($($argument:expr),*)) => {
        match $format {
            SampleFormat::F32 => $run::<f32, SAMPLES>($($argument),*),
            SampleFormat::I16 => $run::<i16, SAMPLES>($($argument),*),
            SampleFormat::I32 => $run::<i32, SAMPLES>($($argument),*),
            SampleFormat::U8 => $run::<u8, SAMPLES>($($argument),*),
            SampleFormat::U16 => $run::<u16, SAMPLES>($($argument),*),
            SampleFormat::F64 => $run::<f64, SAMPLES>($($argument),*),
            format => Err(format!("the audio device uses {format} samples")),
        }
    };
}

/// Capture 10 ms blocks of `SAMPLES` samples. On Windows, an output device
/// gives what it plays. `deliver` and `failed` run on the device's thread;
/// after `failed`, the stream is dead.
pub fn capture<const SAMPLES: usize>(
    device: &Device,
    deliver: impl FnMut(&[i16; SAMPLES]) + Send + 'static,
    failed: impl FnMut(String) + Send + 'static,
) -> Result<Stream, String> {
    let config = if device.supports_input() {
        device.default_input_config()
    } else {
        device.default_output_config()
    }
    .map_err(describe)?;
    with_sample_type!(
        config.sample_format(),
        capture_as(device, config, deliver, failed)
    )
}

fn capture_as<T, const SAMPLES: usize>(
    device: &Device,
    config: SupportedStreamConfig,
    mut deliver: impl FnMut(&[i16; SAMPLES]) + Send + 'static,
    mut failed: impl FnMut(String) + Send + 'static,
) -> Result<Stream, String>
where
    T: SizedSample,
    f32: FromSample<T>,
{
    let mut blocks = BlockBuilder::<SAMPLES>::new(config.channels().into(), config.sample_rate());
    let mut samples = Vec::new();
    let stream = device
        .build_input_stream(
            config.into(),
            move |data: &[T], _| {
                samples.clear();
                samples.extend(data.iter().map(|sample| f32::from_sample(*sample)));
                blocks.push(&samples, &mut deliver);
            },
            move |error| {
                if is_fatal(&error) {
                    failed(describe(error));
                }
            },
            None,
        )
        .map_err(describe)?;
    stream.play().map_err(describe)?;
    Ok(stream)
}

/// Play the 10 ms blocks that `source` fills in. See [`capture`] about the
/// threads.
pub fn play<const SAMPLES: usize>(
    device: &Device,
    source: impl FnMut(&mut [i16; SAMPLES]) + Send + 'static,
    failed: impl FnMut(String) + Send + 'static,
) -> Result<Stream, String> {
    let config = device.default_output_config().map_err(describe)?;
    with_sample_type!(
        config.sample_format(),
        play_as(device, config, source, failed)
    )
}

fn play_as<T, const SAMPLES: usize>(
    device: &Device,
    config: SupportedStreamConfig,
    mut source: impl FnMut(&mut [i16; SAMPLES]) + Send + 'static,
    mut failed: impl FnMut(String) + Send + 'static,
) -> Result<Stream, String>
where
    T: SizedSample + FromSample<f32>,
{
    let mut blocks = BlockPlayer::<SAMPLES>::new(config.channels().into(), config.sample_rate());
    let mut samples = Vec::new();
    let stream = device
        .build_output_stream(
            config.into(),
            move |data: &mut [T], _| {
                samples.resize(data.len(), 0.0);
                blocks.fill(&mut samples, &mut source);
                for (output, sample) in data.iter_mut().zip(&samples) {
                    *output = T::from_sample(*sample);
                }
            },
            move |error| {
                if is_fatal(&error) {
                    failed(describe(error));
                }
            },
            None,
        )
        .map_err(describe)?;
    stream.play().map_err(describe)?;
    Ok(stream)
}

#[cfg(test)]
mod tests {
    use super::*;
    use topvnc::{MICROPHONE_BLOCK_SAMPLES, SOUND_BLOCK_SAMPLES};

    fn build<const SAMPLES: usize>(channels: usize, rate: u32, samples: &[f32]) -> Vec<i16> {
        let mut blocks = BlockBuilder::<SAMPLES>::new(channels, rate);
        let mut built = Vec::new();
        for part in samples.chunks(channels * 7) {
            blocks.push(part, &mut |block| built.extend_from_slice(block));
        }
        built
    }

    #[test]
    fn a_second_of_any_rate_becomes_a_second_of_blocks() {
        for rate in [16_000, 44_100, 48_000, 96_000] {
            let second = vec![0.5; rate as usize * 2];
            let blocks = build::<SOUND_BLOCK_SAMPLES>(2, rate, &second).len() / SOUND_BLOCK_SAMPLES;
            assert!((99..=100).contains(&blocks), "{rate}: {blocks}");

            let (mut asked, mut output) = (0, second);
            BlockPlayer::<SOUND_BLOCK_SAMPLES>::new(2, rate).fill(&mut output, &mut |block| {
                asked += 1;
                block.fill(16_384);
            });
            assert!((100..=101).contains(&asked), "{rate}: {asked}");
            assert!((output[output.len() - 1] - 0.5).abs() < 1e-3);
        }
    }

    #[test]
    fn channels_are_mapped_and_loud_samples_do_not_wrap() {
        let frames = |frame: &[f32]| frame.repeat(2 * AUDIO_BLOCK_FRAMES);
        let last = |samples: Vec<i16>, count: usize| samples[samples.len() - count..].to_vec();
        let near = |sample: i16, expected: f32| {
            assert!(
                (f32::from(sample) / 32_768.0 - expected).abs() < 1e-3,
                "{sample}"
            );
        };
        let two = last(
            build::<SOUND_BLOCK_SAMPLES>(2, 48_000, &frames(&[0.25, -0.5])),
            2,
        );
        near(two[0], 0.25);
        near(two[1], -0.5);
        let mono = last(build::<SOUND_BLOCK_SAMPLES>(1, 48_000, &frames(&[0.25])), 2);
        near(mono[0], 0.25);
        near(mono[1], 0.25);
        // The center of 5.1 sound is heard on both sides.
        let center = frames(&[0.0, 0.0, 0.5, 0.0, 0.0, 0.0]);
        let center = last(build::<SOUND_BLOCK_SAMPLES>(6, 48_000, &center), 2);
        near(center[0], 0.35);
        near(center[1], 0.35);
        let microphone = frames(&[0.5, 0.0]);
        near(
            last(build::<MICROPHONE_BLOCK_SAMPLES>(2, 48_000, &microphone), 1)[0],
            0.25,
        );
        let loud = last(
            build::<SOUND_BLOCK_SAMPLES>(2, 48_000, &frames(&[3.0, -3.0])),
            2,
        );
        assert_eq!(loud, [i16::MAX, i16::MIN]);

        let mut output = [9.0; 4 * 10];
        BlockPlayer::<MICROPHONE_BLOCK_SAMPLES>::new(4, 48_000)
            .fill(&mut output, &mut |block| block.fill(16_384));
        assert_eq!(output[36..], [0.5, 0.5, 0.0, 0.0]);
    }
}
