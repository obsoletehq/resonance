//! Persistent settings, session token, and offline listen queue for ListenBrainz.

use std::{fmt, path::PathBuf};

use gpui::SharedString;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::{Notify, field, stored_map};
use crate::storage;

const SETTINGS_KEY: &str = "resonance_listenbrainz_settings_v1";
const SESSION_FILE: &str = "listenbrainz-session.json";
const QUEUE_KEY: &str = "resonance_listenbrainz_queue_v1";

/// Maximum offline listens retained on disk; oldest entries drop first if exceeded.
pub const MAX_QUEUED_LISTENS: usize = 500;

fn session_path() -> PathBuf {
    storage::data_dir().join(SESSION_FILE)
}

/// User-configurable ListenBrainz toggles.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListenBrainzSettings {
    pub enabled: bool,
    pub scrobble_enabled: bool,
    pub now_playing_enabled: bool,
}

impl Default for ListenBrainzSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            scrobble_enabled: true,
            now_playing_enabled: true,
        }
    }
}

impl ListenBrainzSettings {
    fn from_stored(saved: &Map<String, Value>) -> Self {
        let flag = |name, default| field(saved, name).unwrap_or(default);
        Self {
            enabled: flag("enabled", true),
            scrobble_enabled: flag("scrobbleEnabled", true),
            now_playing_enabled: flag("nowPlayingEnabled", true),
        }
    }
}

/// Authenticated ListenBrainz account stored privately on disk.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListenBrainzSession {
    pub username: String,
    pub user_token: String,
    pub listen_count: Option<u64>,
}

impl fmt::Debug for ListenBrainzSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ListenBrainzSession")
            .field("username", &self.username)
            .field("user_token", &"<redacted>")
            .field("listen_count", &self.listen_count)
            .finish()
    }
}

/// One listen waiting to be submitted to ListenBrainz.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingListen {
    pub artist: String,
    pub track: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub album: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    pub listened_at: u64,
}

/// Transient connection state shown in the ListenBrainz settings tab.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum ListenBrainzAuthState {
    #[default]
    Idle,
    Validating,
    Error(SharedString),
}

/// Global store for ListenBrainz settings, session, offline queue, and connection status.
pub struct ListenBrainzStore {
    settings: ListenBrainzSettings,
    session: Option<ListenBrainzSession>,
    queue: Vec<PendingListen>,
    auth_state: ListenBrainzAuthState,
    syncing_queue: bool,
}

global_store!(ListenBrainzStore);

impl ListenBrainzStore {
    pub(super) fn load() -> Self {
        let settings = ListenBrainzSettings::from_stored(&stored_map(SETTINGS_KEY));
        let session = storage::read_private::<ListenBrainzSession>(&session_path())
            .filter(|s| !s.username.trim().is_empty() && !s.user_token.trim().is_empty());
        let mut queue: Vec<PendingListen> = storage::load(QUEUE_KEY).unwrap_or_default();
        queue.retain(|item| !item.artist.trim().is_empty() && !item.track.trim().is_empty());
        trim_queue(&mut queue);
        Self {
            settings,
            session,
            queue,
            auth_state: ListenBrainzAuthState::Idle,
            syncing_queue: false,
        }
    }

    pub fn settings(&self) -> &ListenBrainzSettings {
        &self.settings
    }

    pub fn session(&self) -> Option<&ListenBrainzSession> {
        self.session.as_ref()
    }

    pub fn is_connected(&self) -> bool {
        self.session.is_some()
    }

    pub fn auth_state(&self) -> &ListenBrainzAuthState {
        &self.auth_state
    }

    pub fn queue(&self) -> &[PendingListen] {
        &self.queue
    }

    pub fn queue_len(&self) -> usize {
        self.queue.len()
    }

    pub fn is_syncing_queue(&self) -> bool {
        self.syncing_queue
    }

    pub fn update_settings(
        &mut self,
        change: impl FnOnce(&mut ListenBrainzSettings),
        cx: &mut impl Notify,
    ) {
        change(&mut self.settings);
        storage::save(SETTINGS_KEY, &self.settings);
        cx.changed();
    }

    pub fn set_auth_state(&mut self, state: ListenBrainzAuthState, cx: &mut impl Notify) {
        if self.auth_state != state {
            self.auth_state = state;
            cx.changed();
        }
    }

    pub fn set_session(&mut self, session: ListenBrainzSession, cx: &mut impl Notify) {
        self.session = Some(session.clone());
        self.auth_state = ListenBrainzAuthState::Idle;
        if let Err(error) = storage::write_private(&session_path(), &session) {
            log::warn!("listenbrainz session save: {error}");
        }
        cx.changed();
    }

    pub fn update_listen_count(&mut self, count: Option<u64>, cx: &mut impl Notify) {
        let Some(session) = self.session.as_mut() else {
            return;
        };
        if count.is_some() && session.listen_count != count {
            session.listen_count = count;
            if let Err(error) = storage::write_private(&session_path(), session) {
                log::warn!("listenbrainz count save: {error}");
            }
            cx.changed();
        }
    }

    pub fn bump_listen_count(&mut self, delta: u64, cx: &mut impl Notify) {
        if delta == 0 {
            return;
        }
        let Some(session) = self.session.as_mut() else {
            return;
        };
        if let Some(count) = session.listen_count.as_mut() {
            *count = count.saturating_add(delta);
            if let Err(error) = storage::write_private(&session_path(), session) {
                log::warn!("listenbrainz count save: {error}");
            }
            cx.changed();
        }
    }

    pub fn clear_session(&mut self, cx: &mut impl Notify) {
        let had_session = self.session.take().is_some();
        let had_auth = self.auth_state != ListenBrainzAuthState::Idle;
        self.auth_state = ListenBrainzAuthState::Idle;
        self.syncing_queue = false;
        let _ = storage::remove_private(&session_path());
        if had_session || had_auth {
            cx.changed();
        }
    }

    pub fn enqueue_listen(&mut self, item: PendingListen, cx: &mut impl Notify) {
        if item.artist.trim().is_empty() || item.track.trim().is_empty() {
            return;
        }
        self.queue.push(item);
        trim_queue(&mut self.queue);
        storage::save(QUEUE_KEY, &self.queue);
        cx.changed();
    }

    pub fn drop_front(&mut self, count: usize, cx: &mut impl Notify) {
        let drop_n = count.min(self.queue.len());
        if drop_n == 0 {
            return;
        }
        self.queue.drain(..drop_n);
        if self.queue.is_empty() {
            storage::remove(QUEUE_KEY);
        } else {
            storage::save(QUEUE_KEY, &self.queue);
        }
        cx.changed();
    }

    pub fn set_syncing_queue(&mut self, syncing: bool, cx: &mut impl Notify) {
        if self.syncing_queue != syncing {
            self.syncing_queue = syncing;
            cx.changed();
        }
    }
}

fn trim_queue(queue: &mut Vec<PendingListen>) {
    if queue.len() > MAX_QUEUED_LISTENS {
        let excess = queue.len() - MAX_QUEUED_LISTENS;
        queue.drain(..excess);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(idx: u64) -> PendingListen {
        PendingListen {
            artist: format!("Artist {idx}"),
            track: format!("Track {idx}"),
            album: Some("Album".into()),
            duration_ms: Some(210_000),
            listened_at: 1_700_000_000 + idx,
        }
    }

    #[test]
    fn repairs_bad_settings_fields_independently() {
        let saved = serde_json::json!({
            "enabled": "yes",
            "scrobbleEnabled": false,
            "nowPlayingEnabled": 123
        });
        let settings = ListenBrainzSettings::from_stored(saved.as_object().unwrap());
        assert!(settings.enabled);
        assert!(!settings.scrobble_enabled);
        assert!(settings.now_playing_enabled);
    }

    #[test]
    fn redacts_user_token_in_debug() {
        let session = ListenBrainzSession {
            username: "alice".into(),
            user_token: "super-secret-lb-token".into(),
            listen_count: Some(42),
        };
        let formatted = format!("{session:?}");
        assert!(formatted.contains("alice"));
        assert!(!formatted.contains("super-secret-lb-token"));
    }

    #[test]
    fn caps_offline_queue_keeping_newest_entries() {
        let mut queue: Vec<PendingListen> = (0..(MAX_QUEUED_LISTENS as u64 + 5))
            .map(sample)
            .collect();
        trim_queue(&mut queue);
        assert_eq!(queue.len(), MAX_QUEUED_LISTENS);
        assert_eq!(queue.first().unwrap().track, "Track 5");
        assert_eq!(
            queue.last().unwrap().track,
            format!("Track {}", MAX_QUEUED_LISTENS + 4)
        );
    }
}
