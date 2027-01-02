use super::lrc::with_ends;
use crate::models::{LyricLine, LyricWord, Lyrics};

#[derive(Default)]
struct RawWord {
    text: String,
    start_ms: Option<u64>,
    end_ms: Option<u64>,
}

#[derive(Default)]
struct RawLine {
    text: String,
    start_ms: Option<u64>,
    end_ms: Option<u64>,
    words: Vec<RawWord>,
}

pub fn read(yaml: &str) -> Option<Lyrics> {
    let mut offset_ms: i64 = 0;
    let mut section = Section::Top;
    let mut line_indent: Option<usize> = None;
    let mut word_indent: Option<usize> = None;
    let mut in_words = false;
    let mut raw_lines: Vec<RawLine> = Vec::new();

    for raw in yaml.lines() {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indent = raw.len() - raw.trim_start_matches(' ').len();

        if indent == 0 && !trimmed.starts_with('-') {
            in_words = false;
            word_indent = None;
            section = match trimmed {
                "metadata:" => Section::Metadata,
                "lines:" => Section::Lines,
                _ => {
                    if section == Section::Lines {
                        break;
                    }
                    Section::Top
                }
            };
            continue;
        }

        match section {
            Section::Top => {}
            Section::Metadata => {
                if let Some(("offset_ms", val)) = split_kv(trimmed)
                    && let Ok(parsed) = val.parse::<i64>()
                {
                    offset_ms = parsed;
                }
            }
            Section::Lines => {
                if let Some(rest) = strip_dash(trimmed) {
                    if !in_words || Some(indent) == line_indent {
                        line_indent.get_or_insert(indent);
                        in_words = false;
                        word_indent = None;
                        raw_lines.push(RawLine::default());
                        if let Some(line) = raw_lines.last_mut() {
                            apply_line_kv(line, rest, &mut in_words);
                        }
                    } else {
                        word_indent.get_or_insert(indent);
                        if let Some(line) = raw_lines.last_mut() {
                            line.words.push(RawWord::default());
                            if let Some(word) = line.words.last_mut() {
                                apply_word_kv(word, rest);
                            }
                        }
                    }
                } else if in_words && word_indent.is_some_and(|wi| indent > wi) {
                    if let Some(word) = raw_lines.last_mut().and_then(|l| l.words.last_mut()) {
                        apply_word_kv(word, trimmed);
                    }
                } else if let Some(line) = raw_lines.last_mut() {
                    in_words = false;
                    word_indent = None;
                    apply_line_kv(line, trimmed, &mut in_words);
                }
            }
        }
    }

    let shift = |ms: u64| (ms as i64 + offset_ms).max(0) as u64;
    let mut lines: Vec<(LyricLine, bool)> = Vec::with_capacity(raw_lines.len());
    let mut has_words = false;

    for raw in raw_lines {
        let line_end = raw.end_ms.map(shift);
        let timed_words: Vec<(String, u64, Option<u64>)> = raw
            .words
            .into_iter()
            .filter_map(|w| {
                let start = shift(w.start_ms?);
                (!w.text.is_empty()).then_some((w.text, start, w.end_ms.map(shift)))
            })
            .collect();

        let mut words = Vec::with_capacity(timed_words.len());
        let mut open_last = false;
        for (i, (text, start_ms, explicit_end)) in timed_words.iter().enumerate() {
            let inferred_end = explicit_end
                .or_else(|| timed_words.get(i + 1).map(|(_, next_start, _)| *next_start))
                .or(line_end);
            if i + 1 == timed_words.len() && inferred_end.is_none() {
                open_last = true;
            }
            let end_ms = inferred_end.unwrap_or(*start_ms + 1).max(*start_ms + 1);
            words.push(LyricWord {
                start_ms: *start_ms,
                end_ms,
                text: text.clone(),
            });
        }
        has_words |= !words.is_empty();

        let text = if raw.text.trim().is_empty() {
            words
                .iter()
                .map(|w| w.text.as_str())
                .collect::<String>()
                .trim()
                .to_owned()
        } else {
            raw.text.trim().to_owned()
        };
        let start_ms = raw
            .start_ms
            .map(shift)
            .or_else(|| words.first().map(|w| w.start_ms))
            .unwrap_or(0);
        let end_ms = line_end
            .or_else(|| {
                (!open_last)
                    .then(|| words.last().map(|w| w.end_ms))
                    .flatten()
            })
            .unwrap_or(0);
        if text.is_empty() && raw.start_ms.is_none() && words.is_empty() {
            continue;
        }
        lines.push((
            LyricLine {
                start_ms,
                end_ms,
                text,
                words,
            },
            open_last,
        ));
    }

    if !has_words {
        return None;
    }

    lines.sort_by_key(|(line, _)| line.start_ms);
    for i in 0..lines.len() {
        if !lines[i].1 {
            continue;
        }
        let next_start = lines.get(i + 1).map(|(next, _)| next.start_ms);
        if let Some(last) = lines[i].0.words.last_mut() {
            let inferred = next_start
                .filter(|&end| end > last.start_ms && end - last.start_ms <= 15_000)
                .unwrap_or(last.start_ms + 5_000);
            last.end_ms = inferred;
            if lines[i].0.end_ms == 0 {
                lines[i].0.end_ms = inferred;
            }
        }
    }

    let lines = with_ends(lines.into_iter().map(|(line, _)| line).collect());

    Some(Lyrics {
        lines,
        synced: true,
        source: None,
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Section {
    Top,
    Metadata,
    Lines,
}

fn strip_dash(trimmed: &str) -> Option<&str> {
    if trimmed == "-" {
        Some("")
    } else {
        trimmed.strip_prefix("- ")
    }
}

fn split_kv(line: &str) -> Option<(&str, &str)> {
    let (key, rest) = line.split_once(':')?;
    Some((key.trim(), rest.trim()))
}

fn apply_line_kv(line: &mut RawLine, text: &str, in_words: &mut bool) {
    let Some((key, val)) = split_kv(text) else {
        return;
    };
    match key {
        "text" => line.text = parse_yaml_string(val),
        "start_ms" => line.start_ms = val.parse().ok(),
        "end_ms" => line.end_ms = val.parse().ok(),
        "words" => *in_words = val.is_empty(),
        _ => {}
    }
}

fn apply_word_kv(word: &mut RawWord, text: &str) {
    let Some((key, val)) = split_kv(text) else {
        return;
    };
    match key {
        "text" => word.text = parse_yaml_string(val),
        "start_ms" => word.start_ms = val.parse().ok(),
        "end_ms" => word.end_ms = val.parse().ok(),
        _ => {}
    }
}

fn parse_yaml_string(raw: &str) -> String {
    if raw.len() >= 2 && raw.starts_with('\'') && raw.ends_with('\'') {
        return raw[1..raw.len() - 1].replace("''", "'");
    }
    if raw.len() >= 2 && raw.starts_with('"') && raw.ends_with('"') {
        if let Ok(decoded) = serde_json::from_str::<String>(raw) {
            return decoded;
        }
        return raw[1..raw.len() - 1].to_owned();
    }
    raw.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_live_lrclib_lyricsfile_with_inferred_word_ends_and_quotes() {
        let yaml = r#"version: '1.0'
metadata:
  title: All Girls Are The Same
  artist: Juice WRLD
  duration_ms: 166000
lines:
- text: They're rotting my-, love
  start_ms: 2840
  end_ms: 5265
  words:
  - text: 'They''re '
    start_ms: 2840
  - text: 'rotting '
    start_ms: 3290
  - text: love
    start_ms: 5043
- text: "Next \"line\""
  start_ms: 6000
  words:
  - text: "Next "
    start_ms: 6000
    end_ms: 6400
  - text: "\"line\""
    start_ms: 6400
plain: |
  ignored
"#;
        let lyrics = read(yaml).expect("word-synced lyrics");
        assert!(lyrics.synced);
        assert!(lyrics.has_words());
        assert_eq!(lyrics.lines.len(), 2);

        let first = &lyrics.lines[0];
        assert_eq!(first.text, "They're rotting my-, love");
        assert_eq!((first.start_ms, first.end_ms), (2840, 5265));
        assert_eq!(first.words.len(), 3);
        assert_eq!(first.words[0].text, "They're ");
        assert_eq!(
            (first.words[0].start_ms, first.words[0].end_ms),
            (2840, 3290)
        );
        assert_eq!(
            (first.words[1].start_ms, first.words[1].end_ms),
            (3290, 5043)
        );
        assert_eq!(
            (first.words[2].start_ms, first.words[2].end_ms),
            (5043, 5265)
        );

        let second = &lyrics.lines[1];
        assert_eq!(second.text, "Next \"line\"");
        assert_eq!(second.words[0].text, "Next ");
        assert_eq!(
            (second.words[0].start_ms, second.words[0].end_ms),
            (6000, 6400)
        );
        assert_eq!(second.words[1].text, "\"line\"");
        assert_eq!(
            (second.words[1].start_ms, second.words[1].end_ms),
            (6400, 11400)
        );
        assert_eq!(second.end_ms, 11400);
    }

    #[test]
    fn applies_metadata_offset_and_returns_none_without_words() {
        let with_offset = r#"version: '1.0'
metadata:
  offset_ms: 500
lines:
  - text: Hello world
    start_ms: 1000
    end_ms: 2000
    words:
      - text: 'Hello '
        start_ms: 1000
      - text: world
        start_ms: 1500
"#;
        let lyrics = read(with_offset).expect("word-synced");
        assert_eq!(lyrics.lines[0].start_ms, 1500);
        assert_eq!(lyrics.lines[0].words[0].start_ms, 1500);
        assert_eq!(lyrics.lines[0].words[0].end_ms, 2000);
        assert_eq!(lyrics.lines[0].words[1].end_ms, 2500);

        let no_words = "version: '1.0'\nlines:\n- text: Plain\n  start_ms: 1000\n";
        assert!(read(no_words).is_none());

        let long_gap = r#"version: '1.0'
lines:
- text: First
  start_ms: 1000
  words:
  - text: First
    start_ms: 1000
- text: After break
  start_ms: 40000
  words:
  - text: After break
    start_ms: 40000
"#;
        let lyrics = read(long_gap).expect("word-synced");
        assert_eq!(lyrics.lines[0].words[0].end_ms, 6000);
        assert_eq!(lyrics.lines[0].end_ms, 6000);
    }
}
