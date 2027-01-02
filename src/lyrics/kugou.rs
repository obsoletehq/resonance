//! Kugou synced LRC provider (`kugou.com`).

use serde_json::Value;
use url::Url;

use super::{
    HTTP_TIMEOUT as TIMEOUT, MAX_BODY, USER_AGENT, lrc,
    matching::{Wanted, best_by_duration},
};
use crate::{
    innertube::{self, Error, Result},
    models::Lyrics,
    soundcloud::read_limited,
};

const SOURCE: &str = "Kugou";

async fn get_json(url: Url) -> Result<Value> {
    let response = innertube::http()
        .get(url)
        .header("User-Agent", USER_AGENT)
        .timeout(TIMEOUT)
        .send()
        .await?;
    let status = response.status().as_u16();
    if !response.status().is_success() {
        return Err(Error::http("kugou.com", status));
    }
    Ok(serde_json::from_slice(
        &read_limited(response, MAX_BODY).await?,
    )?)
}

fn best_hash(wanted_ms: u64, songs: &[Value]) -> Option<&str> {
    best_by_duration(wanted_ms, songs, |song| {
        song.get("Duration").and_then(Value::as_f64)
    })
    .and_then(|song| song.get("FileHash"))
    .and_then(Value::as_str)
}

pub(super) async fn find(wanted: &Wanted) -> Result<Option<Lyrics>> {
    let query = format!("{} {}", wanted.title, wanted.artist);
    let search_url = Url::parse_with_params(
        "https://songsearch.kugou.com/song_search_v2",
        &[
            ("keyword", query.as_str()),
            ("page", "1"),
            ("pagesize", "5"),
        ],
    )
    .map_err(|e| Error::Network(e.to_string()))?;
    let found = get_json(search_url).await?;
    let songs = found
        .pointer("/data/lists")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let Some(hash) = best_hash(wanted.duration_ms, songs) else {
        return Ok(None);
    };
    let krc_url = Url::parse_with_params(
        "https://krcs.kugou.com/search",
        &[
            ("ver", "1"),
            ("man", "yes"),
            ("client", "mobi"),
            ("hash", hash),
        ],
    )
    .map_err(|e| Error::Network(e.to_string()))?;
    let krc = get_json(krc_url).await?;
    let (Some(id), Some(accesskey)) = (
        krc.pointer("/candidates/0/id").and_then(Value::as_str),
        krc.pointer("/candidates/0/accesskey").and_then(Value::as_str),
    ) else {
        return Ok(None);
    };
    let dl_url = Url::parse_with_params(
        "https://lyrics.kugou.com/download",
        &[
            ("ver", "1"),
            ("client", "pc"),
            ("id", id),
            ("accesskey", accesskey),
            ("fmt", "lrc"),
        ],
    )
    .map_err(|e| Error::Network(e.to_string()))?;
    let dl = get_json(dl_url).await?;
    let content = dl
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let Some(lrc_text) = lrc::decode_base64(content) else {
        return Ok(None);
    };
    Ok(lrc::read(&lrc_text).map(|lyrics| Lyrics {
        source: Some(SOURCE.into()),
        ..lyrics
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_closest_hash_within_tolerance() {
        let songs = vec![
            serde_json::json!({ "FileHash": "FAR", "Duration": 250 }),
            serde_json::json!({ "FileHash": "CLOSE", "Duration": 198 }),
        ];
        assert_eq!(best_hash(200_000, &songs), Some("CLOSE"));
        assert_eq!(best_hash(100_000, &songs), None);
    }
}
