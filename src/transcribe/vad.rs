//! Silero VAD v6.2.0 ONNX runner (16 kHz mono -> per-20 ms frame speech probabilities).

use std::{
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
};

use ort::{
    session::{Session, builder::GraphOptimizationLevel},
    value::TensorRef,
};

use super::vocals;
use crate::player::analysis::SAMPLE_RATE;

/// Silero VAD v6.2.0 16 kHz frame size (32 ms) and prepended context (4 ms).
const VAD_FRAME_SAMPLES: usize = 512;
const VAD_CONTEXT_SAMPLES: usize = 64;
const VAD_INPUT_SAMPLES: usize = VAD_CONTEXT_SAMPLES + VAD_FRAME_SAMPLES;
const VAD_STATE_LEN: usize = 2 * 128;
const VAD_FRAME_MS: usize = 32;
const ENVELOPE_FRAME_MS: usize = 20;

pub struct SileroVad {
    session: Session,
}

impl SileroVad {
    pub fn load(path: &Path) -> Result<Self, String> {
        let env = vocals::environment()?;
        let session = Session::builder(env)
            .map_err(|error| error.to_string())?
            .with_optimization_level(GraphOptimizationLevel::Level3)
            .map_err(|error| error.to_string())?
            .with_intra_threads(1)
            .map_err(|error| error.to_string())?
            .with_execution_providers([ort::ep::CPU::default().build()])
            .map_err(|error| error.to_string())?
            .commit_from_file(path)
            .map_err(|error| error.to_string())?;
        Ok(Self { session })
    }

    /// Runs Silero VAD on 16 kHz mono audio and returns speech probabilities (`0.0..=1.0`)
    /// resampled onto the 20 ms `VocalEnvelope` grid of length `n_20ms_frames`.
    pub fn probs_20ms(
        &mut self,
        samples_16k: &[f32],
        n_20ms_frames: usize,
        cancel: &AtomicBool,
    ) -> Result<Vec<f32>, String> {
        if samples_16k.is_empty() || n_20ms_frames == 0 {
            return Ok(Vec::new());
        }
        let n_vad_frames = samples_16k.len().div_ceil(VAD_FRAME_SAMPLES);
        let mut probs_32ms = Vec::with_capacity(n_vad_frames);
        let mut state = vec![0.0_f32; VAD_STATE_LEN];
        let mut input = vec![0.0_f32; VAD_INPUT_SAMPLES];
        let sr = [i64::from(SAMPLE_RATE)];

        for frame_idx in 0..n_vad_frames {
            if frame_idx % 64 == 0 && cancel.load(Ordering::Relaxed) {
                return Err("cancelled".into());
            }
            if frame_idx > 0 {
                input.copy_within(VAD_INPUT_SAMPLES - VAD_CONTEXT_SAMPLES.., 0);
            }
            let start = frame_idx * VAD_FRAME_SAMPLES;
            let avail = (samples_16k.len() - start).min(VAD_FRAME_SAMPLES);
            input[VAD_CONTEXT_SAMPLES..VAD_CONTEXT_SAMPLES + avail]
                .copy_from_slice(&samples_16k[start..start + avail]);
            if avail < VAD_FRAME_SAMPLES {
                input[VAD_CONTEXT_SAMPLES + avail..].fill(0.0);
            }

            let input_tensor =
                TensorRef::from_array_view(([1_usize, VAD_INPUT_SAMPLES], input.as_slice()))
                    .map_err(|error| error.to_string())?;
            let state_tensor = TensorRef::from_array_view(([2_usize, 1, 128], state.as_slice()))
                .map_err(|error| error.to_string())?;
            let sr_tensor = TensorRef::from_array_view(([0_usize; 0], sr.as_slice()))
                .map_err(|error| error.to_string())?;

            let outputs = self
                .session
                .run(ort::inputs![
                    "input" => input_tensor,
                    "state" => state_tensor,
                    "sr" => sr_tensor,
                ])
                .map_err(|error| error.to_string())?;

            let (_, out_prob) = outputs[0]
                .try_extract_tensor::<f32>()
                .map_err(|error| error.to_string())?;
            let (_, next_state) = outputs[1]
                .try_extract_tensor::<f32>()
                .map_err(|error| error.to_string())?;
            if next_state.len() != VAD_STATE_LEN {
                return Err(format!(
                    "unexpected Silero VAD state size: {}",
                    next_state.len()
                ));
            }
            probs_32ms.push(out_prob.first().copied().unwrap_or(0.0).clamp(0.0, 1.0));
            state.copy_from_slice(next_state);
        }

        Ok(resample_32ms_to_20ms(&probs_32ms, n_20ms_frames))
    }
}

pub(crate) fn resample_32ms_to_20ms(probs_32ms: &[f32], n_20ms_frames: usize) -> Vec<f32> {
    if probs_32ms.is_empty() || n_20ms_frames == 0 {
        return Vec::new();
    }
    let last = probs_32ms.len() - 1;
    (0..n_20ms_frames)
        .map(|f| {
            let idx = ((f * ENVELOPE_FRAME_MS) / VAD_FRAME_MS).min(last);
            probs_32ms[idx]
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resample_32ms_to_20ms_preserves_length_and_values() {
        let p = [0.1_f32, 0.9, 0.2];
        let mapped = resample_32ms_to_20ms(&p, 5);
        assert_eq!(mapped.len(), 5);
        assert_eq!(mapped[0], 0.1); // 0 ms -> idx 0
        assert_eq!(mapped[1], 0.1); // 20 ms -> idx 0
        assert_eq!(mapped[2], 0.9); // 40 ms -> idx 1
        assert_eq!(mapped[3], 0.9); // 60 ms -> idx 1
        assert_eq!(mapped[4], 0.2); // 80 ms -> idx 2
    }

    /// Runs `silero-vad-v6.2.onnx` on silence and synthetic audio when installed
    /// (or pointed to by `VAD_MODEL_PATH`).
    #[test]
    #[ignore]
    fn silero_vad_onnx_runs_and_returns_valid_probabilities() {
        let path = std::env::var_os("VAD_MODEL_PATH")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| crate::transcribe::models::Asset::Vad.path());
        let mut vad = SileroVad::load(&path).expect("load Silero VAD");
        let cancel = AtomicBool::new(false);

        let silence = vec![0.0_f32; SAMPLE_RATE as usize * 2];
        let probs = vad
            .probs_20ms(&silence, 100, &cancel)
            .expect("run on silence");
        assert_eq!(probs.len(), 100);
        assert!(
            probs
                .iter()
                .all(|&p| p.is_finite() && (0.0..=1.0).contains(&p))
        );
        assert!(
            probs.iter().copied().fold(0.0_f32, f32::max) < 0.2,
            "silence should have low speech prob"
        );

        let cancelled = AtomicBool::new(true);
        assert!(vad.probs_20ms(&silence, 100, &cancelled).is_err());
    }
}
