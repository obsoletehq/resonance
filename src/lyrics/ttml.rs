//! TTML and Apple Music AAML XML lyrics parser (ported from limusic).

use super::lrc::with_ends;
use crate::models::{LyricLine, LyricWord, Lyrics};

/// Parses TTML / AAML XML into timed or plain lyrics.
pub fn read(xml: &str) -> Option<Lyrics> {
    let lines = parse(xml);
    if lines.is_empty() {
        return None;
    }
    let synced = lines
        .iter()
        .any(|line| line.start_ms != 0 || line.end_ms != 0 || !line.words.is_empty());
    Some(Lyrics {
        lines,
        synced,
        source: None,
    })
}

/// Parses `<p begin="..." end="...">` elements and their timed `<span>` word elements.
pub fn parse(xml: &str) -> Vec<LyricLine> {
    let mut lines = Vec::new();
    let mut has_times = false;
    let mut pos = 0;
    while let Some(p_start) = xml[pos..].find("<p") {
        let abs_start = pos + p_start;
        // Skip tags like `<param>` that merely start with `<p`.
        let after_p = xml.as_bytes().get(abs_start + 2).copied();
        if !matches!(after_p, Some(b' ' | b'>' | b'\t' | b'\n' | b'\r')) {
            pos = abs_start + 2;
            continue;
        }
        let Some(tag_end_rel) = xml[abs_start..].find('>') else {
            break;
        };
        let abs_tag_end = abs_start + tag_end_rel;
        let tag = &xml[abs_start..=abs_tag_end];
        if tag.ends_with("/>") {
            pos = abs_tag_end + 1;
            continue;
        }
        let Some(close_rel) = xml[abs_tag_end..].find("</p>") else {
            break;
        };
        let abs_close = abs_tag_end + close_rel;
        let inner = &xml[abs_tag_end + 1..abs_close];
        pos = abs_close + 4;

        let line_begin = parse_xml_attr(tag, "begin").and_then(|s| parse_time(&s));
        let line_end = parse_xml_attr(tag, "end").and_then(|s| parse_time(&s));
        let (text, words) = parse_spans(inner, line_begin, line_end);
        if text.is_empty() && line_begin.is_none() {
            continue;
        }
        has_times |= line_begin.is_some() || !words.is_empty();
        let start_ms = line_begin
            .or_else(|| words.first().map(|word| word.start_ms))
            .unwrap_or(0);
        let end_ms = line_end
            .or_else(|| words.last().map(|word| word.end_ms))
            .unwrap_or(0);
        lines.push(LyricLine {
            start_ms,
            end_ms,
            text,
            words,
        });
    }
    if has_times {
        with_ends(lines)
    } else {
        lines
    }
}

fn parse_spans(
    inner: &str,
    line_begin: Option<u64>,
    line_end: Option<u64>,
) -> (String, Vec<LyricWord>) {
    let mut words: Vec<LyricWord> = Vec::new();
    let mut plain = String::new();
    let mut span_pos = 0;
    let mut in_bg = false;
    let mut last_was_bg = false;
    let mut prefix = String::new();

    while let Some(s_start) = inner[span_pos..].find("<span") {
        let abs_start = span_pos + s_start;
        let Some(tag_end_rel) = inner[abs_start..].find('>') else {
            break;
        };
        let abs_tag_end = abs_start + tag_end_rel;
        let tag = &inner[abs_start..=abs_tag_end];

        let between = &inner[span_pos..abs_start];
        in_bg &= !between.contains("</span>");
        let before = strip_xml_tags(between);
        if !before.is_empty() {
            plain.push_str(&before);
            match words.last_mut() {
                Some(last) if !in_bg || last_was_bg => last.text.push_str(&before),
                _ => prefix.push_str(&before),
            }
        }
        if tag.ends_with("/>") {
            span_pos = abs_tag_end + 1;
            continue;
        }

        let Some(close_rel) = inner[abs_tag_end..].find("</span>") else {
            break;
        };
        let abs_close = abs_tag_end + close_rel;
        let content = &inner[abs_tag_end + 1..abs_close];
        let is_bg_wrapper = parse_xml_attr(tag, "role").as_deref() == Some("x-bg");
        if is_bg_wrapper && !in_bg && content.contains("<span") {
            in_bg = true;
            span_pos = abs_tag_end + 1;
            continue;
        }

        let word_text = strip_xml_tags(content);
        let begin = parse_xml_attr(tag, "begin")
            .and_then(|s| parse_time(&s))
            .or(line_begin);
        let end = parse_xml_attr(tag, "end")
            .and_then(|s| parse_time(&s))
            .or(line_end);

        if let (Some(start_ms), Some(end_ms)) = (begin, end)
            && !word_text.is_empty()
        {
            let text = std::mem::take(&mut prefix).trim_start().to_owned() + &word_text;
            words.push(LyricWord {
                start_ms,
                end_ms: end_ms.max(start_ms + 1),
                text,
            });
            last_was_bg = in_bg;
        }
        plain.push_str(&word_text);
        span_pos = abs_close + 7;
    }

    if span_pos < inner.len() {
        let rest = strip_xml_tags(&inner[span_pos..]);
        plain.push_str(&rest);
        if let Some(last) = words.last_mut() {
            last.text.push_str(rest.trim_end());
        }
    }

    (plain.trim().to_owned(), words)
}

/// Parses TTML timestamps: `hh:mm:ss.fff`, `mm:ss.fff`, `ss.fff`, `12.3s`, `1230ms`.
pub(super) fn parse_time(raw: &str) -> Option<u64> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    if let Some(ms) = raw.strip_suffix("ms") {
        return ms.trim().parse::<f64>().ok().map(|v| v.max(0.).round() as u64);
    }
    if let Some(secs) = raw.strip_suffix('s') {
        return secs
            .trim()
            .parse::<f64>()
            .ok()
            .map(|v| (v.max(0.) * 1000.).round() as u64);
    }
    let parts: Vec<&str> = raw.split(':').collect();
    match parts.as_slice() {
        [secs] => secs
            .parse::<f64>()
            .ok()
            .map(|s| (s.max(0.) * 1000.).round() as u64),
        [mins, secs] => {
            let m: f64 = mins.parse().ok()?;
            let s: f64 = secs.parse().ok()?;
            Some(((m * 60. + s).max(0.) * 1000.).round() as u64)
        }
        [hours, mins, secs] => {
            let h: f64 = hours.parse().ok()?;
            let m: f64 = mins.parse().ok()?;
            let s: f64 = secs.parse().ok()?;
            Some(((h * 3600. + m * 60. + s).max(0.) * 1000.).round() as u64)
        }
        _ => None,
    }
}

fn parse_xml_attr(tag: &str, attr: &str) -> Option<String> {
    for quote in ['"', '\''] {
        let needle = format!("{attr}={quote}");
        let mut search_from = 0;
        while let Some(rel) = tag[search_from..].find(&needle) {
            let pos = search_from + rel;
            let before = tag.as_bytes()[..pos].last().copied();
            // Match either ` attr="..."` or `ns:attr="..."`.
            if matches!(before, None | Some(b' ' | b'\t' | b'\n' | b'\r' | b':')) {
                let value_start = pos + needle.len();
                let value_end = tag[value_start..].find(quote)? + value_start;
                return Some(decode_xml_entities(&tag[value_start..value_end]));
            }
            search_from = pos + needle.len();
        }
    }
    None
}

fn strip_xml_tags(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut in_tag = false;
    for ch in input.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    decode_xml_entities(&out)
}

pub(super) fn decode_xml_entities(input: &str) -> String {
    if !input.contains('&') {
        return input.to_owned();
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        rest = &rest[amp + 1..];
        let Some(semi) = rest.find(';') else {
            out.push('&');
            break;
        };
        let entity = &rest[..semi];
        let decoded = match entity {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                u32::from_str_radix(&entity[2..], 16)
                    .ok()
                    .and_then(char::from_u32)
            }
            _ if entity.starts_with('#') => {
                entity[1..].parse::<u32>().ok().and_then(char::from_u32)
            }
            _ => None,
        };
        if let Some(ch) = decoded {
            out.push(ch);
            rest = &rest[semi + 1..];
        } else {
            out.push('&');
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ttml_word_spans_with_spaces_and_entities() {
        let xml = r#"<tt><body><div>
            <p begin="00:01.000" end="00:03.500">
                <span begin="00:01.000" end="00:01.800">Don&apos;t</span> <span begin="00:01.800" end="00:03.500">stop</span>
            </p>
        </div></body></tt>"#;
        let lyrics = read(xml).unwrap();
        assert!(lyrics.synced);
        assert!(lyrics.has_words());
        assert_eq!(lyrics.lines.len(), 1);
        assert_eq!(lyrics.lines[0].text, "Don't stop");
        assert_eq!(lyrics.lines[0].words.len(), 2);
        assert_eq!(lyrics.lines[0].words[0].text, "Don't ");
        assert_eq!(
            (lyrics.lines[0].words[0].start_ms, lyrics.lines[0].words[0].end_ms),
            (1000, 1800)
        );
        assert_eq!(lyrics.lines[0].words[1].text, "stop");
    }

    #[test]
    fn parses_ttml_time_formats() {
        assert_eq!(parse_time("1:02:03.450"), Some(3_723_450));
        assert_eq!(parse_time("03:53.713"), Some(233_713));
        assert_eq!(parse_time("12.5s"), Some(12_500));
        assert_eq!(parse_time("750ms"), Some(750));
    }

    #[test]
    fn preserves_spaces_in_background_vocals_and_skips_self_closing_p() {
        let xml = r#"<tt><body><div>
            <p begin="00:00.500" end="00:01.000"/>
            <p begin="00:01.000" end="00:04.000">
                <span begin="00:01.000" end="00:01.500">Hey</span> <span ttm:role="x-bg">(<span begin="00:01.500" end="00:02.500">oh</span> <span begin="00:02.500" end="00:04.000">yeah</span>)</span>
            </p>
        </div></body></tt>"#;
        let lyrics = read(xml).unwrap();
        assert_eq!(lyrics.lines.len(), 1);
        assert_eq!(lyrics.lines[0].start_ms, 1000);
        let texts: Vec<&str> = lyrics.lines[0].words.iter().map(|w| w.text.as_str()).collect();
        assert_eq!(texts, vec!["Hey ", "(oh ", "yeah)"]);
    }
}
