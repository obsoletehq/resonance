//! ListenBrainz API v1 client (`https://api.listenbrainz.org`).

use std::{sync::OnceLock, time::Duration};

use serde::Serialize;
use serde_json::Value;

use crate::state::PendingListen;

const API_BASE: &str = "https://api.listenbrainz.org";
pub const TOKEN_SETTINGS_URL: &str = "https://listenbrainz.org/settings/";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

/// Maximum listens submitted in one `import` batch.
pub const MAX_LISTEN_BATCH: usize = 50;

pub fn profile_url(username: &str) -> String {
    let mut url = url::Url::parse("https://listenbrainz.org/user")
        .expect("static ListenBrainz profile base URL is valid");
    if let Ok(mut segments) = url.path_segments_mut() {
        segments.push(username);
    }
    url.into()
}

fn app_version() -> &'static str {
    option_env!("RESONANCE_VERSION").unwrap_or(env!("CARGO_PKG_VERSION"))
}

fn http_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .user_agent(format!("Resonance/{}", app_version()))
            .timeout(REQUEST_TIMEOUT)
            .build()
            .expect("ListenBrainz HTTP client initializes")
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListenTrack {
    pub artist: String,
    pub track: String,
    pub album: Option<String>,
    pub duration_ms: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ListenBrainzError {
    InvalidToken,
    Network(String),
    RateLimited,
    Transient(String),
    Rejected(String),
}

impl ListenBrainzError {
    pub fn is_retryable(&self) -> bool {
        matches!(
            self,
            Self::Network(_) | Self::RateLimited | Self::Transient(_)
        )
    }
}

#[derive(Serialize)]
struct AdditionalInfo {
    media_player: &'static str,
    media_player_version: &'static str,
    submission_client: &'static str,
    submission_client_version: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    duration_ms: Option<u64>,
}

#[derive(Serialize)]
struct TrackMetadata<'a> {
    artist_name: &'a str,
    track_name: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    release_name: Option<&'a str>,
    additional_info: AdditionalInfo,
}

#[derive(Serialize)]
struct ListenPayload<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    listened_at: Option<u64>,
    track_metadata: TrackMetadata<'a>,
}

#[derive(Serialize)]
struct SubmitBody<'a> {
    listen_type: &'static str,
    payload: Vec<ListenPayload<'a>>,
}

fn additional_info(duration_ms: Option<u64>) -> AdditionalInfo {
    let version = app_version();
    AdditionalInfo {
        media_player: "Resonance",
        media_player_version: version,
        submission_client: "Resonance",
        submission_client_version: version,
        duration_ms: duration_ms.filter(|&d| d > 0),
    }
}

fn classify_http_status(status: reqwest::StatusCode, body: &str) -> ListenBrainzError {
    let detail = serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| v.get("error").and_then(Value::as_str).map(str::to_owned))
        .unwrap_or_else(|| format!("HTTP {}", status.as_u16()));
    match status.as_u16() {
        401 => ListenBrainzError::InvalidToken,
        429 => ListenBrainzError::RateLimited,
        500..=599 => ListenBrainzError::Transient(detail),
        _ => ListenBrainzError::Rejected(detail),
    }
}

pub fn is_valid_token_syntax(token: &str) -> bool {
    let trimmed = token.trim();
    !trimmed.is_empty() && trimmed.bytes().all(|b| (0x21..=0x7e).contains(&b))
}

/// Validates a ListenBrainz user token and returns the associated username.
pub async fn validate_token(token: &str) -> Result<String, ListenBrainzError> {
    if !is_valid_token_syntax(token) {
        return Err(ListenBrainzError::InvalidToken);
    }
    let trimmed = token.trim();
    let response = http_client()
        .get(format!("{API_BASE}/1/validate-token"))
        .header(reqwest::header::AUTHORIZATION, format!("Token {trimmed}"))
        .send()
        .await
        .map_err(|err| ListenBrainzError::Network(err.to_string()))?;
    let status = response.status();
    let body = response
        .text()
        .await
        .map_err(|err| ListenBrainzError::Network(err.to_string()))?;
    if !status.is_success() {
        return Err(classify_http_status(status, &body));
    }
    let json: Value =
        serde_json::from_str(&body).map_err(|err| ListenBrainzError::Rejected(err.to_string()))?;
    let valid = json.get("valid").and_then(Value::as_bool).unwrap_or(false);
    if !valid {
        return Err(ListenBrainzError::InvalidToken);
    }
    json.get("user_name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| ListenBrainzError::Rejected("missing user_name".into()))
}

/// Fetches the total listen count for `username`.
pub async fn get_listen_count(username: &str) -> Result<u64, ListenBrainzError> {
    let mut url = url::Url::parse(API_BASE).expect("static API_BASE is valid");
    if let Ok(mut segments) = url.path_segments_mut() {
        segments.extend(["1", "user", username, "listen-count"]);
    }
    let response = http_client()
        .get(url)
        .send()
        .await
        .map_err(|err| ListenBrainzError::Network(err.to_string()))?;
    let status = response.status();
    let body = response
        .text()
        .await
        .map_err(|err| ListenBrainzError::Network(err.to_string()))?;
    if !status.is_success() {
        return Err(classify_http_status(status, &body));
    }
    let json: Value =
        serde_json::from_str(&body).map_err(|err| ListenBrainzError::Rejected(err.to_string()))?;
    json.get("payload")
        .and_then(|p| p.get("count"))
        .and_then(Value::as_u64)
        .ok_or_else(|| ListenBrainzError::Rejected("missing count".into()))
}

/// Submits a `playing_now` notification to ListenBrainz.
pub async fn submit_now_playing(
    token: &str,
    track: &ListenTrack,
) -> Result<(), ListenBrainzError> {
    let body = SubmitBody {
        listen_type: "playing_now",
        payload: vec![ListenPayload {
            listened_at: None,
            track_metadata: TrackMetadata {
                artist_name: &track.artist,
                track_name: &track.track,
                release_name: track.album.as_deref().filter(|s| !s.trim().is_empty()),
                additional_info: additional_info(track.duration_ms),
            },
        }],
    };
    post_listens(token, &body).await
}

/// Submits one (`single`) or multiple (`import`, up to 50) listens to ListenBrainz.
pub async fn submit_batch(
    token: &str,
    items: &[PendingListen],
) -> Result<usize, ListenBrainzError> {
    let batch = &items[..items.len().min(MAX_LISTEN_BATCH)];
    if batch.is_empty() {
        return Ok(0);
    }
    let listen_type = if batch.len() == 1 { "single" } else { "import" };
    let payload = batch
        .iter()
        .map(|item| ListenPayload {
            listened_at: Some(item.listened_at),
            track_metadata: TrackMetadata {
                artist_name: &item.artist,
                track_name: &item.track,
                release_name: item.album.as_deref().filter(|s| !s.trim().is_empty()),
                additional_info: additional_info(item.duration_ms),
            },
        })
        .collect();
    let body = SubmitBody {
        listen_type,
        payload,
    };
    post_listens(token, &body).await?;
    Ok(batch.len())
}

async fn post_listens(token: &str, body: &SubmitBody<'_>) -> Result<(), ListenBrainzError> {
    let response = http_client()
        .post(format!("{API_BASE}/1/submit-listens"))
        .header(reqwest::header::AUTHORIZATION, format!("Token {token}"))
        .json(body)
        .send()
        .await
        .map_err(|err| ListenBrainzError::Network(err.to_string()))?;
    let status = response.status();
    if status.is_success() {
        return Ok(());
    }
    let text = response
        .text()
        .await
        .map_err(|err| ListenBrainzError::Network(err.to_string()))?;
    Err(classify_http_status(status, &text))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_empty_multiline_or_non_ascii_tokens() {
        assert!(!is_valid_token_syntax(""));
        assert!(!is_valid_token_syntax("   \n\t "));
        assert!(!is_valid_token_syntax("abc\ndef"));
        assert!(!is_valid_token_syntax("abc def"));
        assert!(!is_valid_token_syntax("token-🔑"));
        assert!(is_valid_token_syntax("  12345678-abcd-ef01-2345-6789abcdef01  "));
    }

    #[test]
    fn builds_encoded_profile_url() {
        assert_eq!(
            profile_url("alice"),
            "https://listenbrainz.org/user/alice"
        );
        assert_eq!(
            profile_url("user name"),
            "https://listenbrainz.org/user/user%20name"
        );
    }

    #[test]
    fn classifies_http_errors() {
        assert_eq!(
            classify_http_status(reqwest::StatusCode::UNAUTHORIZED, "{}"),
            ListenBrainzError::InvalidToken
        );
        assert_eq!(
            classify_http_status(reqwest::StatusCode::TOO_MANY_REQUESTS, "{}"),
            ListenBrainzError::RateLimited
        );
        assert!(
            classify_http_status(reqwest::StatusCode::SERVICE_UNAVAILABLE, "{}").is_retryable()
        );
        assert!(!classify_http_status(reqwest::StatusCode::BAD_REQUEST, "{}").is_retryable());
    }

    #[test]
    fn serializes_single_and_playing_now_payloads() {
        let body = SubmitBody {
            listen_type: "playing_now",
            payload: vec![ListenPayload {
                listened_at: None,
                track_metadata: TrackMetadata {
                    artist_name: "M83",
                    track_name: "Midnight City",
                    release_name: Some("Hurry Up, We're Dreaming"),
                    additional_info: additional_info(Some(243_000)),
                },
            }],
        };
        let value = serde_json::to_value(&body).unwrap();
        assert_eq!(value["listen_type"], "playing_now");
        assert!(value["payload"][0].get("listened_at").is_none());
        assert_eq!(value["payload"][0]["track_metadata"]["artist_name"], "M83");
        assert_eq!(
            value["payload"][0]["track_metadata"]["additional_info"]["media_player"],
            "Resonance"
        );
    }
}
