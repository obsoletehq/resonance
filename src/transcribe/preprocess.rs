//! Vocal-band envelope, dynamic valley chunking, track-relative RMS normalization, NFKD LCS
//! midpoint overlap merging, and line-initial onset snapping for 16 kHz mono audio.

use std::f64::consts::{PI, SQRT_2};

use unicode_normalization::UnicodeNormalization as _;

use crate::{
    models::{LyricLine, LyricWord},
    player::analysis::SAMPLE_RATE,
};

/// 20 ms analysis frame at 16 kHz (50 Hz).
const FRAME_MS: usize = 20;
const FRAME_SAMPLES: usize = (SAMPLE_RATE as usize * FRAME_MS) / 1000;
/// Fast first chunk (8-12 s) so live UI previews appear quickly.
const FIRST_MIN_CHUNK_FRAMES: usize = 8 * 1000 / FRAME_MS;
const FIRST_MAX_CHUNK_FRAMES: usize = 12 * 1000 / FRAME_MS;
/// Subsequent chunks (15-28 s, strictly < 29 s to avoid Whisper's 30 s boundary bug).
const MIN_CHUNK_FRAMES: usize = 15 * 1000 / FRAME_MS;
const MAX_CHUNK_FRAMES: usize = 28 * 1000 / FRAME_MS;
/// 400 ms moving window used to locate energy valleys for clean cuts.
const VALLEY_FRAMES: usize = 400 / FRAME_MS;
/// Overlap when cutting inside a confirmed low-energy valley (1.5 s).
const SILENCE_OVERLAP_FRAMES: usize = 1_500 / FRAME_MS;
/// Wider overlap when forced to cut mid-phrase without a clean valley (3.0 s).
const PHRASE_OVERLAP_FRAMES: usize = 3_000 / FRAME_MS;
const BRIDGE_GAP_FRAMES: usize = 1_500 / FRAME_MS;
const PAD_FRAMES: usize = 400 / FRAME_MS;
const MIN_ISLAND_FRAMES: usize = 500 / FRAME_MS;

/// Absolute floor (~-36 dBFS) a window's p95 RMS must exceed before updating `TrackRms`.
const VOCAL_REF_FLOOR: f32 = 0.015;
/// Chunks more than ~22 dB below track p95 RMS are skipped as instrumental bleed/reverb.
const BLEED_RATIO: f32 = 0.08;
/// Acoustic floor relative to track p95 RMS required to allow a Pass 2 temperature retry.
const RETRY_RATIO: f32 = 0.15;
const TARGET_RMS: f32 = 0.125;
/// Conservative +6 dB cap once warmed up; cold start caps at 1.0x (0 dB).
const MAX_GAIN: f32 = 2.0;
const SILENCE_RMS: f32 = 0.002;

/// Tighter onset snapping search window: [-120 ms, +60 ms], line-initial only after >= 300 ms gap.
const ONSET_BACK_FRAMES: usize = 120 / FRAME_MS;
const ONSET_FWD_FRAMES: usize = 60 / FRAME_MS;
const LINE_INITIAL_MIN_GAP_MS: u64 = 300;

/// Hybrid Silero VAD v6.2.0 hysteresis parameters (on 20 ms frame grid).
const VAD_POS_THOLD: f32 = 0.35;
const VAD_NEG_THOLD: f32 = 0.15;
const VAD_MIN_SILENCE_FRAMES: usize = 600 / FRAME_MS;
const VAD_SPEECH_PAD_FRAMES: usize = 240 / FRAME_MS;
const VAD_INSTRUMENTAL_MAX: f32 = 0.20;
/// Long non-speech runs (>= 3 s) on raw mixes are marked inactive so loud intros/bridges skip.
const VAD_RAW_NON_SPEECH_SKIP_FRAMES: usize = 3_000 / FRAME_MS;

/// LCS overlap matching parameters.
const OVERLAP_WINDOW_PAD_MS: u64 = 1_500;
const OVERLAP_MATCH_TOLERANCE_MS: u64 = 1_200;
const SINGLE_MATCH_TOLERANCE_MS: u64 = 500;
const SINGLE_MATCH_MIN_CHARS: usize = 3;
const MAX_LCS_WORDS: usize = 64;

/// 20 ms vocal-band (200 Hz to 7 kHz, capturing fricatives) RMS and positive onset envelope.
pub struct VocalEnvelope {
    rms: Vec<f32>,
    onset: Vec<f32>,
}

impl VocalEnvelope {
    pub fn compute(samples_16k: &[f32]) -> Self {
        let mut hpf = Biquad::high_pass(200.0, f64::from(SAMPLE_RATE));
        let mut lpf = Biquad::low_pass(7_000.0, f64::from(SAMPLE_RATE));
        let n_frames = samples_16k.len() / FRAME_SAMPLES;
        let mut rms = Vec::with_capacity(n_frames);
        let mut onset = Vec::with_capacity(n_frames);
        let mut prev = 0.0_f32;
        for frame in samples_16k.chunks_exact(FRAME_SAMPLES) {
            let mut sum_sq = 0.0_f32;
            for &sample in frame {
                let y = lpf.step(hpf.step(sample));
                sum_sq += y * y;
            }
            let r = (sum_sq / FRAME_SAMPLES as f32).sqrt();
            onset.push((r - prev).max(0.0));
            rms.push(r);
            prev = r;
        }
        Self { rms, onset }
    }

    pub fn len(&self) -> usize {
        self.rms.len()
    }

    pub fn p95_rms(&self) -> f32 {
        percentile(&self.rms, 0.95)
    }

    /// Fraction of frames above the hybrid vocal activity gate (`0.0..=1.0`).
    pub fn active_ratio(&self, isolated: bool, vad_20ms: Option<&[f32]>) -> f32 {
        if self.rms.is_empty() {
            return 0.0;
        }
        let threshold = activity_threshold(&self.rms, isolated);
        let active = match vad_20ms.filter(|v| v.len() == self.rms.len()) {
            Some(vad) => {
                let mask = silero_hysteresis_mask(vad);
                if isolated {
                    // OR gate on isolated vocals: preserves sustained vibrato notes.
                    self.rms
                        .iter()
                        .zip(&mask)
                        .filter(|&(&r, &s)| s || r > threshold)
                        .count()
                } else {
                    // On raw mixes, trust Silero speech mask so pure instrumentals stay low.
                    mask.iter().filter(|&&s| s).count()
                }
            }
            None => self.rms.iter().filter(|&&r| r > threshold).count(),
        };
        active as f32 / self.rms.len() as f32
    }
}

/// Running track-relative vocal RMS reference with cold-start protection.
///
/// Only windows with `p95 >= VOCAL_REF_FLOOR` update the reference so long quiet intros never
/// poison `p95` or get boosted.
#[derive(Clone, Copy, Debug, Default)]
pub struct TrackRms {
    p95: Option<f32>,
}

impl TrackRms {
    pub fn new() -> Self {
        Self { p95: None }
    }

    pub fn observe(&mut self, window_p95: f32) {
        if window_p95 >= VOCAL_REF_FLOOR {
            self.p95 = Some(self.p95.map_or(window_p95, |prev| prev.max(window_p95)));
        }
    }

    /// Minimum pre-normalization RMS required to allow a Pass 2 temperature retry.
    pub fn retry_floor(&self) -> f32 {
        self.p95
            .map_or(VOCAL_REF_FLOOR, |p| (p * RETRY_RATIO).max(SILENCE_RMS))
    }
}

pub fn chunk_rms(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    (samples.iter().map(|&s| s * s).sum::<f32>() / samples.len() as f32).sqrt()
}

/// Normalizes a chunk conservatively relative to `track_rms`.
///
/// Returns `None` when the chunk is silent or >22 dB below the track's vocal p95 (instrumental
/// bleed/reverb). During cold start (`track_rms.p95.is_none()`), gain is capped at `1.0x` (0 dB).
pub fn normalize_chunk_relative(samples: &[f32], track_rms: &TrackRms) -> Option<Vec<f32>> {
    if samples.is_empty() {
        return None;
    }
    let rms = chunk_rms(samples);
    if rms < SILENCE_RMS {
        return None;
    }
    if let Some(ref_p95) = track_rms.p95
        && rms < ref_p95 * BLEED_RATIO
    {
        return None;
    }
    let max_gain = if track_rms.p95.is_some() {
        MAX_GAIN
    } else {
        1.0
    };
    let peak = samples.iter().fold(0.0_f32, |acc, &s| acc.max(s.abs()));
    let mut gain = (TARGET_RMS / rms).min(max_gain);
    if peak * gain > 0.98 {
        gain = 0.98 / peak;
    }
    Some(samples.iter().map(|&s| s * gain).collect())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Chunk {
    pub start: usize,
    pub end: usize,
    /// Samples overlapping with the previous chunk (`0` when starting a new island).
    pub overlap_with_prev: usize,
}

fn activity_threshold(rms: &[f32], isolated: bool) -> f32 {
    if isolated {
        (percentile(rms, 0.20) * 2.5).max(0.008)
    } else {
        (percentile(rms, 0.50) * 0.15).max(0.005)
    }
}

/// Hysteresis speech mask on 20 ms Silero VAD probabilities:
/// turns ON at `>= 0.35`, stays ON until `< 0.15` for `>= 600 ms`, pads `±240 ms`.
pub fn silero_hysteresis_mask(vad_20ms: &[f32]) -> Vec<bool> {
    let n = vad_20ms.len();
    let mut active = vec![false; n];
    let mut triggered = false;
    let mut silent_run = 0usize;
    for (i, &p) in vad_20ms.iter().enumerate() {
        if !triggered {
            if p >= VAD_POS_THOLD {
                triggered = true;
                silent_run = 0;
                active[i] = true;
            }
        } else if p < VAD_NEG_THOLD {
            silent_run += 1;
            if silent_run >= VAD_MIN_SILENCE_FRAMES {
                // Retroactively clear the trailing silence frames that ended this speech run.
                let clear_from = (i + 1).saturating_sub(silent_run);
                active[clear_from..=i].fill(false);
                triggered = false;
                silent_run = 0;
            } else {
                active[i] = true;
            }
        } else {
            silent_run = 0;
            active[i] = true;
        }
    }
    if triggered && silent_run > 0 {
        let clear_from = n.saturating_sub(silent_run);
        active[clear_from..n].fill(false);
    }
    // Apply ±240 ms speech padding.
    let mut padded = active.clone();
    for (i, &on) in active.iter().enumerate() {
        if on {
            let lo = i.saturating_sub(VAD_SPEECH_PAD_FRAMES);
            let hi = (i + VAD_SPEECH_PAD_FRAMES + 1).min(n);
            padded[lo..hi].fill(true);
        }
    }
    padded
}

/// Finds the lowest 400 ms moving-average energy/VAD valley inside `[search_lo..search_hi]`.
/// Returns `(split_frame, valley_avg_rms, valley_avg_vad)`.
fn find_energy_valley(
    rms: &[f32],
    vad: Option<&[f32]>,
    search_lo: usize,
    search_hi: usize,
) -> (usize, f32, f32) {
    let win = VALLEY_FRAMES.min(search_hi.saturating_sub(search_lo)).max(1);
    let half = win / 2;
    let max_rms = rms[search_lo..search_hi]
        .iter()
        .copied()
        .fold(0.0_f32, f32::max)
        .max(1e-6);
    let mut best_frame = search_hi;
    let mut best_score = f32::INFINITY;
    let mut best_rms = f32::INFINITY;
    let mut best_vad = 1.0_f32;
    for start in search_lo..=search_hi.saturating_sub(win) {
        let avg_rms = rms[start..start + win].iter().sum::<f32>() / win as f32;
        let (score, avg_vad) = match vad {
            Some(v) => {
                let avg_v = v[start..start + win].iter().sum::<f32>() / win as f32;
                ((avg_rms / max_rms) * 0.5 + avg_v * 0.5, avg_v)
            }
            None => (avg_rms, 1.0),
        };
        if score < best_score {
            best_score = score;
            best_rms = avg_rms;
            best_vad = avg_vad;
            best_frame = (start + half).clamp(search_lo, search_hi);
        }
    }
    (best_frame, best_rms, best_vad)
}

/// Finds vocal-active regions and slices them at energy/VAD valleys:
/// - Fast first chunk: 8-12 s for quick live previews.
/// - Subsequent chunks: 15-28 s (strictly < 29 s).
/// - Adaptive overlap: 1.5 s on confirmed silence valleys, 3.0 s on mid-phrase cuts.
pub fn chunk_active(
    total_samples: usize,
    env: &VocalEnvelope,
    isolated: bool,
    vad_20ms: Option<&[f32]>,
) -> Vec<Chunk> {
    if total_samples == 0 {
        return Vec::new();
    }
    let n = env.rms.len();
    if n <= FIRST_MAX_CHUNK_FRAMES {
        return vec![Chunk {
            start: 0,
            end: total_samples,
            overlap_with_prev: 0,
        }];
    }

    let threshold = activity_threshold(&env.rms, isolated);
    let vad = vad_20ms.filter(|v| v.len() == n);
    let silero_mask = vad.map(silero_hysteresis_mask);

    let mut active: Vec<bool> = match &silero_mask {
        Some(mask) if isolated => env
            .rms
            .iter()
            .zip(mask)
            .map(|(&r, &s)| s || r > threshold)
            .collect(),
        Some(mask) => {
            let mut flags: Vec<bool> = env.rms.iter().map(|&r| r > threshold).collect();
            // On compressed raw mixes, loud instrumental intros/bridges stay above RMS threshold;
            // clear long non-speech runs (>= 3 s where Silero is off) so they are skipped.
            let mut idx = 0;
            while idx < n {
                if mask[idx] {
                    idx += 1;
                    continue;
                }
                let run_start = idx;
                while idx < n && !mask[idx] {
                    idx += 1;
                }
                if idx - run_start >= VAD_RAW_NON_SPEECH_SKIP_FRAMES {
                    flags[run_start..idx].fill(false);
                }
            }
            flags
        }
        None => env.rms.iter().map(|&r| r > threshold).collect(),
    };
    // Bridge short pauses inside a phrase so a breath doesn't split an island.
    let mut last_on: Option<usize> = None;
    for i in 0..n {
        if active[i] {
            if let Some(prev) = last_on
                && i - prev <= BRIDGE_GAP_FRAMES
            {
                for flag in &mut active[prev + 1..i] {
                    *flag = true;
                }
            }
            last_on = Some(i);
        }
    }

    let mut islands: Vec<(usize, usize)> = Vec::new();
    let mut i = 0;
    while i < n {
        if !active[i] {
            i += 1;
            continue;
        }
        let start = i;
        while i < n && active[i] {
            i += 1;
        }
        if i - start >= MIN_ISLAND_FRAMES {
            // On raw mixes with Silero VAD, skip islands that are purely instrumental beds.
            if !isolated
                && let Some(v) = vad
                && v[start..i].iter().copied().fold(0.0_f32, f32::max) < VAD_INSTRUMENTAL_MAX
            {
                continue;
            }
            let padded_start = start.saturating_sub(PAD_FRAMES);
            let padded_end = (i + PAD_FRAMES).min(n);
            if let Some((_, prev_end)) = islands.last_mut()
                && padded_start <= *prev_end
            {
                *prev_end = (*prev_end).max(padded_end);
            } else {
                islands.push((padded_start, padded_end));
            }
        }
    }

    if islands.is_empty() {
        islands.push((0, n));
    }

    let mut chunks = Vec::new();
    for (island_start, island_end) in islands {
        let mut cursor = island_start;
        let mut first_in_island = true;
        while cursor < island_end {
            let is_first_overall = chunks.is_empty();
            let (min_frames, max_frames) = if is_first_overall {
                (FIRST_MIN_CHUNK_FRAMES, FIRST_MAX_CHUNK_FRAMES)
            } else {
                (MIN_CHUNK_FRAMES, MAX_CHUNK_FRAMES)
            };
            let remaining = island_end - cursor;
            let (end_frame, next_cursor) = if remaining <= max_frames {
                (island_end, island_end)
            } else {
                let search_lo = cursor + min_frames;
                let search_hi = (cursor + max_frames).min(island_end);
                let (split, valley_rms, valley_vad) =
                    find_energy_valley(&env.rms, vad, search_lo, search_hi);
                let overlap = if valley_rms <= threshold || valley_vad < VAD_NEG_THOLD {
                    SILENCE_OVERLAP_FRAMES
                } else {
                    PHRASE_OVERLAP_FRAMES
                };
                let next = split.saturating_sub(overlap).max(cursor + 1);
                (split, next)
            };
            let start = cursor * FRAME_SAMPLES;
            let end = if end_frame == n {
                total_samples
            } else {
                (end_frame * FRAME_SAMPLES).min(total_samples)
            };
            let overlap_with_prev = if first_in_island {
                0
            } else {
                chunks
                    .last()
                    .map_or(0, |prev: &Chunk| prev.end.saturating_sub(start))
            };
            chunks.push(Chunk {
                start,
                end,
                overlap_with_prev,
            });
            first_in_island = false;
            cursor = next_cursor;
        }
    }
    chunks
}

/// Trims leading and trailing silence inside a single streaming window, returning `None` when the
/// entire window is below the vocal threshold (pure instrumental intro/break/outro).
pub fn trim_window(
    total_samples: usize,
    env: &VocalEnvelope,
    isolated: bool,
    vad_20ms: Option<&[f32]>,
) -> Option<(usize, usize)> {
    let n = env.rms.len();
    if total_samples == 0 || n == 0 {
        return None;
    }
    let threshold = if isolated {
        (percentile(&env.rms, 0.15) * 2.5).max(0.008)
    } else {
        0.006
    };
    let mask = vad_20ms
        .filter(|v| v.len() == n)
        .map(silero_hysteresis_mask);
    let is_active = |idx: usize| -> bool {
        env.rms[idx] > threshold
            || (isolated && mask.as_ref().is_some_and(|m| m[idx]))
    };
    let first = (0..n).position(is_active)?;
    let last = (0..n).rposition(is_active)?;
    if last + 1 - first < MIN_ISLAND_FRAMES {
        return None;
    }
    let start = first.saturating_sub(PAD_FRAMES) * FRAME_SAMPLES;
    let end_frame = (last + 1 + PAD_FRAMES).min(n);
    let end = if end_frame == n {
        total_samples
    } else {
        (end_frame * FRAME_SAMPLES).min(total_samples)
    };
    Some((start, end))
}

/// Shifts all line and word timestamps forward by `offset_ms`.
pub fn shift_lines(lines: &mut [LyricLine], offset_ms: u64) {
    if offset_ms == 0 {
        return;
    }
    for line in lines {
        line.start_ms = line.start_ms.saturating_add(offset_ms);
        line.end_ms = line.end_ms.saturating_add(offset_ms);
        for word in &mut line.words {
            word.start_ms = word.start_ms.saturating_add(offset_ms);
            word.end_ms = word.end_ms.saturating_add(offset_ms);
        }
    }
}

/// Merges `next` chunk lines into `prev`, deduplicating across `[overlap_start_ms,
/// overlap_end_ms]` using bounded NFKD-normalized LCS with midpoint splicing (and length-1
/// false-match protection), falling back to the largest word gap inside the overlap.
pub fn merge_chunk_lines(
    prev: &mut Vec<LyricLine>,
    mut next: Vec<LyricLine>,
    overlap_start_ms: u64,
    overlap_end_ms: u64,
) {
    if next.is_empty() {
        return;
    }
    if prev.is_empty() || overlap_end_ms <= overlap_start_ms {
        prev.extend(next);
        return;
    }

    let window_lo = overlap_start_ms.saturating_sub(OVERLAP_WINDOW_PAD_MS);
    let window_hi = overlap_end_ms.saturating_add(OVERLAP_WINDOW_PAD_MS);

    let mut prev_words: Vec<(usize, usize, String, u64)> = prev
        .iter()
        .enumerate()
        .flat_map(|(li, line)| {
            line.words
                .iter()
                .enumerate()
                .filter(move |(_, w)| w.start_ms >= window_lo && w.start_ms <= window_hi)
                .map(move |(wi, w)| (li, wi, normalize_word(&w.text), w.start_ms))
        })
        .filter(|(_, _, norm, _)| !norm.is_empty())
        .collect();
    if prev_words.len() > MAX_LCS_WORDS {
        prev_words.drain(..prev_words.len() - MAX_LCS_WORDS);
    }

    let mut next_words: Vec<(usize, usize, String, u64)> = next
        .iter()
        .enumerate()
        .flat_map(|(li, line)| {
            line.words
                .iter()
                .enumerate()
                .filter(move |(_, w)| w.start_ms >= window_lo && w.start_ms <= window_hi)
                .map(move |(wi, w)| (li, wi, normalize_word(&w.text), w.start_ms))
        })
        .filter(|(_, _, norm, _)| !norm.is_empty())
        .collect();
    next_words.truncate(MAX_LCS_WORDS);

    // Bounded LCS DP over NFKD-normalized words within ±1.2 s tolerance.
    let m = prev_words.len();
    let n = next_words.len();
    if m > 0 && n > 0 {
        let mut dp = vec![vec![0_u16; n + 1]; m + 1];
        for i in (0..m).rev() {
            for j in (0..n).rev() {
                let matched = prev_words[i].2 == next_words[j].2
                    && prev_words[i].3.abs_diff(next_words[j].3) <= OVERLAP_MATCH_TOLERANCE_MS;
                dp[i][j] = if matched {
                    dp[i + 1][j + 1] + 1
                } else {
                    dp[i + 1][j].max(dp[i][j + 1])
                };
            }
        }
        let mut lcs: Vec<(usize, usize)> = Vec::new();
        let (mut i, mut j) = (0, 0);
        while i < m && j < n {
            let matched = prev_words[i].2 == next_words[j].2
                && prev_words[i].3.abs_diff(next_words[j].3) <= OVERLAP_MATCH_TOLERANCE_MS;
            if matched && dp[i][j] == dp[i + 1][j + 1] + 1 {
                lcs.push((i, j));
                i += 1;
                j += 1;
            } else if dp[i + 1][j] >= dp[i][j + 1] {
                i += 1;
            } else {
                j += 1;
            }
        }

        // Guard against length-1 false matches on short common words ("the", "I", "і", "не").
        let accept = match lcs.as_slice() {
            [] => false,
            [(pi, ni)] => {
                prev_words[*pi].2.chars().count() >= SINGLE_MATCH_MIN_CHARS
                    && prev_words[*pi].3.abs_diff(next_words[*ni].3) <= SINGLE_MATCH_TOLERANCE_MS
            }
            _ => true,
        };

        if accept {
            // Splice at the midpoint of the matched LCS so both chunks contribute words with full
            // acoustic context.
            let (pi, ni) = lcs[lcs.len() / 2];
            let (p_li, p_wi, _, _) = prev_words[pi];
            let (n_li, n_wi, _, _) = next_words[ni];
            truncate_lines_after(prev, p_li, p_wi);
            drop_lines_through(&mut next, n_li, n_wi);
            prev.extend(next);
            return;
        }
    }

    // No reliable LCS match: split at the largest word gap inside the overlap, or midpoint.
    let mut in_overlap: Vec<u64> = prev
        .iter()
        .chain(next.iter())
        .flat_map(|line| line.words.iter())
        .filter(|w| w.start_ms >= overlap_start_ms && w.start_ms <= overlap_end_ms)
        .map(|w| w.start_ms)
        .collect();
    in_overlap.sort_unstable();
    let cut_ms = in_overlap
        .windows(2)
        .max_by_key(|pair| pair[1].saturating_sub(pair[0]))
        .map(|pair| (pair[0] + pair[1]) / 2)
        .unwrap_or((overlap_start_ms + overlap_end_ms) / 2);

    trim_lines_from_ms(prev, cut_ms);
    trim_lines_before_ms(&mut next, cut_ms);
    prev.extend(next);
}

/// Snaps line-initial Whisper word starts (preceded by >= 300 ms silence) to nearby sustained
/// vocal-band (200 Hz - 7 kHz) energy onsets inside `[-120 ms, +60 ms]`.
///
/// Mid-line words are left untouched to avoid clipping plosives or jittering legato singing.
pub fn snap_words(lines: &mut [LyricLine], env: &VocalEnvelope, isolated: bool) {
    let n = env.onset.len();
    if n < 4 {
        return;
    }
    let global_rms_floor = (percentile(&env.rms, 0.25) * 1.5).max(0.005);
    let global_onset_floor = (percentile(&env.onset, 0.50) * 2.0).max(0.004);
    let sustain_frames: usize = if isolated { 2 } else { 3 };
    let ratio: f32 = if isolated { 2.0 } else { 2.5 };

    // Collect flat starts + ends so monotonicity and pre-word silence gaps are checked across lines.
    let mut flat: Vec<(usize, usize, u64, u64)> = Vec::new();
    for (li, line) in lines.iter().enumerate() {
        for (wi, word) in line.words.iter().enumerate() {
            flat.push((li, wi, word.start_ms, word.end_ms));
        }
    }
    let count = flat.len();
    for idx in 0..count {
        let (_, wi, orig_ms, _) = flat[idx];
        // Only snap line-initial words preceded by >= 300 ms of silence/gap.
        if wi != 0 {
            continue;
        }
        let prev_end_ms = if idx > 0 { flat[idx - 1].3 } else { 0 };
        if orig_ms.saturating_sub(prev_end_ms) < LINE_INITIAL_MIN_GAP_MS {
            continue;
        }

        let center = (orig_ms as usize) / FRAME_MS;
        if center >= n {
            continue;
        }
        let lo = center.saturating_sub(ONSET_BACK_FRAMES);
        let hi = (center + ONSET_FWD_FRAMES + 1).min(n);
        if hi <= lo {
            continue;
        }
        let local_mean = env.onset[lo..hi].iter().sum::<f32>() / (hi - lo) as f32;
        let min_onset = (local_mean * ratio).max(global_onset_floor);

        let mut best: Option<(usize, f32)> = None;
        for f in lo..hi {
            let val = env.onset[f];
            if val <= min_onset || env.rms[f] <= global_rms_floor {
                continue;
            }
            // Reject single-frame percussive spikes (snares/claps): energy must stay elevated.
            let sustained = f + sustain_frames < n
                && (1..=sustain_frames).all(|k| {
                    env.rms[f + k] >= env.rms[f] * 0.55 && env.rms[f + k] > global_rms_floor
                });
            if !sustained {
                continue;
            }
            if best.is_none_or(|(_, best_val)| val > best_val) {
                best = Some((f, val));
            }
        }

        if let Some((frame, _)) = best {
            let mut snapped = (frame * FRAME_MS) as u64;
            if idx > 0 {
                let prev_start = flat[idx - 1].2;
                snapped = snapped.max(prev_start.saturating_add(20));
            }
            if idx + 1 < count {
                let next_start = flat[idx + 1].2;
                if next_start > 20 {
                    snapped = snapped.min(next_start - 20);
                }
            }
            flat[idx].2 = snapped;
        }
    }

    for (li, wi, start_ms, _) in flat {
        let word = &mut lines[li].words[wi];
        word.start_ms = start_ms;
        if word.end_ms <= start_ms {
            word.end_ms = start_ms + 20;
        }
    }
    for line in lines.iter_mut() {
        for pair in 0..line.words.len().saturating_sub(1) {
            let next_start = line.words[pair + 1].start_ms;
            if line.words[pair].end_ms > next_start {
                line.words[pair].end_ms = next_start.max(line.words[pair].start_ms + 1);
            }
        }
        if let (Some(first), Some(last)) = (line.words.first(), line.words.last()) {
            line.start_ms = first.start_ms;
            line.end_ms = last.end_ms;
        }
    }
}

fn normalize_word(text: &str) -> String {
    text.nfkd()
        .filter(|c| !matches!(*c, '\u{0300}'..='\u{036F}') && c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

fn rebuild_line(words: Vec<LyricWord>) -> Option<LyricLine> {
    let first = words.first()?;
    let last = words.last()?;
    let text: String = words.iter().map(|w| w.text.as_str()).collect();
    Some(LyricLine {
        start_ms: first.start_ms,
        end_ms: last.end_ms,
        text: text.trim().to_owned(),
        words,
    })
}

fn truncate_lines_after(lines: &mut Vec<LyricLine>, line_idx: usize, word_idx: usize) {
    lines.truncate(line_idx + 1);
    if let Some(line) = lines.last_mut() {
        line.words.truncate(word_idx + 1);
        if let Some(rebuilt) = rebuild_line(std::mem::take(&mut line.words)) {
            *line = rebuilt;
        } else {
            lines.pop();
        }
    }
}

fn drop_lines_through(lines: &mut Vec<LyricLine>, line_idx: usize, word_idx: usize) {
    let mut kept = Vec::with_capacity(lines.len().saturating_sub(line_idx));
    for (idx, mut line) in lines.drain(..).enumerate() {
        if idx < line_idx {
            continue;
        }
        if idx == line_idx {
            if word_idx + 1 < line.words.len() {
                line.words.drain(..=word_idx);
                if let Some(rebuilt) = rebuild_line(line.words) {
                    kept.push(rebuilt);
                }
            }
        } else {
            kept.push(line);
        }
    }
    *lines = kept;
}

fn trim_lines_from_ms(lines: &mut Vec<LyricLine>, cut_ms: u64) {
    let mut kept = Vec::with_capacity(lines.len());
    for mut line in lines.drain(..) {
        line.words.retain(|w| w.start_ms < cut_ms);
        if let Some(rebuilt) = rebuild_line(line.words) {
            kept.push(rebuilt);
        }
    }
    *lines = kept;
}

fn trim_lines_before_ms(lines: &mut Vec<LyricLine>, cut_ms: u64) {
    let mut kept = Vec::with_capacity(lines.len());
    for mut line in lines.drain(..) {
        line.words.retain(|w| w.start_ms >= cut_ms);
        if let Some(rebuilt) = rebuild_line(line.words) {
            kept.push(rebuilt);
        }
    }
    *lines = kept;
}

fn percentile(values: &[f32], q: f32) -> f32 {
    if values.is_empty() {
        return 0.0;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(f32::total_cmp);
    let idx = ((sorted.len() - 1) as f32 * q.clamp(0.0, 1.0)).round() as usize;
    sorted[idx]
}

struct Biquad {
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
    x1: f32,
    x2: f32,
    y1: f32,
    y2: f32,
}

impl Biquad {
    fn high_pass(freq: f64, rate: f64) -> Self {
        let w0 = 2.0 * PI * freq / rate;
        let cos = w0.cos();
        let alpha = w0.sin() / SQRT_2;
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
        }
    }

    fn low_pass(freq: f64, rate: f64) -> Self {
        let w0 = 2.0 * PI * freq / rate;
        let cos = w0.cos();
        let alpha = w0.sin() / SQRT_2;
        let a0 = 1.0 + alpha;
        Self {
            b0: ((1.0 - cos) * 0.5 / a0) as f32,
            b1: ((1.0 - cos) / a0) as f32,
            b2: ((1.0 - cos) * 0.5 / a0) as f32,
            a1: (-2.0 * cos / a0) as f32,
            a2: ((1.0 - alpha) / a0) as f32,
            x1: 0.0,
            x2: 0.0,
            y1: 0.0,
            y2: 0.0,
        }
    }

    fn step(&mut self, x: f32) -> f32 {
        let y = self.b0 * x + self.b1 * self.x1 + self.b2 * self.x2
            - self.a1 * self.y1
            - self.a2 * self.y2;
        self.x2 = self.x1;
        self.x1 = x;
        self.y2 = self.y1;
        self.y1 = y;
        y
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine_wave(seconds: usize, amp: f32, freq: f64) -> Vec<f32> {
        let n = seconds * SAMPLE_RATE as usize;
        (0..n)
            .map(|i| (2.0 * PI * freq * i as f64 / f64::from(SAMPLE_RATE)).sin() as f32 * amp)
            .collect()
    }

    fn make_line(words: &[(&str, u64, u64)]) -> LyricLine {
        let words: Vec<LyricWord> = words
            .iter()
            .map(|&(text, start_ms, end_ms)| LyricWord {
                text: text.into(),
                start_ms,
                end_ms,
            })
            .collect();
        rebuild_line(words).unwrap()
    }

    #[test]
    fn dynamic_valley_chunking_emits_fast_first_chunk_and_caps_under_29s() {
        // 10s silent intro + 45s singing + 10s silent outro
        let mut audio = vec![0.0_f32; 10 * SAMPLE_RATE as usize];
        audio.extend(sine_wave(45, 0.3, 600.0));
        audio.extend(vec![0.0_f32; 10 * SAMPLE_RATE as usize]);

        let env = VocalEnvelope::compute(&audio);
        let chunks = chunk_active(audio.len(), &env, true, None);

        assert!(chunks.len() >= 3);
        let first_secs = (chunks[0].end - chunks[0].start) as f32 / SAMPLE_RATE as f32;
        assert!(
            (8.0..=12.5).contains(&first_secs),
            "expected fast 8-12s first chunk, got {first_secs}s"
        );
        for chunk in &chunks {
            let secs = (chunk.end - chunk.start) as f32 / SAMPLE_RATE as f32;
            assert!(secs < 29.0, "chunk exceeded 29s cap: {secs}s");
        }
        // Mid-phrase cut (no silence valley) uses wider 3.0s overlap.
        let overlap_secs = chunks[1].overlap_with_prev as f32 / SAMPLE_RATE as f32;
        assert!(
            overlap_secs >= 2.5,
            "expected >= 2.5s mid-phrase overlap, got {overlap_secs}s"
        );
    }

    #[test]
    fn trim_window_skips_silent_window_and_trims_active() {
        let silent = vec![0.001_f32; 20 * SAMPLE_RATE as usize];
        let env = VocalEnvelope::compute(&silent);
        assert_eq!(trim_window(silent.len(), &env, true, None), None);

        let mut active = vec![0.0_f32; 6 * SAMPLE_RATE as usize];
        active.extend(sine_wave(6, 0.3, 600.0));
        active.extend(vec![0.0_f32; 8 * SAMPLE_RATE as usize]);
        let env = VocalEnvelope::compute(&active);
        let (start, end) = trim_window(active.len(), &env, true, None).unwrap();
        assert!(start >= 5 * SAMPLE_RATE as usize);
        assert!(end <= 13 * SAMPLE_RATE as usize);
    }

    #[test]
    fn loose_vad_preserves_dense_mix_verses() {
        let mut audio = sine_wave(10, 0.4, 500.0);
        audio.extend(sine_wave(10, 0.12, 500.0));
        audio.extend(sine_wave(10, 0.4, 500.0));

        let env = VocalEnvelope::compute(&audio);
        let chunks = chunk_active(audio.len(), &env, false, None);

        assert_eq!(chunks[0].start, 0);
        assert_eq!(chunks.last().unwrap().end, audio.len());
    }

    #[test]
    fn silero_hysteresis_bridges_short_dips_and_skips_instrumental_beds() {
        // 10 frames speech (0.6), 10 frames brief dip (0.05 < 600ms min silence), 10 frames speech,
        // then 50 frames silence (1000ms >= 600ms).
        let mut vad = vec![0.6_f32; 10];
        vad.extend(vec![0.05; 10]);
        vad.extend(vec![0.6; 10]);
        vad.extend(vec![0.05; 50]);
        let mask = silero_hysteresis_mask(&vad);
        // Brief dip inside speech stays ON.
        assert!(mask[15]);
        // Long silence after speech + pad turns OFF.
        assert!(!mask[75]);
    }

    #[test]
    fn raw_mix_silero_skips_loud_instrumental_intro() {
        // 25s loud synth/drum intro + 15s singing (constant loud RMS throughout).
        let audio = sine_wave(40, 0.35, 500.0);
        let env = VocalEnvelope::compute(&audio);
        let mut vad = vec![0.02_f32; 25 * 50];
        vad.extend(vec![0.85_f32; 15 * 50]);
        let chunks = chunk_active(audio.len(), &env, false, Some(&vad));
        assert!(!chunks.is_empty());
        assert!(
            chunks[0].start >= 23 * SAMPLE_RATE as usize,
            "expected loud 25s instrumental intro to be skipped, got start={}s",
            chunks[0].start as f32 / SAMPLE_RATE as f32
        );
    }

    #[test]
    fn track_rms_cold_start_caps_gain_and_skips_bleed_after_warmup() {
        let mut track = TrackRms::new();
        // Quiet intro bleed (~0.007 RMS) must NOT poison track_p95 and must NOT be boosted > 1.0x.
        let bleed = sine_wave(2, 0.01, 440.0);
        track.observe(0.01);
        assert!(track.p95.is_none());
        let cold = normalize_chunk_relative(&bleed, &track).unwrap();
        assert!(chunk_rms(&cold) <= chunk_rms(&bleed) + 1e-5);

        // Loud voiced window warms up track_p95 (~0.25).
        track.observe(0.25);
        assert!(track.p95.is_some());
        // Same bleed chunk is now >22 dB below track_p95 -> skipped as None!
        assert!(normalize_chunk_relative(&bleed, &track).is_none());

        // Moderate quiet verse (~0.04 RMS) is kept and capped at +6 dB (2.0x).
        let verse = sine_wave(2, 0.06, 440.0);
        let boosted = normalize_chunk_relative(&verse, &track).unwrap();
        let ratio = chunk_rms(&boosted) / chunk_rms(&verse);
        assert!(ratio > 1.5 && ratio <= 2.01, "unexpected gain ratio: {ratio}");
    }

    #[test]
    fn merge_chunk_lines_lcs_splices_at_midpoint_and_rejects_short_single_word_false_match() {
        // Multi-word LCS with wide timestamp jitter (±900ms) and NFKD accent normalization.
        let mut prev = vec![make_line(&[
            ("Café ", 13_000, 13_400),
            ("nights ", 13_500, 14_000),
            ("hold ", 14_100, 14_500),
            ("me ", 14_600, 15_000),
            ("closer", 15_100, 15_600),
        ])];
        let next = vec![make_line(&[
            ("Cafe ", 13_800, 14_200),
            ("nights ", 14_300, 14_700),
            ("hold ", 14_800, 15_200),
            ("me ", 15_300, 15_700),
            ("closer ", 15_800, 16_200),
            ("now", 16_300, 16_800),
        ])];
        merge_chunk_lines(&mut prev, next, 13_000, 16_000);
        let words: Vec<String> = prev
            .iter()
            .flat_map(|l| l.words.iter().map(|w| normalize_word(&w.text)))
            .collect();
        assert_eq!(words, ["cafe", "nights", "hold", "me", "closer", "now"]);

        // Length-1 false match on short common word ("і") at 900ms delta must be rejected,
        // falling back to midpoint/gap cut instead of dropping words.
        let mut prev2 = vec![make_line(&[
            ("тихо ", 13_100, 13_400),
            ("і ", 13_500, 13_700),
            ("темно", 13_800, 14_200),
        ])];
        let next2 = vec![make_line(&[
            ("світає ", 14_600, 15_000),
            ("і ", 15_100, 15_300),
            ("день", 15_400, 15_800),
        ])];
        merge_chunk_lines(&mut prev2, next2, 13_000, 16_000);
        let words2: Vec<String> = prev2
            .iter()
            .flat_map(|l| l.words.iter().map(|w| normalize_word(&w.text)))
            .collect();
        assert_eq!(words2, ["тихо", "і", "темно", "світає", "і", "день"]);
    }

    #[test]
    fn snap_words_only_snaps_line_initial_after_300ms_silence() {
        // 3s audio: sustained vocal at 1000ms and another burst at 2000ms.
        let mut audio = vec![0.0_f32; 3 * SAMPLE_RATE as usize];
        for &at_ms in &[1000_usize, 2000_usize] {
            let start = (at_ms * SAMPLE_RATE as usize) / 1000;
            for i in 0..(400 * SAMPLE_RATE as usize) / 1000 {
                let t = i as f64 / f64::from(SAMPLE_RATE);
                audio[start + i] = (2.0 * PI * 500.0 * t).sin() as f32 * 0.4;
            }
        }
        let env = VocalEnvelope::compute(&audio);
        let mut lines = vec![
            make_line(&[
                // Line-initial after 1000ms silence -> SHOULD snap from 1080ms to ~1000ms.
                ("hello ", 1080, 1300),
                // Mid-line word -> MUST NOT snap even if near an onset.
                ("world", 2060, 2300),
            ]),
            make_line(&[
                // Line-initial but only 100ms after previous word end (2300 -> 2400) -> MUST NOT snap.
                ("again", 2400, 2600),
            ]),
        ];
        snap_words(&mut lines, &env, true);

        assert!(
            lines[0].words[0].start_ms.abs_diff(1000) <= 40,
            "expected line-initial snap near 1000ms, got {}",
            lines[0].words[0].start_ms
        );
        assert_eq!(lines[0].words[1].start_ms, 2060);
        assert_eq!(lines[1].words[0].start_ms, 2400);
    }
}
