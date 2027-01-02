//! LyricsPlus (YouLyPlus backend): Apple Music word-timed lyrics as KPOE JSON.

use serde::Deserialize;
use url::Url;

use super::{
    HTTP_TIMEOUT as TIMEOUT, MAX_BODY, USER_AGENT,
    lrc::with_ends,
    matching::{Wanted, strip_noise},
    ttml,
};
use crate::{
    innertube::{self, Error, Result},
    models::{LyricLine, LyricWord, Lyrics},
    soundcloud::read_limited,
};

const SOURCE: &str = "LyricsPlus";
const URL: &str = "https://lyricsplus.binimum.org/v2/lyrics/get";
const MATCH_TOLERANCE_SECS: f64 = 5.0;

#[derive(Debug, Deserialize)]
struct Kpoe {
    #[serde(rename = "type", default)]
    kind: String,
    #[serde(default)]
    metadata: KpoeMeta,
    #[serde(default)]
    lyrics: Vec<KpoeLine>,
}

#[derive(Debug, Default, Deserialize)]
struct KpoeMeta {
    #[serde(rename = "totalDuration")]
    total_duration: Option<String>,
}

#[derive(Debug, Deserialize)]
struct KpoeLine {
    time: f64,
    duration: f64,
    #[serde(default)]
    text: String,
    #[serde(default)]
    syllabus: Vec<KpoeSyllable>,
}

#[derive(Debug, Deserialize)]
struct KpoeSyllable {
    time: f64,
    duration: f64,
    #[serde(default)]
    text: String,
}

/// Restores inter-word spaces from `line_text` when a source sends bare words without spaces.
fn restore_spaces(line_text: &str, words: &mut [LyricWord]) {
    if words.len() < 2 || words.iter().any(|w| w.text.chars().any(char::is_whitespace)) {
        return;
    }
    let mut cursor = 0usize;
    for index in 0..words.len() {
        let needle = words[index].text.as_str();
        let Some(rel) = line_text[cursor..].find(needle) else {
            return;
        };
        cursor += rel + needle.len();
        if let Some(next) = words.get(index + 1)
            && let Some(next_rel) = line_text[cursor..].find(next.text.as_str())
        {
            let between = &line_text[cursor..cursor + next_rel];
            if !between.is_empty() && between.chars().all(char::is_whitespace) {
                words[index].text.push_str(between);
            }
        }
    }
}

fn to_lyrics(kpoe: Kpoe, wanted_ms: u64) -> Option<Lyrics> {
    if wanted_ms > 0
        && let Some(theirs_ms) = kpoe.metadata.total_duration.as_deref().and_then(ttml::parse_time)
    {
        let diff = (wanted_ms as f64 - theirs_ms as f64).abs() / 1000.;
        if diff > MATCH_TOLERANCE_SECS {
            return None;
        }
    }
    let word_timed = kpoe.kind == "Word";
    let mut lines: Vec<LyricLine> = kpoe
        .lyrics
        .into_iter()
        .filter(|line| !line.text.trim().is_empty() || !line.syllabus.is_empty())
        .map(|line| {
            let start_ms = line.time.max(0.).round() as u64;
            let end_ms = (line.time + line.duration).max(0.).round() as u64;
            let mut words: Vec<LyricWord> = if word_timed {
                line.syllabus
                    .into_iter()
                    .filter(|s| !s.text.is_empty())
                    .map(|s| {
                        let ws = s.time.max(0.).round() as u64;
                        let we = (s.time + s.duration).max(0.).round() as u64;
                        LyricWord {
                            start_ms: ws,
                            end_ms: we.max(ws + 1),
                            text: s.text,
                        }
                    })
                    .collect()
            } else {
                Vec::new()
            };
            restore_spaces(&line.text, &mut words);
            let text = if line.text.trim().is_empty() {
                words.iter().map(|w| w.text.as_str()).collect::<String>()
            } else {
                line.text
            };
            LyricLine {
                start_ms,
                end_ms,
                text: text.trim().to_owned(),
                words,
            }
        })
        .collect();
    if lines.is_empty() {
        return None;
    }
    lines = with_ends(lines);
    if lines.is_empty() {
        return None;
    }
    Some(Lyrics {
        lines,
        synced: true,
        source: Some(SOURCE.into()),
    })
}

pub(super) async fn find(wanted: &Wanted, album: Option<&str>) -> Result<Option<Lyrics>> {
    let clean = strip_noise(&wanted.title);
    let title = if clean.is_empty() {
        wanted.title.clone()
    } else {
        clean
    };
    let mut query = vec![("title", title), ("artist", wanted.artist.clone())];
    if let Some(album) = album.map(str::trim).filter(|a| !a.is_empty()) {
        query.push(("album", album.to_owned()));
    }
    if wanted.duration_ms > 0 {
        query.push((
            "duration",
            ((wanted.duration_ms as f64 / 1000.).round() as u64).to_string(),
        ));
    }
    let url = Url::parse_with_params(URL, &query).map_err(|e| Error::Network(e.to_string()))?;
    let response = innertube::http()
        .get(url)
        .header("User-Agent", USER_AGENT)
        .timeout(TIMEOUT)
        .send()
        .await?;
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    let status = response.status().as_u16();
    if !response.status().is_success() {
        return Err(Error::http("lyricsplus.binimum.org", status));
    }
    let kpoe: Kpoe = serde_json::from_slice(&read_limited(response, MAX_BODY).await?)?;
    Ok(to_lyrics(kpoe, wanted.duration_ms))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_kpoe_words_and_rejects_wrong_duration() {
        let raw = r#"{
            "type": "Word",
            "metadata": { "totalDuration": "3:00.000" },
            "lyrics": [{
                "time": 1000,
                "duration": 2000,
                "text": "Hello world",
                "syllabus": [
                    { "time": 1000, "duration": 800, "text": "Hello" },
                    { "time": 1800, "duration": 1200, "text": "world" }
                ]
            }]
        }"#;
        let kpoe: Kpoe = serde_json::from_str(raw).unwrap();
        let lyrics = to_lyrics(kpoe, 181_000).unwrap();
        assert!(lyrics.has_words());
        assert_eq!(lyrics.lines[0].words[0].text, "Hello ");
        assert_eq!(lyrics.lines[0].words[1].text, "world");

        let kpoe: Kpoe = serde_json::from_str(raw).unwrap();
        assert!(to_lyrics(kpoe, 120_000).is_none());
    }
}
