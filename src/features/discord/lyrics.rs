//! Resolves the lyric text shown in Discord Rich Presence at a playback position.

use super::activity::MAX_TEXT;
use crate::{
    features::lyrics::is_instrumental_text,
    models::{LyricLine, Lyrics},
};

/// Only fall back to the album name during silences at least this long; shorter gaps hold the
/// current line so Discord does not waste a rate-limit slot flickering between lines.
const MIN_GAP_CLEAR_MS: u64 = 5_000;

fn shift(ms: u64, offset_ms: i64) -> u64 {
    (ms as i64 + offset_ms).max(0) as u64
}

fn fit_text(text: &str, max_chars: usize) -> String {
    let trimmed = text.trim();
    let count = trimmed.chars().count();
    if count <= max_chars {
        return trimmed.to_owned();
    }
    let keep = max_chars.saturating_sub(1);
    let tail: String = trimmed.chars().skip(count - keep).collect();
    // Avoid cutting the first visible word in half when a space sits near the start.
    let clean = tail
        .find(char::is_whitespace)
        .filter(|&index| index < tail.len() / 2)
        .map_or(tail.as_str(), |index| tail[index..].trim_start());
    format!("…{clean}")
}

fn line_end_ms(
    line: &LyricLine,
    line_start: u64,
    next_start: Option<u64>,
    offset_ms: i64,
) -> Option<u64> {
    let raw_end = if line.end_ms > line.start_ms {
        Some(shift(line.end_ms, offset_ms))
    } else {
        line.words
            .last()
            .map(|word| shift(word.end_ms, offset_ms))
            .filter(|&end| end > line_start)
    };
    match (raw_end, next_start) {
        (Some(end), Some(next)) if next > line_start => Some(end.min(next)),
        (Some(end), _) => Some(end),
        (None, next) => next,
    }
}

fn is_vocal(line: &LyricLine) -> bool {
    let trimmed = line.text.trim();
    !trimmed.is_empty() && !is_instrumental_text(trimmed)
}

/// Computes the active pair of lyric lines at `position_ms`.
///
/// Groups adjacent vocal lines separated by less than `MIN_GAP_CLEAR_MS` into pairs of two so
/// Discord receives half as many updates without skipping lines. Clears to `None` during long
/// silences, instrumentals, and after the last line ends.
pub fn lyric_at(
    lyrics: &Lyrics,
    offset_ms: i64,
    position_ms: u64,
) -> Option<(String, Option<String>)> {
    if !lyrics.synced
        || !lyrics
            .lines
            .iter()
            .any(|line| line.start_ms != 0 || line.end_ms != 0)
    {
        return None;
    }

    // Scan contiguous vocal pairs up to `position_ms` without allocating.
    let mut i = 0;
    let mut active: Option<(usize, Option<usize>)> = None;
    let mut next_pair_start: Option<u64> = None;
    while i < lyrics.lines.len() {
        if !is_vocal(&lyrics.lines[i]) {
            i += 1;
            continue;
        }
        let first_idx = i;
        let first_start = shift(lyrics.lines[first_idx].start_ms, offset_ms);
        if first_start > position_ms {
            next_pair_start = Some(first_start);
            break;
        }
        let second_idx = lyrics.lines.get(i + 1).and_then(|next| {
            if !is_vocal(next) {
                return None;
            }
            let next_start = shift(next.start_ms, offset_ms);
            let first_end = line_end_ms(
                &lyrics.lines[first_idx],
                first_start,
                Some(next_start),
                offset_ms,
            );
            let gap = first_end.map_or(0, |end| next_start.saturating_sub(end));
            (gap < MIN_GAP_CLEAR_MS).then_some(i + 1)
        });
        active = Some((first_idx, second_idx));
        i += if second_idx.is_some() { 2 } else { 1 };
    }

    let (first_idx, second_idx) = active?;
    let last_idx = second_idx.unwrap_or(first_idx);
    let last_line = &lyrics.lines[last_idx];
    let last_start = shift(last_line.start_ms, offset_ms);
    let next_raw_start = lyrics
        .lines
        .get(last_idx + 1)
        .map(|next| shift(next.start_ms, offset_ms));
    let pair_end = line_end_ms(last_line, last_start, next_raw_start, offset_ms);
    let clears_on_end = match (pair_end, next_pair_start) {
        (Some(end), Some(next)) => next.saturating_sub(end) >= MIN_GAP_CLEAR_MS,
        (Some(_), None) => true,
        (None, _) => false,
    };

    if clears_on_end && pair_end.is_some_and(|end| position_ms >= end) {
        return None;
    }

    Some((
        fit_text(lyrics.lines[first_idx].text.trim(), MAX_TEXT),
        second_idx.map(|idx| fit_text(lyrics.lines[idx].text.trim(), MAX_TEXT)),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(start_ms: u64, end_ms: u64, text: &str) -> LyricLine {
        LyricLine {
            start_ms,
            end_ms,
            text: text.into(),
            words: vec![],
        }
    }

    fn synced_lyrics() -> Lyrics {
        Lyrics {
            synced: true,
            source: None,
            lines: vec![
                line(1_000, 3_000, "line one"),
                line(3_000, 5_000, "line two"),
                line(6_000, 8_000, "line three"),
                line(9_000, 10_000, "♪"),
                line(10_000, 12_000, "after break"),
                line(12_000, 14_000, "pair partner"),
                line(20_000, 22_000, "solo ending"),
            ],
        }
    }

    #[test]
    fn groups_two_lines_at_a_time_and_respects_breaks() {
        let lyrics = synced_lyrics();
        assert_eq!(lyric_at(&lyrics, 0, 500), None);
        // Pair (0, 1) holds through both lines and the 1s gap until line 2 starts at 6s.
        assert_eq!(
            lyric_at(&lyrics, 0, 1_000),
            Some(("line one".into(), Some("line two".into())))
        );
        assert_eq!(
            lyric_at(&lyrics, 0, 4_200),
            Some(("line one".into(), Some("line two".into())))
        );
        // Line 2 stands alone before the instrumental line; does not cross into line 4.
        assert_eq!(
            lyric_at(&lyrics, 0, 6_500),
            Some(("line three".into(), None))
        );
        // Pair (4, 5) clears at 14s because the silence until line 6 (20s) is >= 5s.
        assert_eq!(
            lyric_at(&lyrics, 0, 11_000),
            Some(("after break".into(), Some("pair partner".into())))
        );
        assert_eq!(lyric_at(&lyrics, 0, 15_000), None);
        // Solo last line shows and then clears permanently at 22s.
        assert_eq!(
            lyric_at(&lyrics, 0, 20_500),
            Some(("solo ending".into(), None))
        );
        assert_eq!(lyric_at(&lyrics, 0, 22_000), None);
    }

    #[test]
    fn respects_offset_and_unsynced_lyrics() {
        let lyrics = synced_lyrics();
        assert_eq!(lyric_at(&lyrics, 500, 1_400), None);
        assert_eq!(
            lyric_at(&lyrics, -500, 1_000),
            Some(("line one".into(), Some("line two".into())))
        );

        let plain = Lyrics {
            synced: false,
            ..lyrics
        };
        assert_eq!(lyric_at(&plain, 0, 1_500), None);
    }

    #[test]
    fn handles_unicode_and_long_lines() {
        let long_text = format!(
            "{} trailing",
            (0..30).map(|_| "word").collect::<Vec<_>>().join(" ")
        );
        let lyrics = Lyrics {
            synced: true,
            source: None,
            lines: vec![
                line(0, 1_000, "こんにちは世界"),
                line(2_000, 5_000, &long_text),
            ],
        };
        let (first, second) = lyric_at(&lyrics, 0, 500).unwrap();
        assert_eq!(first, "こんにちは世界");
        let shown = second.unwrap();
        assert!(shown.starts_with('…'));
        assert!(shown.ends_with("trailing"));
        assert!(shown.chars().count() <= MAX_TEXT);
    }
}
