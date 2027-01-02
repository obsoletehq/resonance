pub mod account;
mod client;
mod library;
pub mod media;
pub mod session;
#[cfg(test)]
mod tests;

use serde_json::Value;

pub(crate) use client::read_limited;
pub use library::{is_link, resolve};
pub use media::{Stream, resolve_stream};

use crate::{
    innertube::{Result, json},
    models::{Cover, SearchResult, Shelf, Track, TrackArtist},
};

pub const ID_PREFIX: &str = "sc:";

const SEARCH_LIMIT: &str = "30";
const RELATED_LIMIT: &str = "20";

pub fn native_id(track_id: &str) -> Option<u64> {
    track_id.strip_prefix(ID_PREFIX)?.parse().ok()
}

fn number(value: &Value, key: &str) -> u64 {
    value.get(key).and_then(Value::as_u64).unwrap_or(0)
}

fn artwork(url: &str) -> String {
    url.replacen("-large.", "-t500x500.", 1)
        .replacen("/large/", "/t500x500/", 1)
}

fn parse_track(value: &Value) -> Option<Track> {
    let id = number(value, "id");
    let title = json::trimmed(value, "title")?;
    if id == 0 {
        return None;
    }
    let artist = json::text(value, "/publisher_metadata/artist")
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .or_else(|| json::trimmed(value, "metadata_artist"))
        .or_else(|| json::text(value, "/user/username"))
        .unwrap_or("SoundCloud");
    let cover = json::trimmed(value, "artwork_url")
        .or_else(|| json::text(value, "/user/avatar_url"))
        .map(artwork);
    let duration = match number(value, "full_duration") {
        0 => number(value, "duration"),
        full => full,
    };
    Some(Track {
        id: format!("{ID_PREFIX}{id}"),
        title: title.to_owned(),
        artists: vec![TrackArtist {
            id: None,
            name: artist.to_owned(),
        }],
        duration_ms: duration,
        cover: cover.map(|url| Cover {
            url,
            ..Cover::default()
        }),
        explicit: value
            .pointer("/publisher_metadata/explicit")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        unavailable: json::str_of(value, "policy") == Some("BLOCK"),
        plays: Some(number(value, "playback_count")).filter(|plays| *plays > 0),
        permalink: json::trimmed(value, "permalink_url").map(str::to_owned),
        ..Track::default()
    })
}

fn playable(answer: &Value) -> Vec<Track> {
    json::items(answer, "collection")
        .iter()
        .filter_map(parse_track)
        .filter(|track| !track.unavailable)
        .collect()
}

pub async fn search(query: &str) -> Result<Vec<Track>> {
    let query = query.trim();
    if query.is_empty() {
        return Ok(Vec::new());
    }
    let answer = client::get("/search/tracks", &[("q", query), ("limit", SEARCH_LIMIT)]).await?;
    Ok(playable(&answer))
}

pub async fn search_playlists(query: &str, albums: bool) -> Result<Vec<SearchResult>> {
    let path = if albums {
        "/search/albums"
    } else {
        "/search/playlists_without_albums"
    };
    let answer = client::get(path, &[("q", query.trim()), ("limit", SEARCH_LIMIT)]).await?;
    Ok(playlist_cards(&answer))
}

pub async fn suggestions(query: &str) -> Result<Vec<String>> {
    let answer = client::get("/search/queries", &[("q", query), ("limit", "6")]).await?;
    Ok(json::items(&answer, "collection")
        .iter()
        .filter_map(|item| Some(json::trimmed(item, "query")?.to_owned()))
        .collect())
}

fn playlist_cards(list: &Value) -> Vec<SearchResult> {
    json::items(list, "collection")
        .iter()
        .filter_map(account::release)
        .map(|release| SearchResult::Playlist {
            id: release.id,
            title: release.title,
            author: release.artists.into_iter().next().map(|artist| artist.name),
            cover: release.cover,
        })
        .collect()
}

pub async fn selections() -> Result<Vec<Shelf>> {
    let answer = client::get("/mixed-selections", &[("limit", "10")]).await?;
    Ok(json::items(&answer, "collection")
        .iter()
        .map(|selection| Shelf {
            title: json::trimmed(selection, "title")
                .unwrap_or_default()
                .to_owned(),
            items: playlist_cards(&selection["items"]),
        })
        .filter(|shelf| !shelf.items.is_empty())
        .collect())
}

pub async fn charts() -> Result<Vec<Shelf>> {
    let query = [
        ("kind", "trending"),
        ("genre", "soundcloud:genres:all-music"),
        ("limit", "20"),
    ];
    let answer = client::get("/charts", &query).await?;
    let items = json::items(&answer, "collection")
        .iter()
        .filter_map(|item| parse_track(json::object(item, "track")?))
        .map(SearchResult::Track)
        .collect();
    Ok(vec![Shelf {
        title: String::new(),
        items,
    }])
}

pub async fn related(id: u64) -> Result<Vec<Track>> {
    let path = format!("/tracks/{id}/related");
    let answer = client::get(&path, &[("limit", RELATED_LIMIT)]).await?;
    Ok(playable(&answer))
}
