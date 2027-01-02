//! QQ Music synced LRC provider (`c.y.qq.com`).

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

const SOURCE: &str = "QQ Music";

async fn get_json(url: Url) -> Result<Value> {
    let response = innertube::http()
        .get(url)
        .header("User-Agent", USER_AGENT)
        .header("Referer", "https://y.qq.com/")
        .timeout(TIMEOUT)
        .send()
        .await?;
    let status = response.status().as_u16();
    if !response.status().is_success() {
        return Err(Error::http("c.y.qq.com", status));
    }
    Ok(serde_json::from_slice(
        &read_limited(response, MAX_BODY).await?,
    )?)
}

fn best_mid(wanted_ms: u64, songs: &[Value]) -> Option<&str> {
    best_by_duration(wanted_ms, songs, |song| {
        song.get("interval").and_then(Value::as_f64)
    })
    .and_then(|song| song.get("mid"))
    .and_then(Value::as_str)
}

pub(super) async fn find(wanted: &Wanted) -> Result<Option<Lyrics>> {
    let query = format!("{} {}", wanted.title, wanted.artist);
    let search_url = Url::parse_with_params(
        "https://c.y.qq.com/splcloud/fcgi-bin/smartbox_new.fcg",
        &[("format", "json"), ("key", query.as_str())],
    )
    .map_err(|e| Error::Network(e.to_string()))?;
    let found = get_json(search_url).await?;
    let mids: Vec<&str> = found
        .pointer("/data/song/itemlist")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|song| song.get("mid")?.as_str())
        .collect();
    if mids.is_empty() {
        return Ok(None);
    }
    let detail_url = Url::parse_with_params(
        "https://c.y.qq.com/v8/fcg-bin/fcg_play_single_song.fcg",
        &[("format", "json"), ("songmid", &mids.join(","))],
    )
    .map_err(|e| Error::Network(e.to_string()))?;
    let detail = get_json(detail_url).await?;
    let songs = detail
        .get("data")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let Some(mid) = best_mid(wanted.duration_ms, songs) else {
        return Ok(None);
    };
    let lyric_url = Url::parse_with_params(
        "https://c.y.qq.com/lyric/fcgi-bin/fcg_query_lyric_new.fcg",
        &[("songmid", mid), ("format", "json"), ("nobase64", "1")],
    )
    .map_err(|e| Error::Network(e.to_string()))?;
    let lyric_resp = get_json(lyric_url).await?;
    let raw = lyric_resp
        .get("lyric")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let decoded = lrc::decode_base64(raw);
    let text = decoded.as_deref().unwrap_or(raw);
    Ok(lrc::read(text).map(|lyrics| Lyrics {
        source: Some(SOURCE.into()),
        ..lyrics
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_closest_mid_within_tolerance() {
        let songs = vec![
            serde_json::json!({ "mid": "far", "interval": 260 }),
            serde_json::json!({ "mid": "close", "interval": 202 }),
        ];
        assert_eq!(best_mid(200_000, &songs), Some("close"));
        assert_eq!(best_mid(100_000, &songs), None);
    }
}
