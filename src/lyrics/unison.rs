//! Unison: Better Lyrics' crowdsourced lyrics database (`unison.betterlyrics.org`).

use serde::Deserialize;
use url::Url;

use super::{HTTP_TIMEOUT as TIMEOUT, MAX_BODY, USER_AGENT, lrc, ttml};
use crate::{
    innertube::{self, Error, Result},
    models::{Lyrics, Track},
    soundcloud::read_limited,
};

const SOURCE: &str = "Unison";
const URL: &str = "https://unison.betterlyrics.org/lyrics";

#[derive(Debug, Deserialize)]
struct Answer {
    data: Data,
}

#[derive(Debug, Default, Deserialize)]
struct Data {
    #[serde(default)]
    lyrics: String,
    #[serde(default)]
    format: String,
}

fn to_lyrics(data: Data) -> Option<Lyrics> {
    let parsed = match data.format.as_str() {
        "plain" => {
            let lines = lrc::parse_plain(&data.lyrics);
            lines
                .iter()
                .any(|line| !line.text.is_empty())
                .then_some(Lyrics {
                    lines,
                    synced: false,
                    source: None,
                })
        }
        "ttml" => ttml::read(&data.lyrics),
        _ => {
            let trimmed = data.lyrics.trim();
            if trimmed.starts_with('<') || trimmed.contains("<p ") || trimmed.contains("<tt") {
                ttml::read(trimmed).or_else(|| lrc::read(&data.lyrics))
            } else {
                lrc::read(&data.lyrics)
            }
        }
    };
    parsed.map(|lyrics| Lyrics {
        source: Some(SOURCE.into()),
        ..lyrics
    })
}

pub(super) async fn find(track: &Track) -> Result<Option<Lyrics>> {
    let query: Vec<(&str, String)> = if track.is_local() || track.is_soundcloud() {
        let mut q = vec![
            ("song", track.title.clone()),
            ("artist", track.artists_line()),
        ];
        if track.duration_ms > 0 {
            q.push((
                "duration",
                ((track.duration_ms as f64 / 1000.).round() as u64).to_string(),
            ));
        }
        q
    } else {
        vec![("v", track.id.clone())]
    };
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
        return Err(Error::http("unison.betterlyrics.org", status));
    }
    let answer: Answer = serde_json::from_slice(&read_limited(response, MAX_BODY).await?)?;
    Ok(to_lyrics(answer.data))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_unison_ttml_and_lrc() {
        let ttml_data = Data {
            format: "ttml".into(),
            lyrics: r#"<tt><body><p begin="00:01.000" end="00:02.000"><span begin="00:01.000" end="00:01.500">Hi</span> <span begin="00:01.500" end="00:02.000">there</span></p></body></tt>"#.into(),
        };
        let lyrics = to_lyrics(ttml_data).unwrap();
        assert!(lyrics.has_words());
        assert_eq!(lyrics.source.as_deref(), Some("Unison"));

        let plain_data = Data {
            format: "plain".into(),
            lyrics: "Line one\nLine two".into(),
        };
        let plain = to_lyrics(plain_data).unwrap();
        assert!(!plain.synced);
        assert_eq!(plain.lines.len(), 2);
    }
}
