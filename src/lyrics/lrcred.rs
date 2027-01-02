//! Lrc.Red: ISRC-keyed catalogue returning word-timed eLRC or line-synced LRC.

use serde::Deserialize;
use url::Url;

use super::{
    HTTP_TIMEOUT as TIMEOUT, MAX_BODY, USER_AGENT, lrc,
    matching::{Wanted, best_by_duration, strip_noise},
};
use crate::{
    innertube::{self, Error, Result},
    models::Lyrics,
    soundcloud::read_limited,
};

const SOURCE: &str = "Lrc.Red";
const ROOT: &str = "https://lrc.red";

#[derive(Debug, Deserialize)]
struct SearchAnswer {
    #[serde(default)]
    hits: Vec<Hit>,
}

#[derive(Debug, Deserialize)]
struct Hit {
    isrc: String,
    #[serde(default)]
    duration: Option<f64>,
}

fn best_hit(wanted_ms: u64, hits: &[Hit]) -> Option<&Hit> {
    best_by_duration(wanted_ms, hits, |hit| hit.duration)
}

async fn search(query: &str) -> Result<Vec<Hit>> {
    let url = Url::parse_with_params(&format!("{ROOT}/search.json"), &[("q", query)])
        .map_err(|e| Error::Network(e.to_string()))?;
    let response = innertube::http()
        .get(url)
        .header("User-Agent", USER_AGENT)
        .timeout(TIMEOUT)
        .send()
        .await?;
    let status = response.status().as_u16();
    if !response.status().is_success() {
        return Err(Error::http("lrc.red", status));
    }
    let answer: SearchAnswer = serde_json::from_slice(&read_limited(response, MAX_BODY).await?)?;
    Ok(answer.hits)
}

pub(super) async fn find(wanted: &Wanted) -> Result<Option<Lyrics>> {
    let mut hits = search(&format!("{} {}", wanted.title, wanted.artist)).await?;
    let mut isrc = best_hit(wanted.duration_ms, &hits).map(|h| h.isrc.clone());
    if isrc.is_none() && wanted.duration_ms > 0 {
        let clean = strip_noise(&wanted.title);
        if !clean.is_empty() && clean != wanted.title {
            hits = search(&clean).await?;
            isrc = best_hit(wanted.duration_ms, &hits).map(|h| h.isrc.clone());
        }
    }
    let Some(isrc) = isrc else {
        return Ok(None);
    };
    let url = Url::parse(&format!("{ROOT}/s/{isrc}.lrc"))
        .map_err(|e| Error::Network(e.to_string()))?;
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
        return Err(Error::http("lrc.red", status));
    }
    let raw = String::from_utf8_lossy(&read_limited(response, MAX_BODY).await?).into_owned();
    Ok(lrc::read(&raw).map(|lyrics| Lyrics {
        source: Some(SOURCE.into()),
        ..lyrics
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_closest_duration_within_tolerance() {
        let hits = vec![
            Hit {
                isrc: "FAR".into(),
                duration: Some(250.0),
            },
            Hit {
                isrc: "CLOSE".into(),
                duration: Some(201.5),
            },
        ];
        assert_eq!(best_hit(200_000, &hits).map(|h| h.isrc.as_str()), Some("CLOSE"));
        assert!(best_hit(100_000, &hits).is_none());
    }
}
