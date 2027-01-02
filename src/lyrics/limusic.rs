//! Limusic community/mirrored word-timed lyrics (`lyrics.limusic.app`).

use serde::Deserialize;
use url::Url;

use super::{HTTP_TIMEOUT as TIMEOUT, MAX_BODY, USER_AGENT, lrc::with_ends};
use crate::{
    innertube::{self, Error, Result},
    models::{LyricLine, LyricWord, Lyrics, Track},
    soundcloud::read_limited,
};

const SOURCE: &str = "Limusic";
const ROOT: &str = "https://lyrics.limusic.app";

#[derive(Debug, Default, Deserialize)]
struct Answer {
    #[serde(default)]
    lines: Vec<RawLine>,
    #[serde(default)]
    instrumental: bool,
}

#[derive(Debug, Default, Deserialize)]
struct RawLine {
    time_ms: Option<u64>,
    end_time_ms: Option<u64>,
    #[serde(default)]
    text: String,
    #[serde(default)]
    words: Option<Vec<RawWord>>,
}

#[derive(Debug, Default, Deserialize)]
struct RawWord {
    #[serde(default)]
    text: String,
    start_ms: u64,
    end_ms: u64,
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
}

fn to_lyrics(answer: Answer) -> Option<Lyrics> {
    if answer.instrumental {
        return Some(Lyrics {
            lines: vec![LyricLine {
                text: "[Instrumental]".into(),
                ..LyricLine::default()
            }],
            synced: false,
            source: Some(SOURCE.into()),
        });
    }
    if answer.lines.is_empty() {
        return None;
    }
    let has_times = answer
        .lines
        .iter()
        .any(|line| line.time_ms.is_some() || line.words.as_ref().is_some_and(|w| !w.is_empty()));
    let lines: Vec<LyricLine> = answer
        .lines
        .into_iter()
        .map(|line| {
            let words: Vec<LyricWord> = line
                .words
                .unwrap_or_default()
                .into_iter()
                .filter(|word| !word.text.is_empty())
                .map(|word| LyricWord {
                    start_ms: word.start_ms,
                    end_ms: word.end_ms.max(word.start_ms + 1),
                    text: word.text,
                })
                .collect();
            let start_ms = line
                .time_ms
                .or_else(|| words.first().map(|word| word.start_ms))
                .unwrap_or(0);
            let end_ms = line
                .end_time_ms
                .or_else(|| words.last().map(|word| word.end_ms))
                .unwrap_or(0);
            LyricLine {
                start_ms,
                end_ms,
                text: line.text,
                words,
            }
        })
        .collect();
    let lines = if has_times { with_ends(lines) } else { lines };
    if lines.is_empty() {
        return None;
    }
    Some(Lyrics {
        lines,
        synced: has_times,
        source: Some(SOURCE.into()),
    })
}

pub(super) async fn find(track: &Track) -> Result<Option<Lyrics>> {
    if track.is_local() || track.is_soundcloud() || !valid_id(&track.id) {
        return Ok(None);
    }
    let mut query: Vec<(&str, String)> = Vec::new();
    if track.duration_ms > 0 {
        query.push(("title", track.title.trim().to_owned()));
        query.push(("artist", track.artists_line().trim().to_owned()));
        query.push((
            "duration",
            ((track.duration_ms as f64 / 1000.).round() as u64).to_string(),
        ));
    }
    let base = format!("{ROOT}/v1/lyrics/{}", track.id);
    let url = if query.is_empty() {
        Url::parse(&base).map_err(|e| Error::Network(e.to_string()))?
    } else {
        Url::parse_with_params(&base, &query).map_err(|e| Error::Network(e.to_string()))?
    };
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
        return Err(Error::http("lyrics.limusic.app", status));
    }
    let answer: Answer = serde_json::from_slice(&read_limited(response, MAX_BODY).await?)?;
    Ok(to_lyrics(answer))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_word_timed_limusic_answer() {
        let raw = r#"{
            "lines": [{
                "time_ms": 1000,
                "end_time_ms": 2500,
                "text": "Hello world",
                "words": [
                    {"text": "Hello ", "start_ms": 1000, "end_ms": 1600},
                    {"text": "world", "start_ms": 1600, "end_ms": 2500}
                ]
            }]
        }"#;
        let lyrics = to_lyrics(serde_json::from_str(raw).unwrap()).unwrap();
        assert!(lyrics.has_words());
        assert_eq!(lyrics.source.as_deref(), Some("Limusic"));
        assert_eq!(lyrics.lines[0].words.len(), 2);
    }
}
