//! Connects the player to the stores: where files are, what is hidden, and which plays count
//! (`PlaybackHistoryRecorder` of `playerEngine.ts`, kept in the local history).

use std::{
    collections::HashMap,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

use futures::{StreamExt as _, channel::mpsc};
use gpui::{App, AppContext as _, Context, Entity, Global, Subscription, Task};
use parking_lot::RwLock;

use crate::{
    i18n::{t, t_with},
    innertube::{
        audio::to_video_id,
        tracking::{
            self, BeaconState, PlaybackBeaconState, PlaybackUrls, TrackingSession, WatchSegment,
        },
    },
    models::Track,
    player::{self, Player, PlayerEvent, PlayerStatus, audio::buffer::CacheSink},
    runtime,
    state::{
        CachedTracks, History, Library, LocalTracks, SavedTracks, YoutubeLibrary,
        YoutubeLibraryEvent, audio_cache::ProgressiveWriter,
    },
    ui::{ToastOptions, ToastVariant, show_toast},
};

type Paths = Arc<RwLock<HashMap<String, PathBuf>>>;

struct ProgressiveSink(ProgressiveWriter);

impl CacheSink for ProgressiveSink {
    fn write(&self, offset: u64, bytes: &[u8]) {
        self.0.write(offset, bytes);
    }

    fn finish(self: Box<Self>, ok: bool) {
        let ProgressiveSink(writer) = *self;
        writer.finish(ok);
    }
}

const TICK: Duration = Duration::from_millis(500);
/// A play counts from this much listening on, as in the original.
const COUNTED_AFTER: Duration = Duration::from_secs(3);
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(20);
const SEEK_JUMP_MS: u64 = 2_000;
const MAX_TRACKING_FAILURES: u8 = 2;

struct ActiveTracking {
    video_id: String,
    cpn: String,
    started_at: Instant,
    duration_secs: f64,
    urls: Option<PlaybackUrls>,
    playback_sent: bool,
    segment_start_ms: u64,
    last_pos_ms: u64,
    last_status: PlayerStatus,
    heartbeat_elapsed: Duration,
    consecutive_failures: u8,
    disabled: bool,
}

struct TickActions {
    playback: Option<(String, TrackingSession, BeaconState)>,
    watchtime: Option<(String, TrackingSession, WatchSegment)>,
}

impl ActiveTracking {
    fn new(video_id: String, duration_ms: u64) -> Self {
        Self {
            video_id,
            cpn: tracking::new_cpn(),
            started_at: Instant::now(),
            duration_secs: duration_ms as f64 / 1000.0,
            urls: None,
            playback_sent: false,
            segment_start_ms: 0,
            last_pos_ms: 0,
            last_status: PlayerStatus::Loading,
            heartbeat_elapsed: Duration::ZERO,
            consecutive_failures: 0,
            disabled: false,
        }
    }

    fn session(&self) -> Option<TrackingSession> {
        Some(TrackingSession {
            video_id: self.video_id.clone(),
            cpn: self.cpn.clone(),
            urls: self.urls.clone()?,
            duration_secs: self.duration_secs,
            format_itag: None,
        })
    }

    fn watch_segment(
        &self,
        start_ms: u64,
        end_ms: u64,
        volume: f32,
        state: PlaybackBeaconState,
        is_final: bool,
    ) -> Option<(TrackingSession, WatchSegment)> {
        if self.disabled || !self.playback_sent || end_ms <= start_ms {
            return None;
        }
        let session = self.session()?;
        let volume_percent = (volume.clamp(0.0, 1.0) * 100.0).round() as u8;
        Some((
            session,
            WatchSegment {
                start_secs: start_ms as f64 / 1000.0,
                end_secs: end_ms as f64 / 1000.0,
                position_secs: end_ms as f64 / 1000.0,
                real_time_secs: self.started_at.elapsed().as_secs_f64(),
                volume_percent,
                state,
                is_final,
            },
        ))
    }

    fn step(
        &mut self,
        status: PlayerStatus,
        pos_ms: u64,
        duration_ms: u64,
        heard: Duration,
        dt: Duration,
        rate: f32,
        volume: f32,
    ) -> TickActions {
        let mut actions = TickActions {
            playback: None,
            watchtime: None,
        };
        if duration_ms > 0 && self.duration_secs <= 0.0 {
            self.duration_secs = duration_ms as f64 / 1000.0;
        }
        if self.disabled {
            return actions;
        }

        let prev_status = self.last_status;
        let prev_pos_ms = self.last_pos_ms;

        if status == PlayerStatus::Playing {
            if prev_status == PlayerStatus::Paused || prev_status == PlayerStatus::Loading {
                self.segment_start_ms = pos_ms;
                self.heartbeat_elapsed = Duration::ZERO;
            } else if prev_status == PlayerStatus::Playing {
                let expected_ms = prev_pos_ms
                    .saturating_add((dt.as_millis() as f64 * f64::from(rate)) as u64);
                if pos_ms.abs_diff(expected_ms) > SEEK_JUMP_MS {
                    if let Some((session, segment)) = self.watch_segment(
                        self.segment_start_ms,
                        prev_pos_ms,
                        volume,
                        PlaybackBeaconState::Playing,
                        false,
                    ) {
                        actions.watchtime = Some((self.cpn.clone(), session, segment));
                    }
                    self.segment_start_ms = pos_ms;
                    self.heartbeat_elapsed = Duration::ZERO;
                }
            }

            self.last_pos_ms = pos_ms;
            self.last_status = status;

            if !self.playback_sent
                && heard >= COUNTED_AFTER
                && let Some(session) = self.session()
            {
                self.playback_sent = true;
                self.segment_start_ms = pos_ms;
                self.heartbeat_elapsed = Duration::ZERO;
                let beacon = BeaconState {
                    position_secs: pos_ms as f64 / 1000.0,
                    real_time_secs: self.started_at.elapsed().as_secs_f64(),
                    volume_percent: (volume.clamp(0.0, 1.0) * 100.0).round() as u8,
                    state: PlaybackBeaconState::Playing,
                };
                actions.playback = Some((self.cpn.clone(), session, beacon));
            } else if self.playback_sent && actions.watchtime.is_none() {
                self.heartbeat_elapsed += dt;
                if self.heartbeat_elapsed >= HEARTBEAT_INTERVAL {
                    self.heartbeat_elapsed = Duration::ZERO;
                    if let Some((session, segment)) = self.watch_segment(
                        self.segment_start_ms,
                        pos_ms,
                        volume,
                        PlaybackBeaconState::Playing,
                        false,
                    ) {
                        actions.watchtime = Some((self.cpn.clone(), session, segment));
                    }
                    self.segment_start_ms = pos_ms;
                }
            }
        } else if status == PlayerStatus::Paused || status == PlayerStatus::Loading {
            if prev_status == PlayerStatus::Playing
                && let Some((session, segment)) = self.watch_segment(
                    self.segment_start_ms,
                    prev_pos_ms,
                    volume,
                    PlaybackBeaconState::Paused,
                    false,
                )
            {
                actions.watchtime = Some((self.cpn.clone(), session, segment));
            }
            self.segment_start_ms = pos_ms;
            self.last_pos_ms = pos_ms;
            self.last_status = status;
            self.heartbeat_elapsed = Duration::ZERO;
        } else {
            self.last_status = status;
        }

        actions
    }

    fn note_failure(&mut self, error: &crate::innertube::Error) {
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        if tracking::is_unrecoverable(error) || self.consecutive_failures >= MAX_TRACKING_FAILURES {
            self.disabled = true;
        }
    }
}

fn spawn_watchtime(
    cx: &mut Context<Recorder>,
    cpn: String,
    session: TrackingSession,
    segment: WatchSegment,
) {
    cx.spawn(async move |this, cx| {
        let result = runtime::io(async move { tracking::send_watchtime(&session, segment).await }).await;
        match result {
            Ok(Ok(())) => {
                let _ = this.update(cx, |recorder, _| {
                    if let Some(active) = recorder.tracking.as_mut()
                        && active.cpn == cpn
                    {
                        active.consecutive_failures = 0;
                    }
                });
            }
            Ok(Err(error)) => {
                log::debug!("youtube watchtime beacon failed: {error}");
                let _ = this.update(cx, |recorder, _| {
                    if let Some(active) = recorder.tracking.as_mut()
                        && active.cpn == cpn
                    {
                        active.note_failure(&error);
                    }
                });
            }
            Err(error) => log::debug!("youtube watchtime runtime failed: {error}"),
        }
    })
    .detach();
}

/// How long the current track has been heard, until it is written to the history.
struct Recorder {
    track: Option<Track>,
    heard: Duration,
    tracking: Option<ActiveTracking>,
    tick: Option<Task<()>>,
    _observe: Subscription,
}

struct RecorderHandle(#[allow(dead_code)] Entity<Recorder>);
impl Global for RecorderHandle {}

impl Recorder {
    fn new(cx: &mut Context<Self>) -> Self {
        let observe = cx.observe(&Player::global(cx), |this, _, cx| {
            this.sync_timer(cx);
        });
        let mut this = Self {
            track: None,
            heard: Duration::ZERO,
            tracking: None,
            tick: None,
            _observe: observe,
        };
        this.sync_timer(cx);
        this
    }

    fn sync_timer(&mut self, cx: &mut Context<Self>) {
        let playing = Player::global(cx).read(cx).state().status == PlayerStatus::Playing;
        if playing && self.tick.is_none() {
            self.tick = Some(cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor().timer(TICK).await;
                    if this.update(cx, |this, cx| this.tick(cx)).is_err() {
                        break;
                    }
                }
            }));
        } else if !playing && self.tick.take().is_some() {
            self.tick(cx);
        }
    }

    fn start(&mut self, track: Track, cx: &mut Context<Self>) {
        // Flush any previous YouTube track with paused (more accurate than ended on a skip).
        let volume = Player::global(cx).read(cx).state().volume;
        self.flush_tracking(volume, PlaybackBeaconState::Paused, false, cx);

        self.track = (!track.is_local()).then_some(track.clone());
        self.heard = Duration::ZERO;

        if !track.is_local()
            && tracking::is_enabled()
            && let Some(video_id) = to_video_id(&track.id).map(str::to_owned)
        {
            let active = ActiveTracking::new(video_id.clone(), track.duration_ms);
            let cpn = active.cpn.clone();
            self.tracking = Some(active);
            cx.spawn(async move |this, cx| {
                let video_id_req = video_id.clone();
                let result = runtime::io(async move { tracking::fetch_urls(&video_id_req).await }).await;
                let _ = this.update(cx, |recorder, _| {
                    let Some(active) = recorder.tracking.as_mut() else {
                        return;
                    };
                    if active.cpn != cpn {
                        return;
                    }
                    match result {
                        Ok(Ok(Some(urls))) => {
                            active.urls = Some(urls);
                            active.consecutive_failures = 0;
                        }
                        Ok(Ok(None)) => active.disabled = true,
                        Ok(Err(error)) => {
                            log::debug!("youtube tracking fetch failed for {video_id}: {error}");
                            active.note_failure(&error);
                        }
                        Err(error) => {
                            log::debug!("youtube tracking fetch runtime failed: {error}");
                            active.disabled = true;
                        }
                    }
                });
            })
            .detach();
        }
    }

    fn flush_tracking(
        &mut self,
        volume: f32,
        state: PlaybackBeaconState,
        is_final: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(active) = self.tracking.take() else {
            return;
        };
        if let Some((session, segment)) = active.watch_segment(
            active.segment_start_ms,
            active.last_pos_ms,
            volume,
            state,
            is_final,
        ) {
            spawn_watchtime(cx, active.cpn, session, segment);
        }
    }

    fn tick(&mut self, cx: &mut Context<Self>) {
        let (status, pos_ms, duration_ms, volume, rate) = {
            let state = Player::global(cx).read(cx).state();
            (
                state.status,
                state.position_ms,
                state.duration_ms,
                state.volume,
                state.playback_rate.max(0.1),
            )
        };

        if self.track.is_some() && status == PlayerStatus::Playing {
            self.heard += TICK;
            if self.heard >= COUNTED_AFTER {
                self.record(cx);
            }
        }

        let actions = self
            .tracking
            .as_mut()
            .map(|active| active.step(status, pos_ms, duration_ms, self.heard, TICK, rate, volume));
        let Some(actions) = actions else {
            return;
        };

        if let Some((cpn, session, beacon)) = actions.playback {
            cx.spawn(async move |this, cx| {
                let result =
                    runtime::io(async move { tracking::send_playback(&session, beacon).await })
                        .await;
                match result {
                    Ok(Ok(())) => {
                        let _ = this.update(cx, |recorder, _| {
                            if let Some(active) = recorder.tracking.as_mut()
                                && active.cpn == cpn
                            {
                                active.consecutive_failures = 0;
                            }
                        });
                    }
                    Ok(Err(error)) => {
                        log::debug!("youtube playback beacon failed: {error}");
                        let _ = this.update(cx, |recorder, _| {
                            if let Some(active) = recorder.tracking.as_mut()
                                && active.cpn == cpn
                            {
                                active.note_failure(&error);
                            }
                        });
                    }
                    Err(error) => log::debug!("youtube playback runtime failed: {error}"),
                }
            })
            .detach();
        }
        if let Some((cpn, session, segment)) = actions.watchtime {
            spawn_watchtime(cx, cpn, session, segment);
        }
    }

    /// Writes the play once; a track that ended early counts too.
    fn record(&mut self, cx: &mut Context<Self>) {
        if let Some(track) = self.track.take() {
            History::global(cx).update(cx, |history, cx| history.record(track, cx));
        }
    }

    fn finish(&mut self, cx: &mut Context<Self>) {
        self.record(cx);
        let volume = Player::global(cx).read(cx).state().volume;
        self.flush_tracking(volume, PlaybackBeaconState::Ended, true, cx);
    }
}

/// Call once, after `state::init` and `Player::init`.
pub fn init(cx: &mut App) {
    connect_files(cx);
    connect_hidden(cx);
    connect_youtube_library(cx);

    let recorder = cx.new(Recorder::new);
    let player = Player::global(cx);
    let listener = recorder.clone();
    cx.subscribe(&player, move |_, event, cx| match event {
        PlayerEvent::TrackStarted(track) => {
            let track = track.clone();
            if CachedTracks::global(cx).read(cx).is_cached(&track.id) {
                CachedTracks::global(cx).update(cx, |cache, cx| cache.touch(&track.id, cx));
            }
            listener.update(cx, |recorder, cx| recorder.start(track, cx));
        }
        PlayerEvent::TrackFinished => listener.update(cx, |recorder, cx| recorder.finish(cx)),
        PlayerEvent::Error(_) => {}
    })
    .detach();
    cx.set_global(RecorderHandle(recorder));

    cx.observe(&player, |player, cx| {
        let state = player.read(cx).state();
        let busy = state.status == PlayerStatus::Loading;
        let playing = player.read(cx).current_track().map(|track| track.id.clone());
        SavedTracks::global(cx).update(cx, |saved, cx| {
            saved.set_player_busy(busy);
            saved.set_playing(playing, cx);
        });
    })
    .detach();
}

/// The resolvers run on any thread, so they read a copy of the paths that follows the stores.
fn connect_files(cx: &mut App) {
    let local: Paths = Arc::default();
    let refresh = {
        let paths = local.clone();
        move |store: &LocalTracks| {
            *paths.write() = store
                .records()
                .iter()
                .filter_map(|record| Some((record.id.clone(), store.path_for(&record.id)?)))
                .collect();
        }
    };
    let store = LocalTracks::global(cx);
    refresh(store.read(cx));
    cx.observe(&store, move |store, cx| refresh(store.read(cx))).detach();
    player::set_local_resolver(move |id| local.read().get(id).cloned());

    let cached: Paths = Arc::default();
    let refresh = {
        let paths = cached.clone();
        move |store: &CachedTracks| {
            *paths.write() = store
                .items()
                .iter()
                .filter_map(|item| Some((item.track.id.clone(), store.path_for(&item.track.id)?)))
                .collect();
        }
    };
    let store = CachedTracks::global(cx);
    refresh(store.read(cx));
    cx.observe(&store, move |store, cx| refresh(store.read(cx))).detach();

    let saved: Paths = Arc::default();
    let refresh = {
        let paths = saved.clone();
        move |store: &SavedTracks| {
            *paths.write() = store
                .tracks()
                .iter()
                .filter_map(|track| Some((track.id.clone(), store.path_for(&track.id)?)))
                .collect();
        }
    };
    let store = SavedTracks::global(cx);
    refresh(store.read(cx));
    cx.observe(&store, move |store, cx| refresh(store.read(cx))).detach();

    // a download is used before the cache
    player::set_cache_resolver(move |id| {
        saved.read().get(id).or(cached.read().get(id)).cloned()
    });

    let (sender, mut downloads) = mpsc::unbounded::<(Track, Vec<u8>)>();
    player::set_cache_writer(move |track, bytes| {
        if sender.unbounded_send((track, bytes)).is_err() {
            log::debug!("the audio cache is closed");
        }
    });
    cx.spawn(async move |cx| {
        while let Some((track, bytes)) = downloads.next().await {
            cx.update(|cx| {
                CachedTracks::global(cx).update(cx, |cache, cx| cache.store(track, bytes, cx));
            });
        }
    })
    .detach();

    let progressive = CachedTracks::global(cx).read(cx).progressive_cache();
    let (finished_sender, mut finished) = mpsc::unbounded::<()>();
    let starter = progressive.clone();
    let sender = finished_sender.clone();
    player::audio::buffer::set_progressive_cache(move |track, content_length, itag| {
        let cache = starter.clone();
        let sender = sender.clone();
        cache
            .begin(track.clone(), content_length, itag, move || {
                let _ = sender.unbounded_send(());
            })
            .map(|writer| Box::new(ProgressiveSink(writer)) as Box<dyn CacheSink>)
    });
    let reader = progressive.clone();
    let writer = progressive;
    player::audio::buffer::set_head_cache(
        move |video_id, itag| reader.head_bytes(video_id, itag),
        move |video_id, itag, bytes, total| writer.store_head_bytes(video_id, itag, bytes, total),
    );
    cx.spawn(async move |cx| {
        while finished.next().await.is_some() {
            cx.update(|cx| {
                CachedTracks::global(cx).update(cx, |cache, cx| cache.refresh(cx));
            });
        }
    })
    .detach();
}

fn connect_youtube_library(cx: &mut App) {
    let library = YoutubeLibrary::global(cx);
    cx.subscribe(&library, |_, event, cx| match event {
        YoutubeLibraryEvent::LikeConfirmed { liked } => {
            let (key, variant) = if *liked {
                ("common.added_to_favorites", ToastVariant::Checkmark)
            } else {
                ("common.removed_from_favorites", ToastVariant::Info)
            };
            show_toast(cx, t(key), variant, ToastOptions::default());
        }
        YoutubeLibraryEvent::LikeUnverified => {
            show_toast(
                cx,
                t("common.youtube_mutation_unverified"),
                ToastVariant::Error,
                ToastOptions::default(),
            );
        }
        YoutubeLibraryEvent::LikeFailed(error) => {
            let message = error.to_string();
            show_toast(
                cx,
                t_with("common.youtube_mutation_failed", &[("error", &message)]),
                ToastVariant::Error,
                ToastOptions::default(),
            );
        }
        YoutubeLibraryEvent::PlaylistTrackAdded { playlist_title } => {
            let title = playlist_title
                .clone()
                .unwrap_or_else(|| t("common.youtube_playlist").to_string());
            show_toast(
                cx,
                t("common.added_to_playlist"),
                ToastVariant::Checkmark,
                ToastOptions::default().description(title),
            );
        }
        YoutubeLibraryEvent::PlaylistTrackRemoved { playlist_title } => {
            let title = playlist_title
                .clone()
                .unwrap_or_else(|| t("common.youtube_playlist").to_string());
            show_toast(
                cx,
                t("common.removed_from_playlist"),
                ToastVariant::Info,
                ToastOptions::default().description(title),
            );
        }
        YoutubeLibraryEvent::PlaylistUnverified { .. } => {
            show_toast(
                cx,
                t("common.youtube_mutation_unverified"),
                ToastVariant::Error,
                ToastOptions::default(),
            );
        }
        YoutubeLibraryEvent::PlaylistFailed { error, .. } => {
            let message = error.to_string();
            show_toast(
                cx,
                t_with("common.youtube_mutation_failed", &[("error", &message)]),
                ToastVariant::Error,
                ToastOptions::default(),
            );
        }
    })
    .detach();
}

fn connect_hidden(cx: &mut App) {
    let hidden = Arc::new(RwLock::new(Vec::new()));
    let library = Library::global(cx);
    *hidden.write() = library.read(cx).hidden().to_vec();
    let copy = hidden.clone();
    cx.observe(&library, move |library, cx| {
        let items = library.read(cx).hidden().to_vec();
        if *copy.read() != items {
            *copy.write() = items;
            Player::global(cx).update(cx, |player, cx| player.drop_hidden(cx));
        }
    })
    .detach();
    player::set_hidden_filter(move |track| {
        crate::state::hidden_store::is_hidden_track(track, &hidden.read())
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::innertube::Error;

    fn active_with_urls() -> ActiveTracking {
        let mut active = ActiveTracking::new("dQw4w9WgXcQ".into(), 180_000);
        active.urls = Some(PlaybackUrls {
            playback_url: "https://s.youtube.com/api/stats/playback?ns=yt".into(),
            watchtime_url: "https://s.youtube.com/api/stats/watchtime?ns=yt".into(),
        });
        active.playback_sent = true;
        active
    }

    #[test]
    fn watch_segment_skips_zero_length_and_disabled_sessions() {
        let mut active = active_with_urls();
        assert!(
            active
                .watch_segment(5_000, 5_000, 0.8, PlaybackBeaconState::Playing, false)
                .is_none()
        );
        let (_, seg) = active
            .watch_segment(5_000, 25_000, 0.8, PlaybackBeaconState::Ended, true)
            .unwrap();
        assert_eq!(seg.start_secs, 5.0);
        assert_eq!(seg.end_secs, 25.0);
        assert!(seg.is_final);

        active.disabled = true;
        assert!(
            active
                .watch_segment(5_000, 25_000, 0.8, PlaybackBeaconState::Playing, false)
                .is_none()
        );
    }

    #[test]
    fn tracking_disables_immediately_on_auth_error_or_after_two_transient_failures() {
        let mut auth_fail = active_with_urls();
        auth_fail.note_failure(&Error::SignInRequired);
        assert!(auth_fail.disabled);

        let mut net_fail = active_with_urls();
        net_fail.note_failure(&Error::Network("offline".into()));
        assert!(!net_fail.disabled);
        net_fail.note_failure(&Error::Network("offline".into()));
        assert!(net_fail.disabled);
    }

    #[test]
    fn step_sends_playback_once_then_splits_on_seek_pause_rebuffer_and_heartbeat() {
        let mut active = ActiveTracking::new("dQw4w9WgXcQ".into(), 180_000);
        active.urls = Some(PlaybackUrls {
            playback_url: "https://s.youtube.com/api/stats/playback?ns=yt".into(),
            watchtime_url: "https://s.youtube.com/api/stats/watchtime?ns=yt".into(),
        });

        // Reaching COUNTED_AFTER triggers playback once and starts segment at current pos.
        let started = active.step(
            PlayerStatus::Playing,
            3_000,
            180_000,
            COUNTED_AFTER,
            TICK,
            1.0,
            0.8,
        );
        assert!(started.playback.is_some());
        assert!(started.watchtime.is_none());

        // Advance smoothly; at 20s elapsed, heartbeat flushes 3..23s.
        let mut pos_ms = 3_000;
        let mut heartbeat = None;
        for _ in 0..40 {
            pos_ms += 500;
            let actions = active.step(
                PlayerStatus::Playing,
                pos_ms,
                180_000,
                COUNTED_AFTER + TICK,
                TICK,
                1.0,
                0.8,
            );
            assert!(actions.playback.is_none());
            if actions.watchtime.is_some() {
                heartbeat = actions.watchtime;
            }
        }
        let (_, _, hb) = heartbeat.expect("heartbeat fires at 20s");
        assert_eq!((hb.start_secs, hb.end_secs), (3.0, 23.0));
        assert_eq!(hb.state, PlaybackBeaconState::Playing);
        assert!(!hb.is_final);

        // Seek jump splits segment at previous position and resets segment start to target.
        let seek_pos = 90_000;
        active.step(
            PlayerStatus::Playing,
            24_000,
            180_000,
            COUNTED_AFTER + TICK,
            Duration::from_secs(1),
            1.0,
            0.8,
        );
        let jumped = active.step(
            PlayerStatus::Playing,
            seek_pos,
            180_000,
            COUNTED_AFTER + TICK,
            TICK,
            1.0,
            0.8,
        );
        let (_, _, seg) = jumped.watchtime.expect("seek flushes previous segment");
        assert_eq!((seg.start_secs, seg.end_secs), (23.0, 24.0));
        assert_eq!(active.segment_start_ms, seek_pos);

        // Rebuffer (Playing -> Loading -> Playing) flushes accumulated time instead of dropping it.
        active.step(
            PlayerStatus::Playing,
            95_000,
            180_000,
            COUNTED_AFTER + TICK,
            Duration::from_secs(5),
            1.0,
            0.8,
        );
        let stalled = active.step(
            PlayerStatus::Loading,
            95_000,
            180_000,
            COUNTED_AFTER + TICK,
            TICK,
            1.0,
            0.8,
        );
        let (_, _, buf_seg) = stalled.watchtime.expect("loading flushes active segment");
        assert_eq!((buf_seg.start_secs, buf_seg.end_secs), (90.0, 95.0));
        assert_eq!(buf_seg.state, PlaybackBeaconState::Paused);
    }
}
