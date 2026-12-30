//! YouTube Music playback and watchtime tracking beacons (`videostats*`).
//!
//! Feeds official YouTube Music Listening History and Yearly Recaps using the
//! existing `WEB_REMIX` cookie session (`ytmusic-auth.json`).

use std::{
    collections::HashMap,
    sync::LazyLock,
    time::{Duration, Instant},
};

use parking_lot::Mutex;
use rand::Rng as _;
use reqwest::{StatusCode, header};
use serde_json::{Value, json};
use url::Url;

use super::{
    Error, Result, auth,
    client::{http, post_with_cookies},
    json::text,
    profiles::WEB_REMIX,
    web_session,
};

const BROWSER: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/140.0.0.0 Safari/537.36";
const BEACON_TIMEOUT: Duration = Duration::from_secs(8);
const CACHED_URL_TTL: Duration = Duration::from_secs(5 * 60);
const MAX_CACHED_URLS: usize = 32;
const CPN_LEN: usize = 16;
const CPN_ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789-_";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlaybackUrls {
    pub playback_url: String,
    pub watchtime_url: String,
}

#[derive(Clone, Debug)]
pub struct TrackingSession {
    pub video_id: String,
    pub cpn: String,
    pub urls: PlaybackUrls,
    pub duration_secs: f64,
    pub format_itag: Option<u32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlaybackBeaconState {
    Playing,
    Paused,
    Ended,
}

impl PlaybackBeaconState {
    fn as_str(self) -> &'static str {
        match self {
            Self::Playing => "playing",
            Self::Paused => "paused",
            Self::Ended => "ended",
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct BeaconState {
    pub position_secs: f64,
    pub real_time_secs: f64,
    pub volume_percent: u8,
    pub state: PlaybackBeaconState,
}

#[derive(Clone, Copy, Debug)]
pub struct WatchSegment {
    pub start_secs: f64,
    pub end_secs: f64,
    pub position_secs: f64,
    pub real_time_secs: f64,
    pub volume_percent: u8,
    pub state: PlaybackBeaconState,
    pub is_final: bool,
}

struct CachedEntry {
    urls: PlaybackUrls,
    saved_at: Instant,
}

static URL_CACHE: LazyLock<Mutex<HashMap<String, CachedEntry>>> = LazyLock::new(Mutex::default);

/// Generates a random 16-character URL-safe client playback nonce (`cpn`).
pub fn new_cpn() -> String {
    let mut rng = rand::rng();
    (0..CPN_LEN)
        .map(|_| {
            let idx = rng.random_range(0..CPN_ALPHABET.len());
            CPN_ALPHABET[idx] as char
        })
        .collect()
}

fn is_allowed_tracking_url(raw: &str) -> bool {
    let Ok(parsed) = Url::parse(raw) else {
        return false;
    };
    if parsed.scheme() != "https" {
        return false;
    }
    let Some(host) = parsed.host_str() else {
        return false;
    };
    host == "youtube.com"
        || host.ends_with(".youtube.com")
        || host == "google.com"
        || host.ends_with(".google.com")
}

/// Extracts `videostatsPlaybackUrl` and `videostatsWatchtimeUrl` from a `/player` response.
pub fn parse_playback_urls(player_json: &Value) -> Option<PlaybackUrls> {
    let playback = text(player_json, "/playbackTracking/videostatsPlaybackUrl/baseUrl")?;
    let watchtime = text(player_json, "/playbackTracking/videostatsWatchtimeUrl/baseUrl")?;
    if !is_allowed_tracking_url(playback) || !is_allowed_tracking_url(watchtime) {
        return None;
    }
    Some(PlaybackUrls {
        playback_url: playback.to_owned(),
        watchtime_url: watchtime.to_owned(),
    })
}

/// Stores account-bound tracking URLs parsed from an authenticated `WEB_REMIX` `/player` answer.
pub(super) fn remember_urls(video_id: &str, urls: PlaybackUrls) {
    let now = Instant::now();
    let mut cache = URL_CACHE.lock();
    cache.retain(|_, entry| now.duration_since(entry.saved_at) < CACHED_URL_TTL);
    if cache.len() >= MAX_CACHED_URLS
        && let Some(oldest_key) = cache
            .iter()
            .min_by_key(|(_, entry)| entry.saved_at)
            .map(|(key, _)| key.clone())
    {
        cache.remove(&oldest_key);
    }
    cache.insert(
        video_id.to_owned(),
        CachedEntry {
            urls,
            saved_at: now,
        },
    );
}

fn take_cached_urls(video_id: &str) -> Option<PlaybackUrls> {
    let mut cache = URL_CACHE.lock();
    let entry = cache.remove(video_id)?;
    (entry.saved_at.elapsed() < CACHED_URL_TTL).then_some(entry.urls)
}

/// Whether listening history sync is enabled and a web session cookie is available.
pub fn is_enabled() -> bool {
    auth::preferences().sync_history && web_session::is_signed_in()
}

/// Returns true for errors that should disable tracking for the rest of the current track.
pub fn is_unrecoverable(error: &Error) -> bool {
    match error {
        Error::SignInRequired => true,
        Error::Http { status, .. } => (400..500).contains(status),
        _ => false,
    }
}

/// Fetches account-bound `playbackTracking` URLs for `video_id`.
/// Reuses URLs recently captured by `audio.rs` when available to avoid a duplicate `/player` POST.
pub async fn fetch_urls(video_id: &str) -> Result<Option<PlaybackUrls>> {
    if !is_enabled() {
        return Ok(None);
    }
    if let Some(urls) = take_cached_urls(video_id) {
        return Ok(Some(urls));
    }
    let body = json!({
        "videoId": video_id,
        "contentCheckOk": true,
        "racyCheckOk": true,
    });
    let mut renewed = false;
    loop {
        let Some(cookies) = web_session::cookies() else {
            return Ok(None);
        };
        let answer = post_with_cookies(&WEB_REMIX, "player", &body, "", &cookies).await;
        match answer {
            Ok(json) => return Ok(parse_playback_urls(&json)),
            Err(Error::SignInRequired) if !renewed && web_session::renew(&cookies).await => {
                renewed = true;
            }
            Err(error) => return Err(error),
        }
    }
}

fn has_query_key(url: &Url, key: &str) -> bool {
    url.query_pairs().any(|(existing, _)| existing == key)
}

fn fmt_secs(secs: f64) -> String {
    format!("{:.3}", secs.max(0.0))
}

fn append_common_params(url: &mut Url, session: &TrackingSession, state: BeaconState) {
    let has_el = has_query_key(url, "el");
    let mut query = url.query_pairs_mut();
    query
        .append_pair("cpn", &session.cpn)
        .append_pair("c", WEB_REMIX.name)
        .append_pair("cver", WEB_REMIX.version)
        .append_pair("ver", "2")
        .append_pair("hl", "en")
        .append_pair("gl", "US")
        .append_pair("docid", &session.video_id)
        .append_pair("cmt", &fmt_secs(state.position_secs))
        .append_pair("rt", &fmt_secs(state.real_time_secs))
        .append_pair("len", &fmt_secs(session.duration_secs))
        .append_pair("state", state.state.as_str())
        .append_pair("volume", &state.volume_percent.min(100).to_string())
        .append_pair("muted", if state.volume_percent == 0 { "1" } else { "0" });
    if !has_el {
        query.append_pair("el", "detailpage");
    }
    if let Some(itag) = session.format_itag {
        query.append_pair("fmt", &itag.to_string());
    }
}

fn build_playback_url(session: &TrackingSession, state: BeaconState) -> Result<Url> {
    let mut url = Url::parse(&session.urls.playback_url)
        .map_err(|error| Error::Parse(format!("playback tracking url: {error}")))?;
    append_common_params(&mut url, session, state);
    Ok(url)
}

fn build_watchtime_url(session: &TrackingSession, segment: WatchSegment) -> Result<Url> {
    let mut url = Url::parse(&session.urls.watchtime_url)
        .map_err(|error| Error::Parse(format!("watchtime tracking url: {error}")))?;
    append_common_params(
        &mut url,
        session,
        BeaconState {
            position_secs: segment.position_secs,
            real_time_secs: segment.real_time_secs,
            volume_percent: segment.volume_percent,
            state: segment.state,
        },
    );
    let mut query = url.query_pairs_mut();
    query
        .append_pair("st", &fmt_secs(segment.start_secs))
        .append_pair("et", &fmt_secs(segment.end_secs));
    if segment.is_final {
        query.append_pair("final", "1");
    }
    drop(query);
    Ok(url)
}

async fn send_beacon(url: Url, endpoint: &'static str) -> Result<()> {
    let mut renewed = false;
    loop {
        let cookies = web_session::cookies().ok_or(Error::SignInRequired)?;
        let authorization = web_session::authorization(&cookies).ok_or(Error::SignInRequired)?;
        let auth_user = web_session::auth_user();
        let response = http()
            .get(url.clone())
            .timeout(BEACON_TIMEOUT)
            .header(header::ORIGIN, WEB_REMIX.origin)
            .header(header::REFERER, format!("{}/", WEB_REMIX.origin))
            .header(header::USER_AGENT, WEB_REMIX.user_agent.unwrap_or(BROWSER))
            .header(header::AUTHORIZATION, authorization)
            .header(header::COOKIE, &cookies)
            .header("x-goog-authuser", auth_user)
            .send()
            .await?;
        let status = response.status();
        if matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
            if !renewed && web_session::renew(&cookies).await {
                renewed = true;
                continue;
            }
            return Err(Error::SignInRequired);
        }
        if !status.is_success() {
            return Err(Error::http(endpoint, status.as_u16()));
        }
        log::debug!("youtube {endpoint}: {status}");
        return Ok(());
    }
}

/// Sends the initial `videostatsPlaybackUrl` beacon that registers the track in Watch History.
pub async fn send_playback(session: &TrackingSession, state: BeaconState) -> Result<()> {
    let url = build_playback_url(session, state)?;
    send_beacon(url, "videostatsPlayback").await
}

/// Sends a `videostatsWatchtimeUrl` beacon for a played segment. Zero-length segments are skipped.
pub async fn send_watchtime(session: &TrackingSession, segment: WatchSegment) -> Result<()> {
    if segment.end_secs <= segment.start_secs {
        return Ok(());
    }
    let url = build_watchtime_url(session, segment)?;
    send_beacon(url, "videostatsWatchtime").await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_session() -> TrackingSession {
        TrackingSession {
            video_id: "dQw4w9WgXcQ".into(),
            cpn: "AbCdEfGhIjKlMnOp".into(),
            urls: PlaybackUrls {
                playback_url: "https://s.youtube.com/api/stats/playback?ns=yt&el=detailpage&cl=123"
                    .into(),
                watchtime_url: "https://s.youtube.com/api/stats/watchtime?ns=yt&cl=456".into(),
            },
            duration_secs: 212.5,
            format_itag: Some(140),
        }
    }

    #[test]
    fn generates_url_safe_16_char_cpn() {
        let first = new_cpn();
        let second = new_cpn();
        assert_eq!(first.len(), CPN_LEN);
        assert!(first.bytes().all(|b| CPN_ALPHABET.contains(&b)));
        assert_ne!(first, second);
    }

    #[test]
    fn parses_valid_playback_tracking_urls_and_rejects_bad_hosts() {
        let valid = json!({
            "playbackTracking": {
                "videostatsPlaybackUrl": {
                    "baseUrl": "https://s.youtube.com/api/stats/playback?ns=yt"
                },
                "videostatsWatchtimeUrl": {
                    "baseUrl": "https://music.youtube.com/api/stats/watchtime?ns=yt"
                }
            }
        });
        let urls = parse_playback_urls(&valid).unwrap();
        assert!(urls.playback_url.contains("playback"));
        assert!(urls.watchtime_url.contains("watchtime"));

        let http_only = json!({
            "playbackTracking": {
                "videostatsPlaybackUrl": { "baseUrl": "http://s.youtube.com/api/stats/playback" },
                "videostatsWatchtimeUrl": { "baseUrl": "https://s.youtube.com/api/stats/watchtime" }
            }
        });
        assert!(parse_playback_urls(&http_only).is_none());

        let foreign = json!({
            "playbackTracking": {
                "videostatsPlaybackUrl": { "baseUrl": "https://example.com/api/stats/playback" },
                "videostatsWatchtimeUrl": { "baseUrl": "https://s.youtube.com/api/stats/watchtime" }
            }
        });
        assert!(parse_playback_urls(&foreign).is_none());
    }

    #[test]
    fn builds_playback_url_preserving_existing_params_and_el() {
        let session = sample_session();
        let url = build_playback_url(
            &session,
            BeaconState {
                position_secs: 3.125,
                real_time_secs: 3.5,
                volume_percent: 80,
                state: PlaybackBeaconState::Playing,
            },
        )
        .unwrap();
        let pairs: Vec<_> = url.query_pairs().collect();
        assert!(pairs.iter().any(|(k, v)| k == "ns" && v == "yt"));
        assert!(pairs.iter().any(|(k, v)| k == "cl" && v == "123"));
        assert_eq!(pairs.iter().filter(|(k, _)| k == "el").count(), 1);
        assert!(pairs.iter().any(|(k, v)| k == "cpn" && v == "AbCdEfGhIjKlMnOp"));
        assert!(pairs.iter().any(|(k, v)| k == "c" && v == "WEB_REMIX"));
        assert!(pairs.iter().any(|(k, v)| k == "cmt" && v == "3.125"));
        assert!(pairs.iter().any(|(k, v)| k == "rt" && v == "3.500"));
        assert!(pairs.iter().any(|(k, v)| k == "len" && v == "212.500"));
        assert!(pairs.iter().any(|(k, v)| k == "state" && v == "playing"));
        assert!(pairs.iter().any(|(k, v)| k == "volume" && v == "80"));
        assert!(pairs.iter().any(|(k, v)| k == "muted" && v == "0"));
        assert!(pairs.iter().any(|(k, v)| k == "fmt" && v == "140"));
    }

    #[test]
    fn builds_watchtime_url_with_segment_and_final_flag() {
        let session = sample_session();
        let url = build_watchtime_url(
            &session,
            WatchSegment {
                start_secs: 10.0,
                end_secs: 30.25,
                position_secs: 30.25,
                real_time_secs: 30.5,
                volume_percent: 0,
                state: PlaybackBeaconState::Ended,
                is_final: true,
            },
        )
        .unwrap();
        let pairs: Vec<_> = url.query_pairs().collect();
        assert!(pairs.iter().any(|(k, v)| k == "cl" && v == "456"));
        assert!(pairs.iter().any(|(k, v)| k == "el" && v == "detailpage"));
        assert!(pairs.iter().any(|(k, v)| k == "st" && v == "10.000"));
        assert!(pairs.iter().any(|(k, v)| k == "et" && v == "30.250"));
        assert!(pairs.iter().any(|(k, v)| k == "state" && v == "ended"));
        assert!(pairs.iter().any(|(k, v)| k == "muted" && v == "1"));
        assert!(pairs.iter().any(|(k, v)| k == "final" && v == "1"));
    }
}
