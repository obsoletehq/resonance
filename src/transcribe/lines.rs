//! Recognized tokens into lines of timed words.

use crate::models::{LyricLine, LyricWord};

const LONGEST_WORD_MS: i64 = 2_000;
/// A first word held longer than this has an instrumental part glued onto it.
const STRETCHED_MS: i64 = 2_500;
const FIRST_WORD_MS: i64 = 600;
/// Consecutive identical lines beyond this count are treated as Whisper hallucination loops.
/// Pop/rock choruses often repeat 3-4 times, so only 6+ consecutive repeats are dropped.
const MAX_CONSECUTIVE_REPEATS: usize = 5;

/// Cost-based line breaking thresholds.
const HARD_GAP_MS: i64 = 1_200;
const MED_GAP_MS: i64 = 850;
const SOFT_GAP_MS: i64 = 450;
const HELD_WORD_MS: i64 = 600;
const HELD_GAP_MS: i64 = 250;
const MIN_SOFT_WORDS: usize = 4;
const TARGET_WORDS: usize = 8;
const TARGET_CHARS: usize = 46;
const MAX_WORDS_ORPHAN_SAFE: usize = 12;

/// All times are in hundredths of a second.
pub struct Token {
    pub text: String,
    pub start: i64,
    pub end: i64,
    /// The start by alignment, far closer to the voice; negative when unknown.
    pub aligned: i64,
}

pub struct Segment {
    pub start: i64,
    pub end: i64,
    /// How likely nobody speaks, 0..1.
    pub silence: f32,
    pub tokens: Vec<Token>,
}

/// "[Music]", "♪" and the credits subtitle files end with.
fn is_noise(text: &str) -> bool {
    const MARKS: [&str; 8] = [
        "music",
        "music playing",
        "музыка",
        "instrumental",
        "applause",
        "silence",
        "blank_audio",
        "no speech",
    ];
    let text = text
        .trim_matches(|c| "♪♫[]()*-.… ".contains(c))
        .to_lowercase();
    text.is_empty()
        || MARKS.contains(&text.as_str())
        || text.starts_with("субтитры")
        || text.contains("subtitles by")
}

fn ends_sentence(word: &str) -> bool {
    word.trim_end().ends_with(['.', '!', '?', '…'])
}

fn has_soft_punct(word: &str) -> bool {
    word.trim_end().ends_with([',', ';', ':'])
}

struct Word {
    start: i64,
    token_end: i64,
    text: String,
}

/// A leading space starts a new word; words keep the space after them.
fn words(segment: &Segment) -> Vec<Word> {
    let mut words: Vec<Word> = Vec::new();
    for token in &segment.tokens {
        let text = token.text.as_str();
        if text.is_empty() || text.starts_with("[_") || text.starts_with("<|") {
            continue;
        }
        match words.last_mut() {
            Some(word) if !text.starts_with(' ') => {
                word.text.push_str(text);
                word.token_end = word.token_end.max(token.end * 10);
            }
            previous => {
                if let Some(word) = previous {
                    word.text.push(' ');
                }
                let start = if token.aligned >= 0 {
                    token.aligned
                } else {
                    token.start
                };
                let start_ms = start.max(segment.start) * 10;
                let end_ms = (token.end * 10).max(start_ms + 1);
                words.push(Word {
                    start: start_ms,
                    token_end: end_ms,
                    text: text.trim_start().to_owned(),
                });
            }
        }
    }
    words
}

fn line(words: Vec<LyricWord>) -> Option<LyricLine> {
    let (start_ms, end_ms) = (words.first()?.start_ms, words.last()?.end_ms);
    let text: String = words.iter().map(|word| word.text.as_str()).collect();
    Some(LyricLine {
        start_ms,
        end_ms,
        text: text.trim().to_owned(),
        words,
    })
}

pub fn build(segments: &[Segment]) -> Vec<LyricLine> {
    let mut lines: Vec<LyricLine> = Vec::new();
    let mut heard: Vec<String> = Vec::new();
    for segment in segments.iter().filter(|segment| segment.silence <= 0.6) {
        let mut words = words(segment);
        let text: String = words.iter().map(|word| word.text.as_str()).collect();
        let text = text.trim().to_owned();
        if is_noise(&text) {
            continue;
        }
        if heard.len() >= MAX_CONSECUTIVE_REPEATS
            && heard[heard.len() - MAX_CONSECUTIVE_REPEATS..]
                .iter()
                .all(|prev| prev == &text)
        {
            continue;
        }
        heard.push(text);
        if let [first, second, ..] = words.as_mut_slice()
            && second.start - first.start > STRETCHED_MS
        {
            first.start = second.start - FIRST_WORD_MS;
        }
        let n = words.len();
        let starts: Vec<i64> = words.iter().map(|word| word.start).collect();
        let ends: Vec<bool> = words.iter().map(|word| ends_sentence(&word.text)).collect();
        let soft_punct: Vec<bool> = words.iter().map(|word| has_soft_punct(&word.text)).collect();
        let gaps: Vec<i64> = (0..n)
            .map(|i| {
                starts
                    .get(i + 1)
                    .map_or(0, |&next| (next - words[i].token_end).max(0))
            })
            .collect();
        let durs: Vec<i64> = (0..n)
            .map(|i| {
                let cap = starts.get(i + 1).copied().unwrap_or(segment.end * 10);
                (words[i].token_end.min(cap) - words[i].start).clamp(1, LONGEST_WORD_MS)
            })
            .collect();
        // Hard break positions used to compute remaining words and avoid 1-word orphans.
        let is_hard_after = |idx: usize, row_len: usize| -> bool {
            ends[idx]
                || gaps[idx] >= HARD_GAP_MS
                || (gaps[idx] >= MED_GAP_MS && row_len >= MIN_SOFT_WORDS)
        };

        let mut row: Vec<LyricWord> = Vec::new();
        let mut row_chars: usize = 0;
        for (index, word) in words.into_iter().enumerate() {
            let next = starts.get(index + 1).copied();
            let until = next.unwrap_or(segment.end * 10);
            let length = (until - word.start).clamp(1, LONGEST_WORD_MS);
            row_chars += word.text.chars().count();
            row.push(LyricWord {
                start_ms: word.start.max(0) as u64,
                end_ms: (word.start + length).max(0) as u64,
                text: word.text,
            });

            let hard_break = is_hard_after(index, row.len());
            // Count words remaining until the next sentence end or >= 1.2s gap.
            let left = (index + 1..n)
                .position(|k| ends[k] || gaps[k] >= HARD_GAP_MS)
                .map_or(n.saturating_sub(index + 1), |at| at + 1);
            let would_orphan = left == 1;

            let held_phrase_end = durs[index] > HELD_WORD_MS && gaps[index] >= HELD_GAP_MS;
            let soft_signal = gaps[index] >= SOFT_GAP_MS || soft_punct[index] || held_phrase_end;
            let at_target = row.len() >= TARGET_WORDS || row_chars >= TARGET_CHARS;
            let soft_break = !would_orphan
                && ((row.len() >= MIN_SOFT_WORDS && soft_signal) || at_target);
            let forced_cap = row.len() >= MAX_WORDS_ORPHAN_SAFE;

            if hard_break || soft_break || forced_cap {
                lines.extend(line(std::mem::take(&mut row)));
                row_chars = 0;
            }
        }
        lines.extend(line(row));
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    fn token(text: &str, start: i64, end: i64) -> Token {
        Token {
            text: text.into(),
            start,
            end,
            aligned: -1,
        }
    }

    fn segment(start: i64, end: i64, tokens: Vec<Token>) -> Segment {
        Segment {
            start,
            end,
            silence: 0.1,
            tokens,
        }
    }

    #[test]
    fn tokens_are_joined_into_words() {
        let lines = build(&[segment(
            100,
            300,
            vec![
                token("[_BEG_]", 100, 100),
                token(" Hel", 100, 120),
                token("lo", 120, 150),
                token(" world", 160, 220),
                token("<|endoftext|>", 300, 300),
            ],
        )]);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].text, "Hello world");
        let words: Vec<_> = lines[0]
            .words
            .iter()
            .map(|word| (word.text.as_str(), word.start_ms, word.end_ms))
            .collect();
        assert_eq!(words, [("Hello ", 1000, 1600), ("world", 1600, 3000)]);
    }

    #[test]
    fn a_first_word_stretched_over_an_intro_is_moved() {
        let mut first = token(" We're", 0, 10);
        first.aligned = 100;
        let mut second = token(" no", 10, 20);
        second.aligned = 1890;
        let lines = build(&[segment(0, 2000, vec![first, second])]);
        assert_eq!(lines[0].start_ms, 18_300);
    }

    #[test]
    fn long_segments_are_split_at_sentences() {
        let tokens = [" One", " more", " time.", " We're", " gonna", " go"];
        let tokens = tokens
            .iter()
            .zip(0..)
            .map(|(text, at)| token(text, at * 10, at * 10 + 10));
        let lines = build(&[segment(0, 70, tokens.collect())]);
        let texts: Vec<_> = lines.iter().map(|line| line.text.as_str()).collect();
        assert_eq!(texts, ["One more time.", "We're gonna go"]);
        assert_eq!(lines[1].start_ms, 300);
    }

    #[test]
    fn cost_breaker_splits_at_breaths_and_avoids_one_word_orphans() {
        // 9 short words with no pause: breaking at 8 would leave a 1-word orphan, so keep 9.
        let count = |words: i64| -> Vec<usize> {
            let tokens = (0..words).map(|at| token(" la", at * 10, at * 10 + 10));
            let lines = build(&[segment(0, words * 10, tokens.collect())]);
            lines.iter().map(|line| line.words.len()).collect()
        };
        assert_eq!(count(8), [8]);
        assert_eq!(count(9), [9]);
        assert_eq!(count(10), [8, 2]);
        assert_eq!(count(12), [8, 4]);

        // 0.6s sung breath after 4 words triggers a soft break without waiting for 1.8s.
        let breath_tokens = vec![
            token(" hold", 0, 20),
            token(" on", 25, 40),
            token(" to", 45, 60),
            token(" me", 65, 80),
            // 600ms gap (80 -> 140 in centiseconds)
            token(" right", 140, 160),
            token(" through", 165, 180),
            token(" the", 185, 200),
            token(" night", 205, 230),
        ];
        let lines = build(&[segment(0, 250, breath_tokens)]);
        let texts: Vec<_> = lines.iter().map(|line| line.text.as_str()).collect();
        assert_eq!(texts, ["hold on to me", "right through the night"]);
    }

    #[test]
    fn chorus_repeated_four_times_is_kept_six_times_is_filtered() {
        let said = |at: i64, text: &str, silence: f32| Segment {
            silence,
            ..segment(at, at + 100, vec![token(&format!(" {text}"), at, at + 50)])
        };
        let lines = build(&[
            said(0, "[Music]", 0.1),
            said(100, "♪", 0.1),
            said(200, "real line", 0.9),
            said(300, "yeah", 0.1),
            said(400, "yeah", 0.1),
            said(500, "yeah", 0.1),
            said(600, "yeah", 0.1),
            said(700, "yeah", 0.1),
            said(800, "yeah", 0.1), // 6th consecutive repeat -> dropped
            said(900, "end", 0.1),
        ]);
        let texts: Vec<_> = lines.iter().map(|line| line.text.as_str()).collect();
        assert_eq!(texts, ["yeah", "yeah", "yeah", "yeah", "yeah", "end"]);
    }
}
