//! Config-driven MDX-Net ONNX vocal isolation (44.1 kHz stereo in -> 16 kHz mono out).

use std::{
    f32::consts::PI,
    path::Path,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
};

use ort::{
    environment::Environment,
    session::{Session, builder::GraphOptimizationLevel},
    value::TensorRef,
};
use realfft::{ComplexToReal, RealFftPlanner, RealToComplex, num_complex::Complex32};

use crate::player::analysis::{SAMPLE_RATE, VOCAL_SAMPLE_RATE, resample_mono};

/// STFT and stem parameters for an MDX-Net ONNX vocal separation model.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MdxConfig {
    pub n_fft: usize,
    pub hop: usize,
    pub dim_f: usize,
    pub dim_t: usize,
    pub compensate: f32,
    /// True for Instrumental models: `vocals = mix - compensate * model(mix)`.
    pub invert_stem: bool,
}

impl MdxConfig {
    /// `UVR-MDX-NET-Inst_HQ_4.onnx` (56.3 MB, 9.71 dB vocal SDR, MIT).
    pub const INST_HQ_4: Self = Self {
        n_fft: 5120,
        hop: 1024,
        dim_f: 2560,
        dim_t: 256,
        compensate: 1.019,
        invert_stem: true,
    };

    pub const DEFAULT: Self = Self::INST_HQ_4;

    pub const fn n_bins(self) -> usize {
        self.n_fft / 2 + 1
    }

    pub const fn pad(self) -> usize {
        self.n_fft / 2
    }

    /// Samples per ONNX chunk (`hop * (dim_t - 1)` so centered STFT yields `dim_t` frames).
    pub const fn chunk_samples(self) -> usize {
        self.hop * (self.dim_t - 1)
    }

    /// Trimmed samples on each side of a chunk to hide STFT edge artifacts.
    pub const fn trim(self) -> usize {
        self.n_fft / 2
    }

    /// Valid output samples kept per chunk.
    pub const fn step(self) -> usize {
        self.chunk_samples() - 2 * self.trim()
    }

    pub const fn spec_len(self) -> usize {
        4 * self.dim_f * self.dim_t
    }
}

pub struct Separator {
    config: MdxConfig,
    session: Session,
    stft: Stft,
}

pub(super) fn environment() -> Result<&'static Environment, String> {
    static ENV: OnceLock<Result<Environment, String>> = OnceLock::new();
    ENV.get_or_init(|| {
        ort::init()
            .with_name("resonance")
            .build()
            .map_err(|error| error.to_string())
    })
    .as_ref()
    .map_err(Clone::clone)
}

/// Converts a pair of original mix and model output stereo samples into a mono vocal sample.
#[inline]
fn extract_vocal_mono(mix: [f32; 2], model_out: [f32; 2], config: MdxConfig) -> f32 {
    if config.invert_stem {
        let l = mix[0] - config.compensate * model_out[0];
        let r = mix[1] - config.compensate * model_out[1];
        (l + r) * 0.5
    } else {
        config.compensate * (model_out[0] + model_out[1]) * 0.5
    }
}

impl Separator {
    pub fn load(path: &Path, threads: usize, config: MdxConfig) -> Result<Self, String> {
        let env = environment()?;
        let mut builder = Session::builder(env)
            .map_err(|error| error.to_string())?
            .with_optimization_level(GraphOptimizationLevel::Level3)
            .map_err(|error| error.to_string())?
            .with_intra_threads(threads.clamp(1, 64))
            .map_err(|error| error.to_string())?;

        #[cfg(target_os = "macos")]
        {
            builder = builder
                .with_execution_providers([
                    ort::ep::CoreML::default().build(),
                    ort::ep::CPU::default().build(),
                ])
                .map_err(|error| error.to_string())?;
        }
        #[cfg(target_os = "windows")]
        {
            builder = builder
                .with_execution_providers([
                    ort::ep::DirectML::default().build(),
                    ort::ep::CPU::default().build(),
                ])
                .map_err(|error| error.to_string())?;
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            builder = builder
                .with_execution_providers([ort::ep::CPU::default().build()])
                .map_err(|error| error.to_string())?;
        }

        let session = builder
            .commit_from_file(path)
            .map_err(|error| error.to_string())?;
        Ok(Self {
            config,
            session,
            stft: Stft::new(config),
        })
    }

    /// Isolates vocals for `[range_start..range_end]` of `stereo_44k`, reading real `±trim`
    /// neighbor samples directly from `stereo_44k` so window boundaries have zero STFT edge
    /// artifacts, and returns 16 kHz mono samples.
    pub fn isolate_range(
        &mut self,
        stereo_44k: &[[f32; 2]],
        range_start: usize,
        range_end: usize,
        cancel: &AtomicBool,
    ) -> Result<Vec<f32>, String> {
        let total = stereo_44k.len();
        let range_start = range_start.min(total);
        let range_end = range_end.min(total);
        if range_end <= range_start {
            return Ok(Vec::new());
        }
        let cfg = self.config;
        let step = cfg.step();
        let trim = cfg.trim();
        let chunk_samples = cfg.chunk_samples();
        let spec_len = cfg.spec_len();

        let range_len = range_end - range_start;
        let n_chunks = range_len.div_ceil(step);
        let mut vocals_mono_44k = Vec::with_capacity(range_len);
        let mut chunk_in = vec![[0.0_f32; 2]; chunk_samples];
        let mut spec = vec![0.0_f32; spec_len];
        let mut chunk_out = vec![[0.0_f32; 2]; chunk_samples];

        for chunk_index in 0..n_chunks {
            if cancel.load(Ordering::Relaxed) {
                return Err("cancelled".into());
            }
            // Offset by `-trim` relative to `range_start + chunk_index * step` so valid output
            // `[trim..chunk_samples - trim]` maps directly onto this chunk's output slice while
            // pulling real audio context from neighboring samples in `stereo_44k`.
            let origin = (range_start + chunk_index * step) as isize - trim as isize;
            for (i, dst) in chunk_in.iter_mut().enumerate() {
                let src = origin + i as isize;
                *dst = if src >= 0 && (src as usize) < total {
                    stereo_44k[src as usize]
                } else {
                    [0.0, 0.0]
                };
            }

            self.stft.forward(&chunk_in, &mut spec);
            let tensor =
                TensorRef::from_array_view(([1_usize, 4, cfg.dim_f, cfg.dim_t], spec.as_slice()))
                    .map_err(|error| error.to_string())?;
            let outputs = self
                .session
                .run(ort::inputs![tensor])
                .map_err(|error| error.to_string())?;
            let (_, raw) = outputs[0]
                .try_extract_tensor::<f32>()
                .map_err(|error| error.to_string())?;
            if raw.len() != spec_len {
                return Err(format!(
                    "unexpected vocal separator output size: {} (expected {spec_len})",
                    raw.len()
                ));
            }
            self.stft.inverse(raw, &mut chunk_out);

            let take = step.min(range_len - vocals_mono_44k.len());
            for (&mix, &out) in chunk_in[trim..trim + take]
                .iter()
                .zip(&chunk_out[trim..trim + take])
            {
                vocals_mono_44k.push(extract_vocal_mono(mix, out, cfg));
            }
        }

        Ok(resample_mono(
            &vocals_mono_44k,
            VOCAL_SAMPLE_RATE,
            SAMPLE_RATE,
        ))
    }
}

/// Reusable STFT/iSTFT workspace matching `torch.stft(..., center=True)` with a periodic Hann
/// window for the configured `MdxConfig`.
struct Stft {
    config: MdxConfig,
    r2c: Arc<dyn RealToComplex<f32>>,
    c2r: Arc<dyn ComplexToReal<f32>>,
    window: Vec<f32>,
    padded: Vec<f32>,
    frame: Vec<f32>,
    spectrum: Vec<Complex32>,
    scratch_fwd: Vec<Complex32>,
    scratch_inv: Vec<Complex32>,
    ola: Vec<f32>,
    win_sum: Vec<f32>,
}

impl Stft {
    fn new(config: MdxConfig) -> Self {
        let mut planner = RealFftPlanner::<f32>::new();
        let r2c = planner.plan_fft_forward(config.n_fft);
        let c2r = planner.plan_fft_inverse(config.n_fft);
        let window: Vec<f32> = (0..config.n_fft)
            .map(|n| 0.5 - 0.5 * (2.0 * PI * n as f32 / config.n_fft as f32).cos())
            .collect();
        let padded_len = config.chunk_samples() + 2 * config.pad();
        let scratch_fwd = r2c.make_scratch_vec();
        let scratch_inv = c2r.make_scratch_vec();
        Self {
            config,
            r2c,
            c2r,
            window,
            padded: vec![0.0; padded_len],
            frame: vec![0.0; config.n_fft],
            spectrum: vec![Complex32::ZERO; config.n_bins()],
            scratch_fwd,
            scratch_inv,
            ola: vec![0.0; padded_len],
            win_sum: vec![0.0; padded_len],
        }
    }

    /// Writes `[4, dim_f, dim_t]` in channel-first layout: `[L_re, L_im, R_re, R_im]`.
    fn forward(&mut self, chunk: &[[f32; 2]], out: &mut [f32]) {
        let cfg = self.config;
        let pad = cfg.pad();
        debug_assert_eq!(chunk.len(), cfg.chunk_samples());
        debug_assert_eq!(out.len(), cfg.spec_len());
        let plane = cfg.dim_f * cfg.dim_t;

        for ch in 0..2 {
            self.padded.fill(0.0);
            for (i, sample) in chunk.iter().enumerate() {
                self.padded[pad + i] = sample[ch];
            }
            let re_base = (ch * 2) * plane;
            let im_base = (ch * 2 + 1) * plane;
            for t in 0..cfg.dim_t {
                let offset = t * cfg.hop;
                for n in 0..cfg.n_fft {
                    self.frame[n] = self.padded[offset + n] * self.window[n];
                }
                let _ = self.r2c.process_with_scratch(
                    &mut self.frame,
                    &mut self.spectrum,
                    &mut self.scratch_fwd,
                );
                for f in 0..cfg.dim_f {
                    let idx = f * cfg.dim_t + t;
                    out[re_base + idx] = self.spectrum[f].re;
                    out[im_base + idx] = self.spectrum[f].im;
                }
            }
        }
    }

    /// Reconstructs `chunk_samples` stereo samples from `[4, dim_f, dim_t]`.
    fn inverse(&mut self, spec: &[f32], out: &mut [[f32; 2]]) {
        let cfg = self.config;
        let pad = cfg.pad();
        let n_bins = cfg.n_bins();
        let chunk_samples = cfg.chunk_samples();
        debug_assert_eq!(spec.len(), cfg.spec_len());
        debug_assert_eq!(out.len(), chunk_samples);
        let plane = cfg.dim_f * cfg.dim_t;
        let inv_n = 1.0 / cfg.n_fft as f32;

        for ch in 0..2 {
            self.ola.fill(0.0);
            self.win_sum.fill(0.0);
            let re_base = (ch * 2) * plane;
            let im_base = (ch * 2 + 1) * plane;

            for t in 0..cfg.dim_t {
                self.spectrum.fill(Complex32::ZERO);
                for f in 0..cfg.dim_f {
                    let idx = f * cfg.dim_t + t;
                    self.spectrum[f] = Complex32::new(spec[re_base + idx], spec[im_base + idx]);
                }
                // realfft requires purely real DC and Nyquist bins
                self.spectrum[0].im = 0.0;
                self.spectrum[n_bins - 1].im = 0.0;

                let _ = self.c2r.process_with_scratch(
                    &mut self.spectrum,
                    &mut self.frame,
                    &mut self.scratch_inv,
                );
                let offset = t * cfg.hop;
                for n in 0..cfg.n_fft {
                    let w = self.window[n];
                    self.ola[offset + n] += self.frame[n] * inv_n * w;
                    self.win_sum[offset + n] += w * w;
                }
            }

            for i in 0..chunk_samples {
                let denom = self.win_sum[pad + i];
                out[i][ch] = if denom > 1e-8 {
                    self.ola[pad + i] / denom
                } else {
                    0.0
                };
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stft_istft_roundtrips_bandlimited_stereo_signal() {
        let cfg = MdxConfig::DEFAULT;
        let mut stft = Stft::new(cfg);
        let chunk_samples = cfg.chunk_samples();
        let trim = cfg.trim();
        let input: Vec<[f32; 2]> = (0..chunk_samples)
            .map(|i| {
                let t = i as f64 / f64::from(VOCAL_SAMPLE_RATE);
                [
                    (2.0 * std::f64::consts::PI * 440.0 * t).sin() as f32,
                    (2.0 * std::f64::consts::PI * 880.0 * t).cos() as f32,
                ]
            })
            .collect();
        let mut spec = vec![0.0_f32; cfg.spec_len()];
        let mut reconstructed = vec![[0.0_f32; 2]; chunk_samples];
        stft.forward(&input, &mut spec);
        stft.inverse(&spec, &mut reconstructed);

        let interior_err = input[cfg.n_fft..chunk_samples - cfg.n_fft]
            .iter()
            .zip(&reconstructed[cfg.n_fft..chunk_samples - cfg.n_fft])
            .fold(0.0_f32, |acc, (&a, &b)| {
                acc.max((a[0] - b[0]).abs()).max((a[1] - b[1]).abs())
            });
        assert!(
            interior_err < 1e-5,
            "interior reconstruction error: {interior_err}"
        );
        let edge_err = input[trim..chunk_samples - trim]
            .iter()
            .zip(&reconstructed[trim..chunk_samples - trim])
            .fold(0.0_f32, |acc, (&a, &b)| {
                acc.max((a[0] - b[0]).abs()).max((a[1] - b[1]).abs())
            });
        assert!(edge_err < 5e-3, "edge reconstruction error: {edge_err}");
    }

    #[test]
    fn inverted_stem_subtracts_compensated_instrumental() {
        let mix = [0.8_f32, 0.4];
        let inst = [0.5_f32, 0.2];
        let inv = extract_vocal_mono(mix, inst, MdxConfig::INST_HQ_4);
        let expected = ((0.8 - 1.019 * 0.5) + (0.4 - 1.019 * 0.2)) * 0.5;
        assert!((inv - expected).abs() < 1e-6);

        let direct_cfg = MdxConfig {
            compensate: 1.009,
            invert_stem: false,
            ..MdxConfig::INST_HQ_4
        };
        let direct = extract_vocal_mono(mix, inst, direct_cfg);
        let expected_direct = 1.009 * (0.5 + 0.2) * 0.5;
        assert!((direct - expected_direct).abs() < 1e-6);
    }

    /// Runs `UVR-MDX-NET-Inst_HQ_4.onnx` on a short synthetic stereo clip when installed
    /// (or pointed to by `VOCALS_MODEL_PATH`).
    #[test]
    #[ignore]
    fn onnx_model_runs_and_returns_16khz_mono() {
        let path = std::env::var_os("VOCALS_MODEL_PATH")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| crate::transcribe::models::Asset::Vocals.path());
        let mut sep =
            Separator::load(&path, 2, MdxConfig::DEFAULT).expect("load vocal separator");
        let clip: Vec<[f32; 2]> = (0..VOCAL_SAMPLE_RATE as usize * 2)
            .map(|i| {
                let s = (2.0 * PI * 440.0 * i as f32 / VOCAL_SAMPLE_RATE as f32).sin() * 0.5;
                [s, s]
            })
            .collect();
        let cancel = AtomicBool::new(false);
        let out = sep
            .isolate_range(&clip, 0, clip.len(), &cancel)
            .expect("separate clip");
        assert!(out.len().abs_diff(SAMPLE_RATE as usize * 2) <= 16);
        assert!(out.iter().all(|s| s.is_finite()));
        let cancelled = AtomicBool::new(true);
        assert!(sep.isolate_range(&clip, 0, clip.len(), &cancelled).is_err());
        assert!(
            sep.isolate_range(&[], 0, 0, &cancel)
                .expect("empty clip")
                .is_empty()
        );
    }
}
