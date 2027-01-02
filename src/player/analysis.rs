//! A track as plain samples, for speech recognition.

use std::{
    f32::consts::PI,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use super::{
    audio::{
        buffer::HttpSource,
        decode::{Decoder, Input},
        hls::HlsSource,
    },
    hooks,
};
use crate::{
    innertube::{Error, Result},
    models::Track,
    soundcloud::media,
    sources::{self, Audio},
};

pub const SAMPLE_RATE: u32 = 16_000;
/// MDX-Net expects 44.1 kHz stereo input.
pub const VOCAL_SAMPLE_RATE: u32 = 44_100;
/// Longer tracks are mixes; only their beginning is read.
pub const LONGEST_SECONDS: usize = 600;

/// The file of a track that is on this computer. Called on the UI thread.
pub fn file_of(track: &Track) -> Option<PathBuf> {
    if track.is_local() {
        hooks::local_file(&track.id)
    } else {
        hooks::cached_file(&track.id)
    }
}

/// Stops the decoder when the future that waits for it is dropped.
struct CancelOnDrop(Arc<AtomicBool>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

async fn open_input(track: Track, file: Option<PathBuf>) -> Result<Input> {
    match file {
        Some(path) => Ok(Input::File(path)),
        None if track.is_local() => Err(Error::NotFound),
        None => stream(&track.id).await,
    }
}

/// The first ten minutes of a track, 16 kHz mono. Runs inside [`crate::runtime::io`].
pub async fn samples(track: Track, file: Option<PathBuf>) -> Result<Vec<f32>> {
    let input = open_input(track, file).await?;
    let cancel = CancelOnDrop(Arc::default());
    let stop = cancel.0.clone();
    let decoded = tokio::task::spawn_blocking(move || decode(input, stop)).await;
    drop(cancel);
    decoded.map_err(|error| Error::Unplayable(error.to_string()))?
}

/// The first ten minutes of a track, 44.1 kHz stereo, for vocal separation. Runs inside
/// [`crate::runtime::io`].
pub async fn stereo_samples(track: Track, file: Option<PathBuf>) -> Result<Vec<[f32; 2]>> {
    let input = open_input(track, file).await?;
    let cancel = CancelOnDrop(Arc::default());
    let stop = cancel.0.clone();
    let decoded = tokio::task::spawn_blocking(move || decode_stereo(input, stop)).await;
    drop(cancel);
    decoded.map_err(|error| Error::Unplayable(error.to_string()))?
}

/// Resamples a mono buffer between two sample rates through the windowed sinc filter.
pub fn resample_mono(samples: &[f32], from: u32, to: u32) -> Vec<f32> {
    if from == to || samples.is_empty() {
        return samples.to_vec();
    }
    let expected = (samples.len() as u64 * u64::from(to) / u64::from(from)) as usize;
    let mut out = Vec::with_capacity(expected + 16);
    let mut resampler = Resampler::new(from, to);
    resampler.push(samples.iter().copied(), &mut out);
    resampler.finish(&mut out);
    out
}

/// The stream without the cache of played tracks behind it.
async fn stream(track_id: &str) -> Result<Input> {
    Ok(match sources::resolve(track_id).await? {
        Audio::Youtube(stream) => Input::Http(Arc::new(HttpSource::start_youtube(
            track_id.to_owned(),
            stream,
            None,
        ))),
        Audio::SoundCloud(stream) if stream.preview => {
            return Err(Error::Unplayable(
                "SoundCloud offers only a preview of this track".into(),
            ));
        }
        Audio::SoundCloud(stream) => match stream.body {
            media::Body::File { url, length } => {
                Input::Http(Arc::new(HttpSource::start(url, length, None)))
            }
            media::Body::Hls(segments) => {
                Input::Hls(Arc::new(HlsSource::start(segments, None, media::fetch)))
            }
        },
    })
}

fn decode(input: Input, cancel: Arc<AtomicBool>) -> Result<Vec<f32>> {
    let failed = |error: symphonia::core::errors::Error| {
        input
            .error()
            .unwrap_or_else(|| Error::Unplayable(error.to_string()))
    };
    let mut decoder = Decoder::open(input.clone(), cancel.clone()).map_err(failed)?;
    let mut emphasis: Option<CenterEmphasis> = None;
    let mut resampler: Option<Resampler> = None;
    let mut frames = Vec::new();
    let mut emphasized = Vec::new();
    let mut out = Vec::new();
    let longest = LONGEST_SECONDS * SAMPLE_RATE as usize;
    while out.len() < longest && !cancel.load(Ordering::Relaxed) {
        frames.clear();
        if !decoder.next(&mut frames).map_err(failed)? {
            break;
        }
        // the rate is certain once a packet is decoded
        emphasized.clear();
        emphasis
            .get_or_insert_with(|| CenterEmphasis::new(decoder.sample_rate))
            .process(&frames, &mut emphasized);
        resampler
            .get_or_insert_with(|| Resampler::new(decoder.sample_rate, SAMPLE_RATE))
            .push(emphasized.iter().copied(), &mut out);
    }
    if let Some(error) = input.error() {
        return Err(error);
    }
    if let Some(mut resampler) = resampler {
        resampler.finish(&mut out);
    }
    out.truncate(longest);
    out.shrink_to_fit();
    Ok(out)
}

fn decode_stereo(input: Input, cancel: Arc<AtomicBool>) -> Result<Vec<[f32; 2]>> {
    let failed = |error: symphonia::core::errors::Error| {
        input
            .error()
            .unwrap_or_else(|| Error::Unplayable(error.to_string()))
    };
    let mut decoder = Decoder::open(input.clone(), cancel.clone()).map_err(failed)?;
    let mut resamplers: Option<(Resampler, Resampler)> = None;
    let mut frames = Vec::new();
    let mut left_out = Vec::new();
    let mut right_out = Vec::new();
    let mut out = Vec::new();
    let longest = LONGEST_SECONDS * VOCAL_SAMPLE_RATE as usize;
    while out.len() < longest && !cancel.load(Ordering::Relaxed) {
        frames.clear();
        if !decoder.next(&mut frames).map_err(failed)? {
            break;
        }
        if decoder.sample_rate == VOCAL_SAMPLE_RATE {
            out.extend_from_slice(&frames);
        } else {
            let (left, right) = resamplers.get_or_insert_with(|| {
                (
                    Resampler::new(decoder.sample_rate, VOCAL_SAMPLE_RATE),
                    Resampler::new(decoder.sample_rate, VOCAL_SAMPLE_RATE),
                )
            });
            left_out.clear();
            right_out.clear();
            left.push(frames.iter().map(|[l, _]| *l), &mut left_out);
            right.push(frames.iter().map(|[_, r]| *r), &mut right_out);
            out.extend(
                left_out
                    .iter()
                    .zip(right_out.iter())
                    .map(|(&l, &r)| [l, r]),
            );
        }
    }
    if let Some(error) = input.error() {
        return Err(error);
    }
    if let Some((mut left, mut right)) = resamplers {
        left_out.clear();
        right_out.clear();
        left.finish(&mut left_out);
        right.finish(&mut right_out);
        out.extend(
            left_out
                .iter()
                .zip(right_out.iter())
                .map(|(&l, &r)| [l, r]),
        );
    }
    out.truncate(longest);
    out.shrink_to_fit();
    Ok(out)
}

/// Zero crossings of the filter on each side.
const LOBES: f64 = 12.;

/// Fast-path vocal emphasis before 16 kHz resampling: 120 Hz high-pass to strip kick/sub-bass
/// rumble plus a smoothed center-dominance gate that attenuates wide panned instruments without
/// killing double-tracked vocals.
struct CenterEmphasis {
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
    x1: f32,
    x2: f32,
    y1: f32,
    y2: f32,
    block_size: usize,
    gain: f32,
}

impl CenterEmphasis {
    fn new(sample_rate: u32) -> Self {
        let rate = sample_rate.max(8_000) as f64;
        // 2nd-order Butterworth high-pass at 120 Hz
        let w0 = 2.0 * std::f64::consts::PI * 120.0 / rate;
        let cos = w0.cos();
        let alpha = w0.sin() / std::f64::consts::SQRT_2;
        let a0 = 1.0 + alpha;
        Self {
            b0: ((1.0 + cos) * 0.5 / a0) as f32,
            b1: (-(1.0 + cos) / a0) as f32,
            b2: ((1.0 + cos) * 0.5 / a0) as f32,
            a1: (-2.0 * cos / a0) as f32,
            a2: ((1.0 - alpha) / a0) as f32,
            x1: 0.0,
            x2: 0.0,
            y1: 0.0,
            y2: 0.0,
            block_size: ((sample_rate as usize) / 50).max(1),
            gain: 1.0,
        }
    }

    fn process(&mut self, stereo: &[[f32; 2]], out: &mut Vec<f32>) {
        out.reserve(stereo.len());
        for block in stereo.chunks(self.block_size) {
            let (mut mid_sq, mut side_sq) = (0.0_f32, 0.0_f32);
            for &[l, r] in block {
                let m = (l + r) * 0.5;
                let s = (l - r) * 0.5;
                mid_sq += m * m;
                side_sq += s * s;
            }
            let n = block.len() as f32;
            let mid_rms = (mid_sq / n).sqrt();
            let side_rms = (side_sq / n).sqrt();
            let target = if mid_rms + side_rms < 1e-6 {
                1.0
            } else {
                (mid_rms / (mid_rms + 0.35 * side_rms)).clamp(0.45, 1.0)
            };
            let step = (target - self.gain) / n;
            for &[l, r] in block {
                self.gain += step;
                let x = (l + r) * 0.5 * self.gain;
                let y = self.b0 * x + self.b1 * self.x1 + self.b2 * self.x2
                    - self.a1 * self.y1
                    - self.a2 * self.y2;
                self.x2 = self.x1;
                self.x1 = x;
                self.y2 = self.y1;
                self.y1 = y;
                out.push(y);
            }
        }
    }
}

/// Converts to [`SAMPLE_RATE`] through a windowed sinc, so that cymbals do not fold into speech.
struct Resampler {
    /// Input samples per output sample.
    step: f64,
    /// How many input samples the filter reaches to each side.
    reach: usize,
    /// Relative to the input rate.
    cutoff: f64,
    held: Vec<f32>,
    /// The position of the next output sample in `held`.
    at: f64,
}

impl Resampler {
    fn new(from: u32, to: u32) -> Self {
        let step = f64::from(from) / f64::from(to);
        let cutoff = (1. / step).min(1.);
        let reach = (LOBES / cutoff).ceil() as usize;
        Self {
            step,
            reach,
            cutoff,
            // silence before the first sample
            held: vec![0.; reach],
            at: reach as f64,
        }
    }

    fn push(&mut self, samples: impl Iterator<Item = f32>, out: &mut Vec<f32>) {
        self.held.extend(samples);
        while self.at as usize + self.reach + 1 < self.held.len() {
            out.push(self.sample());
            self.at += self.step;
        }
        let done = (self.at as usize).saturating_sub(self.reach);
        self.held.drain(..done);
        self.at -= done as f64;
    }

    /// Gives out what still waits for input after it.
    fn finish(&mut self, out: &mut Vec<f32>) {
        let silence = std::iter::repeat_n(0., self.reach + 1);
        self.push(silence, out);
    }

    fn sample(&self) -> f32 {
        let center = self.at as usize;
        let from = center + 1 - self.reach;
        let (mut sum, mut weights) = (0., 0.);
        for (index, sample) in self.held[from..center + self.reach + 1].iter().enumerate() {
            let distance = ((from + index) as f64 - self.at) as f32;
            let turn = PI * distance * self.cutoff as f32;
            let sinc = if turn.abs() < 1e-6 {
                1.
            } else {
                turn.sin() / turn
            };
            let window = 0.5 + 0.5 * (PI * distance / (self.reach + 1) as f32).cos();
            sum += sample * sinc * window;
            weights += sinc * window;
        }
        sum / weights
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resampled(rate: u32, frequency: f32) -> Vec<f32> {
        let input: Vec<f32> = (0..rate)
            .map(|i| (2. * PI * frequency * i as f32 / rate as f32).sin())
            .collect();
        let mut resampler = Resampler::new(rate, SAMPLE_RATE);
        let mut out = Vec::new();
        for chunk in input.chunks(1024) {
            resampler.push(chunk.iter().copied(), &mut out);
        }
        resampler.finish(&mut out);
        out
    }

    #[test]
    fn speech_passes_and_what_16_khz_cannot_hold_does_not() {
        let loudest = |samples: &[f32]| {
            samples[800..15_000]
                .iter()
                .fold(0_f32, |a, b| a.max(b.abs()))
        };
        for rate in [44_100, 48_000, 22_050] {
            let low = resampled(rate, 440.);
            assert!(low.len().abs_diff(16_000) <= 2, "{rate}: {}", low.len());
            let expected = (2. * PI * 440. * 4000. / 16_000_f32).sin();
            assert!((low[4000] - expected).abs() < 0.02, "{rate}");
            assert!((loudest(&low) - 1.).abs() < 0.02, "{rate}");
        }
        assert!(loudest(&resampled(44_100, 12_000.)) < 0.02);
    }

    #[test]
    fn resample_mono_converts_44100_to_16000() {
        let input: Vec<f32> = (0..VOCAL_SAMPLE_RATE)
            .map(|i| (2. * PI * 440. * i as f32 / VOCAL_SAMPLE_RATE as f32).sin())
            .collect();
        let out = resample_mono(&input, VOCAL_SAMPLE_RATE, SAMPLE_RATE);
        assert!(out.len().abs_diff(SAMPLE_RATE as usize) <= 2);
        let expected = (2. * PI * 440. * 4000. / SAMPLE_RATE as f32).sin();
        assert!((out[4000] - expected).abs() < 0.02);
    }

    #[test]
    fn center_emphasis_attenuates_wide_side_and_keeps_center() {
        let rate = 44_100_u32;
        let len = rate as usize / 2;
        let center: Vec<[f32; 2]> = (0..len)
            .map(|i| {
                let s = (2. * PI * 440. * i as f32 / rate as f32).sin();
                [s, s]
            })
            .collect();
        let wide: Vec<[f32; 2]> = (0..len)
            .map(|i| {
                let c = (2. * PI * 440. * i as f32 / rate as f32).sin() * 0.2;
                let s = (2. * PI * 660. * i as f32 / rate as f32).sin() * 0.8;
                [c + s, c - s]
            })
            .collect();
        let (mut out_center, mut out_wide) = (Vec::new(), Vec::new());
        CenterEmphasis::new(rate).process(&center, &mut out_center);
        CenterEmphasis::new(rate).process(&wide, &mut out_wide);
        let rms = |xs: &[f32]| {
            let tail = &xs[xs.len() / 2..];
            (tail.iter().map(|x| x * x).sum::<f32>() / tail.len() as f32).sqrt()
        };
        assert!(rms(&out_center) > 0.65);
        // Wide mix has mid_rms = 0.2/sqrt(2) ~= 0.141, attenuated below raw mid
        assert!(rms(&out_wide) < 0.11);
    }
}
