use std::{
    ffi::c_void,
    sync::{
        Arc, LazyLock,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, Sender},
    },
    time::{Duration, Instant},
};

use parking_lot::Mutex;
use tokio::sync::oneshot;
use whisper_rs::{
    DtwMode, DtwModelPreset, DtwParameters, FullParams, SamplingStrategy, WhisperContext,
    WhisperContextParameters, WhisperState,
};

use super::{
    lines::{self, Segment, Token},
    models::{Asset, Model},
    preprocess::{self, TrackRms, VocalEnvelope},
    vad::SileroVad,
    vocals::{MdxConfig, Separator},
};
use crate::{
    models::LyricLine,
    player::analysis::{SAMPLE_RATE, VOCAL_SAMPLE_RATE},
};

const KEEP_MODEL: Duration = Duration::from_secs(30);
const FIRST_VOCAL_WINDOW_44K: usize = 2 * MdxConfig::DEFAULT.step();
/// Subsequent streaming windows (4 MDX chunks, ~23.2 s).
const VOCAL_WINDOW_44K: usize = 4 * MdxConfig::DEFAULT.step();
/// 3.0 s overlap between adjacent streaming windows for wide LCS midpoint splicing.
const VOCAL_OVERLAP_44K: usize = 3 * VOCAL_SAMPLE_RATE as usize;

const UK_RU_TIE_MARGIN: f32 = 0.15;
const LANG_LOCK_CONFIDENCE: f32 = 0.70;
const BILINGUAL_SECOND_MIN: f32 = 0.20;

const RETRY_MIN_ACTIVE_RATIO: f32 = 0.25;
const RETRY_MAX_NO_SPEECH: f32 = 0.40;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SamplingMode {
    Greedy,
    GreedyBestOf2,
    Beam2,
}

impl SamplingMode {
    fn to_strategy(self) -> SamplingStrategy {
        match self {
            Self::Greedy => SamplingStrategy::Greedy { best_of: 1 },
            Self::GreedyBestOf2 => SamplingStrategy::Greedy { best_of: 2 },
            Self::Beam2 => SamplingStrategy::BeamSearch {
                beam_size: 2,
                patience: -1.0,
            },
        }
    }
}

pub enum AudioInput {
    /// 16 kHz mono, fed straight to Whisper.
    Mono16k(Vec<f32>),
    /// 44.1 kHz stereo, passed through the vocal separator before Whisper.
    Stereo44k(Vec<[f32; 2]>),
}

pub struct Job {
    pub model: Model,
    pub threads: usize,
    pub sampling: SamplingMode,
    pub language: &'static str,
    pub title_hint: Option<&'static str>,
    pub audio: AudioInput,
    pub on_whisper: Option<Box<dyn FnOnce() + Send>>,
    pub on_partial: Option<Box<dyn Fn(Vec<LyricLine>) + Send>>,
}

type Answer = Result<Vec<LyricLine>, String>;

enum Message {
    Run(Job, Arc<AtomicBool>, oneshot::Sender<Answer>),
    Unload(oneshot::Sender<()>),
}

static WORKER: LazyLock<Mutex<Sender<Message>>> = LazyLock::new(|| {
    let (sender, receiver) = mpsc::channel();
    let started = std::thread::Builder::new()
        .name("whisper".into())
        .spawn(move || work(&receiver));
    if let Err(error) = started {
        log::error!("the recognition thread did not start: {error}");
    }
    Mutex::new(sender)
});

struct CancelOnDrop(Arc<AtomicBool>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

pub async fn run(job: Job) -> Answer {
    let cancel = CancelOnDrop(Arc::default());
    let (reply, answer) = oneshot::channel();
    let stopped = |_| "the recognition thread stopped".to_owned();
    WORKER
        .lock()
        .send(Message::Run(job, cancel.0.clone(), reply))
        .map_err(|error| error.to_string())?;
    answer.await.map_err(stopped)?
}

/// Frees the file of the loaded model, which Windows would not delete otherwise.
pub async fn unload() {
    let (reply, done) = oneshot::channel();
    if WORKER.lock().send(Message::Unload(reply)).is_ok() {
        let _ = done.await;
    }
}

/// Playback and the window go first. Only this thread is lowered on Windows, because the sound
/// comes from the same process; on Linux its helpers inherit it.
fn lower_priority() {
    #[cfg(windows)]
    {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetCurrentThread() -> isize;
            fn SetThreadPriority(thread: isize, priority: i32) -> i32;
        }
        const BELOW_NORMAL: i32 = -1;
        // SAFETY: the pseudo handle of the calling thread is always valid.
        unsafe { SetThreadPriority(GetCurrentThread(), BELOW_NORMAL) };
    }
    #[cfg(target_os = "linux")]
    {
        unsafe extern "C" {
            fn setpriority(which: i32, who: u32, priority: i32) -> i32;
        }
        // SAFETY: plain numbers; 0 and 0 name the calling thread.
        unsafe { setpriority(0, 0, 10) };
    }
}

unsafe extern "C" fn should_stop(cancel: *mut c_void) -> bool {
    // SAFETY: `recognize` passes a flag that outlives the call to `full`.
    unsafe { &*cancel.cast::<AtomicBool>() }.load(Ordering::Relaxed)
}

fn work(messages: &Receiver<Message>) {
    // whisper.cpp writes a lot to the console otherwise
    whisper_rs::install_logging_hooks();
    lower_priority();
    let mut loaded: Option<(Model, WhisperContext)> = None;
    let mut separator: Option<(usize, Separator)> = None;
    let mut vad: Option<SileroVad> = None;
    let mut loaded_at: Option<Instant> = None;
    loop {
        let message = if loaded.is_some() || separator.is_some() || vad.is_some() {
            // the hold is absolute: frequent jobs cannot keep the model alive forever
            let wait = loaded_at.map_or(KEEP_MODEL, |at| KEEP_MODEL.saturating_sub(at.elapsed()));
            messages.recv_timeout(wait)
        } else {
            messages.recv().map_err(Into::into)
        };
        match message {
            Ok(Message::Run(mut job, cancel, reply)) => {
                let recognized = if !cancel.load(Ordering::Relaxed) {
                    Some(recognize(
                        &mut job,
                        &cancel,
                        &mut loaded,
                        &mut separator,
                        &mut vad,
                        &mut loaded_at,
                    ))
                } else {
                    None
                };
                if let Some(answer) = recognized {
                    if loaded.is_some() || separator.is_some() || vad.is_some() {
                        loaded_at = Some(Instant::now());
                    }
                    let _ = reply.send(answer);
                }
            }
            Ok(Message::Unload(done)) => {
                loaded = None;
                separator = None;
                vad = None;
                loaded_at = None;
                let _ = done.send(());
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                loaded = None;
                separator = None;
                vad = None;
                loaded_at = None;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
        }
    }
}

fn load(model: Model) -> Result<WhisperContext, String> {
    let mut parameters = WhisperContextParameters::default();
    // DTW alignment breaks/crashes if flash attention is enabled.
    parameters.flash_attn(false);
    parameters.dtw_parameters(DtwParameters {
        mode: DtwMode::ModelPreset {
            model_preset: match model {
                Model::Base => DtwModelPreset::Base,
                Model::Small => DtwModelPreset::Small,
                Model::Medium => DtwModelPreset::Medium,
                Model::Turbo => DtwModelPreset::LargeV3Turbo,
            },
        },
        ..Default::default()
    });
    WhisperContext::new_with_params(model.path(), parameters).map_err(|error| error.to_string())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LanguageChoice {
    Locked(&'static str),
    Bilingual(&'static str, &'static str),
}

fn pick_language(
    top: &[(&'static str, f32)],
    p_uk: f32,
    p_ru: f32,
    title_hint: Option<&'static str>,
) -> LanguageChoice {
    let Some(&(mut first, mut first_prob)) = top.first() else {
        return LanguageChoice::Locked("auto");
    };

    if matches!(first, "uk" | "ru")
        && let Some(hint @ ("uk" | "ru")) = title_hint
        && (p_uk - p_ru).abs() < UK_RU_TIE_MARGIN
    {
        first = hint;
        first_prob = p_uk + p_ru;
    }

    let second = top.iter().copied().find(|&(code, _)| code != first);
    if let Some((sec_lang, sec_prob)) = second {
        let is_en_slavic = (first == "en" && matches!(sec_lang, "uk" | "ru"))
            || (matches!(first, "uk" | "ru") && sec_lang == "en");
        if is_en_slavic && sec_prob >= BILINGUAL_SECOND_MIN {
            return LanguageChoice::Bilingual(first, sec_lang);
        }
        if first_prob < LANG_LOCK_CONFIDENCE {
            return LanguageChoice::Bilingual(first, sec_lang);
        }
    }
    LanguageChoice::Locked(first)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LanguageResolver {
    Locked(&'static str),
    Detect { title_hint: Option<&'static str> },
    Bilingual(&'static str, &'static str),
}

impl LanguageResolver {
    fn new(language: &'static str, title_hint: Option<&'static str>) -> Self {
        if language == "auto" {
            Self::Detect { title_hint }
        } else {
            Self::Locked(language)
        }
    }

    fn apply_choice(&mut self, choice: LanguageChoice) -> &'static str {
        match choice {
            LanguageChoice::Locked(code) => {
                *self = Self::Locked(code);
                code
            }
            LanguageChoice::Bilingual(a, b) => {
                *self = Self::Bilingual(a, b);
                a
            }
        }
    }

    fn resolve(
        &mut self,
        state: &mut WhisperState,
        samples_16k: &[f32],
        threads: usize,
    ) -> &'static str {
        match *self {
            Self::Locked(code) => code,
            Self::Detect { title_hint } => {
                let Ok(()) = state.pcm_to_mel(samples_16k, threads) else {
                    return "auto";
                };
                let Ok((_, probs)) = state.lang_detect(0, threads) else {
                    return "auto";
                };
                let mut ranked: Vec<(&'static str, f32)> = probs
                    .iter()
                    .enumerate()
                    .filter_map(|(id, &p)| {
                        whisper_rs::get_lang_str(id as i32).map(|code| (code, p))
                    })
                    .collect();
                ranked.sort_by(|a, b| b.1.total_cmp(&a.1));
                let p_uk = whisper_rs::get_lang_id("uk")
                    .and_then(|id| probs.get(id as usize).copied())
                    .unwrap_or(0.0);
                let p_ru = whisper_rs::get_lang_id("ru")
                    .and_then(|id| probs.get(id as usize).copied())
                    .unwrap_or(0.0);

                let choice = pick_language(&ranked, p_uk, p_ru, title_hint);
                self.apply_choice(choice)
            }
            Self::Bilingual(a, b) => {
                let Ok(()) = state.pcm_to_mel(samples_16k, threads) else {
                    return a;
                };
                let Ok((_, probs)) = state.lang_detect(0, threads) else {
                    return a;
                };
                let pa = whisper_rs::get_lang_id(a)
                    .and_then(|id| probs.get(id as usize).copied())
                    .unwrap_or(0.0);
                let pb = whisper_rs::get_lang_id(b)
                    .and_then(|id| probs.get(id as usize).copied())
                    .unwrap_or(0.0);
                if pb > pa { b } else { a }
            }
        }
    }
}

fn should_retry_with_temp(
    active_ratio: f32,
    pre_norm_rms: f32,
    track_rms: &TrackRms,
    raw_segments: &[Segment],
) -> bool {
    if active_ratio < RETRY_MIN_ACTIVE_RATIO || pre_norm_rms < track_rms.retry_floor() {
        return false;
    }
    if !raw_segments.is_empty() {
        let mean_silence =
            raw_segments.iter().map(|s| s.silence).sum::<f32>() / raw_segments.len() as f32;
        if mean_silence > RETRY_MAX_NO_SPEECH {
            return false;
        }
    }
    true
}

fn trimmed_overlap_bounds(
    win_start_ms: u64,
    trim_offset_ms: u64,
    raw_overlap_end_ms: u64,
) -> (u64, u64) {
    let slice_start_ms = win_start_ms.saturating_add(trim_offset_ms);
    (slice_start_ms, raw_overlap_end_ms.max(slice_start_ms))
}

struct WhisperPass<'a> {
    threads: i32,
    sampling: SamplingMode,
    language: &'static str,
    isolated: bool,
    temperature_inc: f32,
    cancel: &'a Arc<AtomicBool>,
}

fn run_whisper_pass(
    state: &mut WhisperState,
    audio: &[f32],
    pass: &WhisperPass<'_>,
) -> Result<Vec<Segment>, String> {
    let mut params = FullParams::new(pass.sampling.to_strategy());
    params.set_n_threads(pass.threads);
    params.set_language(Some(pass.language));
    params.set_no_context(true);
    params.set_token_timestamps(true);
    params.set_suppress_blank(true);
    params.set_suppress_nst(true);
    params.set_temperature(0.0);
    params.set_temperature_inc(pass.temperature_inc);
    params.set_no_speech_thold(if pass.isolated { 0.45 } else { 0.60 });
    params.set_logprob_thold(-1.0);
    params.set_entropy_thold(2.7);
    params.set_print_special(false);
    params.set_print_progress(false);
    params.set_print_realtime(false);
    params.set_print_timestamps(false);
    unsafe {
        params.set_abort_callback(Some(should_stop));
        params.set_abort_callback_user_data(Arc::as_ptr(pass.cancel).cast_mut().cast());
    }
    state
        .full(params, audio)
        .map_err(|error| error.to_string())?;

    Ok(state
        .as_iter()
        .map(|segment| Segment {
            start: segment.start_timestamp(),
            end: segment.end_timestamp(),
            silence: segment.no_speech_probability(),
            tokens: (0..segment.n_tokens())
                .filter_map(|index| segment.get_token(index))
                .map(|token| {
                    let data = token.token_data();
                    Token {
                        text: token
                            .to_str_lossy()
                            .map(|text| text.into_owned())
                            .unwrap_or_default(),
                        start: data.t0,
                        end: data.t1,
                        aligned: data.t_dtw,
                    }
                })
                .collect(),
        })
        .collect())
}

#[allow(clippy::too_many_arguments)]
fn transcribe_slice(
    state: &mut WhisperState,
    samples_16k: &[f32],
    threads: i32,
    sampling: SamplingMode,
    lang_resolver: &mut LanguageResolver,
    track_rms: &mut TrackRms,
    isolated: bool,
    vad_20ms: Option<&[f32]>,
    cancel: &Arc<AtomicBool>,
) -> Result<Vec<LyricLine>, String> {
    let local_env = VocalEnvelope::compute(samples_16k);
    track_rms.observe(local_env.p95_rms());
    let Some(normalized) = preprocess::normalize_chunk_relative(samples_16k, track_rms) else {
        return Ok(Vec::new());
    };
    let language = lang_resolver.resolve(state, &normalized, threads.max(1) as usize);

    let mut pass = WhisperPass {
        threads,
        sampling,
        language,
        isolated,
        temperature_inc: 0.0,
        cancel,
    };
    let segments = run_whisper_pass(state, &normalized, &pass)?;
    let mut chunk_lines = lines::build(&segments);

    if chunk_lines.is_empty()
        && !cancel.load(Ordering::Relaxed)
        && should_retry_with_temp(
            local_env.active_ratio(isolated, vad_20ms),
            preprocess::chunk_rms(samples_16k),
            track_rms,
            &segments,
        )
    {
        pass.temperature_inc = 0.2;
        let retry_segments = run_whisper_pass(state, &normalized, &pass)?;
        chunk_lines = lines::build(&retry_segments);
    }

    preprocess::snap_words(&mut chunk_lines, &local_env, isolated);
    Ok(chunk_lines)
}

fn recognize(
    job: &mut Job,
    cancel: &Arc<AtomicBool>,
    loaded: &mut Option<(Model, WhisperContext)>,
    separator: &mut Option<(usize, Separator)>,
    vad: &mut Option<SileroVad>,
    loaded_at: &mut Option<Instant>,
) -> Answer {
    if cancel.load(Ordering::Relaxed) {
        return Err("cancelled".into());
    }
    if loaded.as_ref().is_none_or(|(model, _)| *model != job.model) {
        *loaded = None;
        *loaded_at = None;
        *loaded = Some((job.model, load(job.model)?));
        *loaded_at = Some(Instant::now());
    }
    if vad.is_none() && Asset::Vad.is_installed() {
        match SileroVad::load(&Asset::Vad.path()) {
            Ok(loaded_vad) => {
                *vad = Some(loaded_vad);
                *loaded_at = Some(Instant::now());
            }
            Err(error) => {
                log::warn!("Silero VAD could not be loaded, falling back to RMS VAD: {error}");
            }
        }
    }
    let Some((_, context)) = loaded else {
        return Err("the model is not loaded".into());
    };
    let mut state = context.create_state().map_err(|error| error.to_string())?;
    let threads = i32::try_from(job.threads.clamp(1, 64)).unwrap_or(1);
    let sampling = job.sampling;
    let mut lang_resolver = LanguageResolver::new(job.language, job.title_hint);
    let frame_samples = (SAMPLE_RATE as usize * 20) / 1000;

    match std::mem::replace(&mut job.audio, AudioInput::Mono16k(Vec::new())) {
        AudioInput::Mono16k(samples) => {
            let env = VocalEnvelope::compute(&samples);
            let vad_20ms = match vad.as_mut() {
                Some(v) => match v.probs_20ms(&samples, env.len(), cancel) {
                    Ok(probs) => Some(probs),
                    Err(err) if err == "cancelled" => return Err(err),
                    Err(err) => {
                        log::warn!("Silero VAD failed on track, falling back to RMS VAD: {err}");
                        None
                    }
                },
                None => None,
            };
            let mut track_rms = TrackRms::new();
            track_rms.observe(env.p95_rms());
            let chunks = preprocess::chunk_active(samples.len(), &env, false, vad_20ms.as_deref());
            let mut all_lines: Vec<LyricLine> = Vec::new();
            for chunk in chunks {
                if cancel.load(Ordering::Relaxed) {
                    return Err("cancelled".into());
                }
                let start_frame = chunk.start / frame_samples;
                let n_chunk_frames = (chunk.end - chunk.start) / frame_samples;
                let chunk_vad = vad_20ms
                    .as_deref()
                    .and_then(|v| v.get(start_frame..start_frame + n_chunk_frames));
                let mut chunk_lines = transcribe_slice(
                    &mut state,
                    &samples[chunk.start..chunk.end],
                    threads,
                    sampling,
                    &mut lang_resolver,
                    &mut track_rms,
                    false,
                    chunk_vad,
                    cancel,
                )?;
                let abs_offset_ms = (chunk.start as u64 * 1000) / u64::from(SAMPLE_RATE);
                preprocess::shift_lines(&mut chunk_lines, abs_offset_ms);
                let overlap_end_ms = ((chunk.start + chunk.overlap_with_prev) as u64 * 1000)
                    / u64::from(SAMPLE_RATE);
                preprocess::merge_chunk_lines(
                    &mut all_lines,
                    chunk_lines,
                    abs_offset_ms,
                    overlap_end_ms,
                );
                if !all_lines.is_empty()
                    && let Some(on_partial) = &job.on_partial
                {
                    on_partial(all_lines.clone());
                }
            }
            drop(samples);
            Ok(all_lines)
        }
        AudioInput::Stereo44k(stereo) => {
            if separator
                .as_ref()
                .is_none_or(|(sep_threads, _)| *sep_threads != job.threads)
            {
                *separator = None;
                *separator = Some((
                    job.threads,
                    Separator::load(&Asset::Vocals.path(), job.threads, MdxConfig::DEFAULT)?,
                ));
                *loaded_at = Some(Instant::now());
            }
            let Some((_, sep)) = separator else {
                return Err("the vocal separator is not loaded".into());
            };

            let total = stereo.len();
            let mut ranges: Vec<(usize, usize, usize)> = Vec::new();
            let mut cursor = 0;
            while cursor < total {
                let win_len = if ranges.is_empty() {
                    FIRST_VOCAL_WINDOW_44K
                } else {
                    VOCAL_WINDOW_44K
                };
                let end = (cursor + win_len).min(total);
                let overlap = if cursor == 0 { 0 } else { VOCAL_OVERLAP_44K };
                ranges.push((cursor, end, overlap));
                if end == total {
                    break;
                }
                cursor = end.saturating_sub(VOCAL_OVERLAP_44K).max(cursor + 1);
            }

            let mut on_whisper = job.on_whisper.take();
            let on_partial = job.on_partial.as_deref();
            let mut track_rms = TrackRms::new();
            let answer = std::thread::scope(|scope| {
                let (tx, rx) = mpsc::sync_channel::<Result<(usize, usize, Vec<f32>), String>>(2);
                let stereo_ref = &stereo;
                let ranges_ref = &ranges;
                scope.spawn(move || {
                    for &(start_44k, end_44k, overlap_44k) in ranges_ref {
                        if cancel.load(Ordering::Relaxed) {
                            break;
                        }
                        let res = sep.isolate_range(stereo_ref, start_44k, end_44k, cancel);
                        if tx
                            .send(res.map(|mono| (start_44k, overlap_44k, mono)))
                            .is_err()
                        {
                            break;
                        }
                    }
                });

                let mut all_lines: Vec<LyricLine> = Vec::new();
                let consumer_result = (|| -> Answer {
                    for item in &rx {
                        if cancel.load(Ordering::Relaxed) {
                            return Err("cancelled".into());
                        }
                        let (start_44k, overlap_44k, mono_16k) = item?;
                        if let Some(notify) = on_whisper.take() {
                            notify();
                        }
                        let env = VocalEnvelope::compute(&mono_16k);
                        let vad_20ms = match vad.as_mut() {
                            Some(v) => match v.probs_20ms(&mono_16k, env.len(), cancel) {
                                Ok(probs) => Some(probs),
                                Err(err) if err == "cancelled" => return Err(err),
                                Err(err) => {
                                    log::warn!(
                                        "Silero VAD failed on window, falling back to RMS VAD: {err}"
                                    );
                                    None
                                }
                            },
                            None => None,
                        };
                        let Some((trim_start, trim_end)) = preprocess::trim_window(
                            mono_16k.len(),
                            &env,
                            true,
                            vad_20ms.as_deref(),
                        ) else {
                            continue;
                        };
                        let trim_start_frame = trim_start / frame_samples;
                        let trim_frames = (trim_end - trim_start) / frame_samples;
                        let slice_vad = vad_20ms
                            .as_deref()
                            .and_then(|v| v.get(trim_start_frame..trim_start_frame + trim_frames));
                        let mut chunk_lines = transcribe_slice(
                            &mut state,
                            &mono_16k[trim_start..trim_end],
                            threads,
                            sampling,
                            &mut lang_resolver,
                            &mut track_rms,
                            true,
                            slice_vad,
                            cancel,
                        )?;
                        let win_start_ms = (start_44k as u64 * 1000) / u64::from(VOCAL_SAMPLE_RATE);
                        let trim_offset_ms = (trim_start as u64 * 1000) / u64::from(SAMPLE_RATE);
                        let (overlap_start_ms, overlap_end_ms) = trimmed_overlap_bounds(
                            win_start_ms,
                            trim_offset_ms,
                            ((start_44k + overlap_44k) as u64 * 1000)
                                / u64::from(VOCAL_SAMPLE_RATE),
                        );
                        preprocess::shift_lines(&mut chunk_lines, overlap_start_ms);
                        preprocess::merge_chunk_lines(
                            &mut all_lines,
                            chunk_lines,
                            overlap_start_ms,
                            overlap_end_ms,
                        );
                        if !all_lines.is_empty()
                            && let Some(cb) = on_partial
                        {
                            cb(all_lines.clone());
                        }
                    }
                    Ok(all_lines)
                })();
                drop(rx);
                consumer_result
            });
            drop(stereo);
            answer
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn language_tie_breaker_uses_cyrillic_hint_only_within_margin() {
        let choice = pick_language(&[("ru", 0.48), ("uk", 0.42)], 0.42, 0.48, Some("uk"));
        assert_eq!(choice, LanguageChoice::Locked("uk"));

        let en = pick_language(&[("en", 0.88), ("uk", 0.05)], 0.05, 0.02, Some("uk"));
        assert_eq!(en, LanguageChoice::Locked("en"));

        let ru = pick_language(&[("ru", 0.85), ("uk", 0.05)], 0.05, 0.85, Some("uk"));
        assert_eq!(ru, LanguageChoice::Locked("ru"));

        let bi = pick_language(&[("en", 0.55), ("uk", 0.30)], 0.30, 0.05, Some("uk"));
        assert_eq!(bi, LanguageChoice::Bilingual("en", "uk"));
    }

    #[test]
    fn language_resolver_keeps_bilingual_after_mixed_first_chunk() {
        let mut resolver = LanguageResolver::new("auto", Some("uk"));
        let chunk1_choice = pick_language(&[("en", 0.55), ("uk", 0.30)], 0.30, 0.05, Some("uk"));
        assert_eq!(resolver.apply_choice(chunk1_choice), "en");
        assert_eq!(resolver, LanguageResolver::Bilingual("en", "uk"));
    }

    #[test]
    fn retry_guard_blocks_temperature_fallback_on_bleed_windows_and_empty_pass1() {
        let mut track = TrackRms::new();
        track.observe(0.25);

        assert!(!should_retry_with_temp(0.10, 0.10, &track, &[]));
        assert!(!should_retry_with_temp(0.50, 0.01, &track, &[]));

        assert!(should_retry_with_temp(0.50, 0.12, &track, &[]));

        let noisy = [Segment {
            start: 0,
            end: 100,
            silence: 0.75,
            tokens: Vec::new(),
        }];
        assert!(!should_retry_with_temp(0.50, 0.12, &track, &noisy));
    }

    #[test]
    fn trimmed_overlap_bounds_never_invert() {
        // When trim_window skips 5s of leading silence past a 3s overlap, start == end (no panic).
        let (start, end) = trimmed_overlap_bounds(10_000, 5_000, 13_000);
        assert_eq!((start, end), (15_000, 15_000));

        let (start, end) = trimmed_overlap_bounds(10_000, 500, 13_000);
        assert_eq!((start, end), (10_500, 13_000));
    }

    #[tokio::test]
    #[ignore = "network and a model"]
    async fn recognizes_a_song() {
        let song = std::env::var("WHISPER_TEST_SONG").unwrap();
        let found = crate::soundcloud::search(&song).await.unwrap();
        for track in found.into_iter().filter(|t| t.duration_ms < 300_000) {
            println!("{} · {} · {} ms", track.id, track.title, track.duration_ms);
            let started = std::time::Instant::now();
            let samples = match crate::player::analysis::samples(track, None).await {
                Ok(samples) => samples,
                Err(error) => {
                    println!("  {error}");
                    continue;
                }
            };
            let seconds = samples.len() / 16_000;
            println!("  {seconds} s of audio in {:?}", started.elapsed());
            let started = std::time::Instant::now();
            let job = |samples| Job {
                model: Model::Base,
                threads: 3,
                sampling: SamplingMode::Greedy,
                language: "en",
                title_hint: None,
                audio: AudioInput::Mono16k(samples),
                on_whisper: None,
                on_partial: None,
            };
            let lines = run(job(samples.clone())).await.unwrap();
            println!("  {} lines in {:?}", lines.len(), started.elapsed());
            for line in &lines {
                println!("  {:>6} {}", line.start_ms, line.text);
            }
            assert!(!lines.is_empty());

            let dropped = tokio::time::timeout(Duration::from_millis(500), run(job(samples)));
            assert!(dropped.await.is_err());
            let started = std::time::Instant::now();
            unload().await;
            println!("  stopped in {:?}", started.elapsed());
            assert!(started.elapsed() < Duration::from_secs(5));
            return;
        }
        panic!("no song could be read");
    }
}
