//! Pure playback-to-listen state machine following ListenBrainz submission rules.

use std::time::{Duration, Instant};

use super::client::ListenTrack;
use crate::{models::Track, player::PlayerStatus, state::PendingListen};

/// Tracks must be longer than 30 seconds to qualify as a listen.
pub const MIN_LISTEN_DURATION_SECS: u64 = 30;
/// Listens qualify at 50% of duration or 4 minutes, whichever comes first.
pub const MAX_LISTEN_THRESHOLD_SECS: u64 = 240;
/// Rewinding near the start after a submitted listen begins a fresh play session (repeat-one).
const REPLAY_RESET_POS_MS: u64 = 5_000;

/// Actions produced by one tracker update.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TrackerActions {
    pub now_playing: Option<ListenTrack>,
    pub listen: Option<PendingListen>,
}

struct ActivePlay {
    track_id: String,
    info: ListenTrack,
    duration_secs: u64,
    started_at_unix: u64,
    accumulated: Duration,
    last_tick: Instant,
    was_playing: bool,
    last_position_ms: u64,
    now_playing_sent: bool,
    submitted: bool,
}

#[derive(Default)]
pub struct ListenTracker {
    active: Option<ActivePlay>,
}

/// Extracts artist, track, album, and duration metadata for ListenBrainz.
pub fn listen_track_from(track: &Track, known_duration_ms: u64) -> Option<ListenTrack> {
    let title = track.title.trim();
    if title.is_empty() {
        return None;
    }
    let artist = track.artists_line();
    let artist = artist.trim();
    if artist.is_empty() {
        return None;
    }
    let album = track
        .album
        .as_ref()
        .map(|album| album.title.trim())
        .filter(|name| !name.is_empty())
        .map(str::to_owned);
    let duration_ms = if known_duration_ms > 0 {
        known_duration_ms
    } else {
        track.duration_ms
    };
    Some(ListenTrack {
        artist: artist.to_owned(),
        track: title.to_owned(),
        album,
        duration_ms: (duration_ms >= 1_000).then_some(duration_ms),
    })
}

/// Required accumulated playback seconds before a track qualifies as a listen.
pub fn listen_threshold_secs(duration_secs: u64) -> Option<u64> {
    if duration_secs <= MIN_LISTEN_DURATION_SECS {
        return None;
    }
    Some((duration_secs / 2).min(MAX_LISTEN_THRESHOLD_SECS))
}

impl ListenTracker {
    pub fn reset(&mut self) {
        self.active = None;
    }

    pub fn update(
        &mut self,
        track: Option<(&Track, u64)>,
        status: PlayerStatus,
        position_ms: u64,
        now: Instant,
        now_unix: u64,
    ) -> TrackerActions {
        let mut actions = TrackerActions::default();

        let Some((track, duration_ms)) = track else {
            self.active = None;
            return actions;
        };
        let Some(info) = listen_track_from(track, duration_ms) else {
            self.active = None;
            return actions;
        };

        let is_replay = self.active.as_ref().is_some_and(|active| {
            active.track_id == track.id
                && active.submitted
                && status == PlayerStatus::Playing
                && position_ms <= REPLAY_RESET_POS_MS
                && active.last_position_ms > REPLAY_RESET_POS_MS * 2
        });

        let needs_new = self
            .active
            .as_ref()
            .is_none_or(|active| active.track_id != track.id || is_replay);

        if needs_new {
            let duration_secs = info.duration_ms.unwrap_or(0) / 1_000;
            self.active = Some(ActivePlay {
                track_id: track.id.clone(),
                info,
                duration_secs,
                started_at_unix: now_unix,
                accumulated: Duration::ZERO,
                last_tick: now,
                was_playing: status == PlayerStatus::Playing,
                last_position_ms: position_ms,
                now_playing_sent: false,
                submitted: false,
            });
        }

        let active = self.active.as_mut().expect("active play initialized");

        if active.duration_secs == 0 && duration_ms >= 1_000 {
            active.duration_secs = duration_ms / 1_000;
            active.info.duration_ms = Some(duration_ms);
        }

        if active.was_playing && status == PlayerStatus::Playing {
            let dt = now.saturating_duration_since(active.last_tick);
            if dt <= Duration::from_secs(10) {
                active.accumulated += dt;
            }
        }
        active.last_tick = now;
        active.was_playing = status == PlayerStatus::Playing;
        active.last_position_ms = position_ms;

        if status == PlayerStatus::Playing && !active.now_playing_sent {
            active.now_playing_sent = true;
            actions.now_playing = Some(active.info.clone());
        }

        if !active.submitted
            && let Some(threshold) = listen_threshold_secs(active.duration_secs)
            && active.accumulated.as_secs() >= threshold
        {
            active.submitted = true;
            actions.listen = Some(PendingListen {
                artist: active.info.artist.clone(),
                track: active.info.track.clone(),
                album: active.info.album.clone(),
                duration_ms: active.info.duration_ms,
                listened_at: active.started_at_unix,
            });
        }

        actions
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{AlbumRef, TrackArtist};

    fn make_track(id: &str, duration_ms: u64) -> Track {
        Track {
            id: id.into(),
            title: "Midnight City".into(),
            artists: vec![TrackArtist {
                id: Some("a1".into()),
                name: "M83".into(),
            }],
            duration_ms,
            album: Some(AlbumRef {
                id: "alb1".into(),
                title: "Hurry Up, We're Dreaming".into(),
            }),
            ..Default::default()
        }
    }

    #[test]
    fn skips_submitting_tracks_30_seconds_or_shorter() {
        let mut tracker = ListenTracker::default();
        let track = make_track("short", 30_000);
        let t0 = Instant::now();

        let first = tracker.update(Some((&track, 30_000)), PlayerStatus::Playing, 0, t0, 1000);
        assert!(first.now_playing.is_some());
        assert!(first.listen.is_none());

        for step in 1..=30 {
            let act = tracker.update(
                Some((&track, 30_000)),
                PlayerStatus::Playing,
                step * 1_000,
                t0 + Duration::from_secs(step),
                1000 + step,
            );
            assert!(act.listen.is_none());
        }
    }

    #[test]
    fn submits_at_half_duration_and_ignores_forward_seeks() {
        let mut tracker = ListenTracker::default();
        let track = make_track("t1", 200_000);
        let t0 = Instant::now();

        let a0 = tracker.update(Some((&track, 200_000)), PlayerStatus::Playing, 0, t0, 5000);
        assert_eq!(a0.now_playing.unwrap().artist, "M83");

        let a1 = tracker.update(
            Some((&track, 200_000)),
            PlayerStatus::Playing,
            180_000,
            t0 + Duration::from_secs(5),
            5005,
        );
        assert!(a1.listen.is_none());

        let mut submitted = None;
        for step in 2..=20 {
            let act = tracker.update(
                Some((&track, 200_000)),
                PlayerStatus::Playing,
                step * 5_000,
                t0 + Duration::from_secs(step * 5),
                5000 + step * 5,
            );
            if act.listen.is_some() {
                assert!(submitted.is_none(), "must only submit once per play");
                submitted = act.listen;
            }
        }
        let item = submitted.expect("listen triggered at 50%");
        assert_eq!(item.listened_at, 5000);
        assert_eq!(item.artist, "M83");
        assert_eq!(item.track, "Midnight City");
    }

    #[test]
    fn caps_threshold_at_four_minutes_for_long_tracks() {
        assert_eq!(listen_threshold_secs(30), None);
        assert_eq!(listen_threshold_secs(31), Some(15));
        assert_eq!(listen_threshold_secs(200), Some(100));
        assert_eq!(listen_threshold_secs(1200), Some(240));
    }

    #[test]
    fn pauses_do_not_accumulate_and_repeat_one_submits_again() {
        let mut tracker = ListenTracker::default();
        let track = make_track("t2", 40_000);
        let t0 = Instant::now();

        tracker.update(Some((&track, 40_000)), PlayerStatus::Playing, 0, t0, 100);
        tracker.update(
            Some((&track, 40_000)),
            PlayerStatus::Paused,
            5_000,
            t0 + Duration::from_secs(5),
            105,
        );
        let resumed = tracker.update(
            Some((&track, 40_000)),
            PlayerStatus::Playing,
            5_000,
            t0 + Duration::from_secs(65),
            165,
        );
        assert!(resumed.listen.is_none());

        let mut count = 0;
        for step in 1..=4 {
            let act = tracker.update(
                Some((&track, 40_000)),
                PlayerStatus::Playing,
                5_000 + step * 5_000,
                t0 + Duration::from_secs(65 + step * 5),
                165 + step * 5,
            );
            if act.listen.is_some() {
                count += 1;
            }
        }
        assert_eq!(count, 1);

        let replay = tracker.update(
            Some((&track, 40_000)),
            PlayerStatus::Playing,
            0,
            t0 + Duration::from_secs(90),
            190,
        );
        assert!(replay.now_playing.is_some());
        assert!(replay.listen.is_none());
    }
}
