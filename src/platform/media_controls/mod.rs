//! System media controls integration (macOS Now Playing, Windows SMTC, Linux MPRIS).

#[cfg(any(target_os = "windows", target_os = "linux"))]
mod desktop;
#[cfg(target_os = "macos")]
mod macos;

use std::time::Instant;

use gpui::App;

use crate::player::PlayerStatus;

/// A jump of the playback position beyond this is treated as a seek.
const SEEK_DRIFT_MS: u64 = 1_500;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum MediaCommand {
    Play,
    Pause,
    TogglePlayPause,
    Stop,
    Next,
    Previous,
    Seek(u64),
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct NowPlayingSnapshot {
    pub title: String,
    pub artist: String,
    pub album: Option<String>,
    pub cover_url: String,
    pub duration_ms: u64,
    pub position_ms: u64,
    pub status: PlayerStatus,
    pub playback_rate: f32,
}

#[derive(Clone, Debug)]
struct Sent {
    snapshot: Option<NowPlayingSnapshot>,
    at: Instant,
}

fn needs_update(before: &Sent, now: Option<&NowPlayingSnapshot>, at: Instant) -> bool {
    match (&before.snapshot, now) {
        (Some(old), Some(new)) => {
            let played = if old.status == PlayerStatus::Playing {
                let elapsed_ms = at.saturating_duration_since(before.at).as_secs_f64() * 1000.0;
                (elapsed_ms * f64::from(old.playback_rate.max(0.0))).round() as u64
            } else {
                0
            };
            let expected = old.position_ms.saturating_add(played);
            let same_metadata = old.title == new.title
                && old.artist == new.artist
                && old.album == new.album
                && old.cover_url == new.cover_url
                && old.duration_ms == new.duration_ms
                && old.status == new.status
                && (old.playback_rate - new.playback_rate).abs() < f32::EPSILON;
            !same_metadata || new.position_ms.abs_diff(expected) > SEEK_DRIFT_MS
        }
        (None, None) => false,
        _ => true,
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use std::time::{Duration, Instant};

    use futures::{StreamExt as _, channel::mpsc::unbounded};
    use gpui::{App, AppContext as _, Context, Entity, Global, Subscription, Task};

    use super::{MediaCommand, NowPlayingSnapshot, Sent, macos::MacMediaControls, needs_update};
    use crate::{player::Player, runtime, util::cover};

    const ARTWORK_SIZE: u32 = 512;
    const ARTWORK_TIMEOUT: Duration = Duration::from_secs(10);

    struct MediaControlsHandle(#[allow(dead_code)] Entity<MediaControls>);
    impl Global for MediaControlsHandle {}

    struct MediaControls {
        backend: MacMediaControls,
        client: reqwest::Client,
        sent: Sent,
        artwork: Option<(String, Vec<u8>)>,
        loading_cover: Option<String>,
        artwork_task: Option<Task<()>>,
        _commands: Task<()>,
        _subscriptions: [Subscription; 2],
    }

    impl MediaControls {
        fn new(cx: &mut Context<Self>) -> Self {
            let (tx, mut rx) = unbounded::<MediaCommand>();
            let backend = MacMediaControls::new(tx);
            let client = reqwest::Client::builder()
                .timeout(ARTWORK_TIMEOUT)
                .build()
                .unwrap_or_default();

            let commands = cx.spawn(async move |_this, cx| {
                while let Some(command) = rx.next().await {
                    let _ = cx.update(|cx| {
                        let player = Player::global(cx);
                        player.update(cx, |player, cx| match command {
                            MediaCommand::Play => player.resume(cx),
                            MediaCommand::Pause | MediaCommand::Stop => player.pause(cx),
                            MediaCommand::TogglePlayPause => player.toggle_play_pause(cx),
                            MediaCommand::Next => player.next(cx),
                            MediaCommand::Previous => player.previous(cx),
                            MediaCommand::Seek(ms) => player.seek(ms, cx),
                        });
                    });
                }
            });

            let subscriptions = [
                cx.observe(&Player::global(cx), |this, _, cx| this.sync(cx)),
                cx.on_app_quit(|this, _| {
                    this.backend.clear();
                    async {}
                }),
            ];

            let mut this = Self {
                backend,
                client,
                sent: Sent {
                    snapshot: None,
                    at: Instant::now(),
                },
                artwork: None,
                loading_cover: None,
                artwork_task: None,
                _commands: commands,
                _subscriptions: subscriptions,
            };
            this.sync(cx);
            this
        }

        fn snapshot(cx: &App) -> Option<NowPlayingSnapshot> {
            let player = Player::global(cx);
            let player = player.read(cx);
            let track = player.current_track()?;
            let state = player.state();
            let duration_ms = match state.duration_ms {
                0 => track.duration_ms,
                known => known,
            };
            Some(NowPlayingSnapshot {
                title: track.title.clone(),
                artist: track.artists_line(),
                album: track.album.as_ref().map(|album| album.title.clone()),
                cover_url: track.cover_url().to_owned(),
                duration_ms,
                position_ms: player.position_now(),
                status: state.status,
                playback_rate: state.playback_rate,
            })
        }

        fn sync(&mut self, cx: &mut Context<Self>) {
            let now_snapshot = Self::snapshot(cx);
            let at = Instant::now();
            if !needs_update(&self.sent, now_snapshot.as_ref(), at) {
                return;
            }
            if let Some(snap) = now_snapshot.as_ref() {
                self.ensure_artwork(&snap.cover_url, cx);
            } else {
                self.artwork = None;
                self.loading_cover = None;
                self.artwork_task = None;
            }
            let artwork = self
                .artwork
                .as_ref()
                .map(|(url, bytes)| (url.as_str(), bytes.as_slice()));
            self.backend.update(now_snapshot.as_ref(), artwork);
            self.sent = Sent {
                snapshot: now_snapshot,
                at,
            };
        }

        fn ensure_artwork(&mut self, cover_url: &str, cx: &mut Context<Self>) {
            if cover_url.is_empty() {
                self.artwork = None;
                self.loading_cover = None;
                self.artwork_task = None;
                return;
            }
            if self
                .artwork
                .as_ref()
                .is_some_and(|(cached_url, _)| cached_url == cover_url)
            {
                return;
            }
            if self.loading_cover.as_deref() == Some(cover_url) {
                return;
            }
            self.loading_cover = Some(cover_url.to_owned());
            let target_url = cover_url.to_owned();
            let client = self.client.clone();

            self.artwork_task = Some(cx.spawn(async move |this, cx| {
                let url_for_fetch = target_url.clone();
                let bytes = runtime::io(async move { fetch_artwork(&client, &url_for_fetch).await })
                    .await
                    .ok()
                    .flatten();
                let _ = this.update(cx, |this, cx| {
                    if this.loading_cover.as_deref() != Some(target_url.as_str()) {
                        return;
                    }
                    this.loading_cover = None;
                    let Some(bytes) = bytes else {
                        return;
                    };
                    let current = Self::snapshot(cx);
                    if current
                        .as_ref()
                        .is_none_or(|snap| snap.cover_url != target_url)
                    {
                        return;
                    }
                    this.artwork = Some((target_url, bytes));
                    let artwork = this
                        .artwork
                        .as_ref()
                        .map(|(url, bytes)| (url.as_str(), bytes.as_slice()));
                    this.backend.update(current.as_ref(), artwork);
                    this.sent = Sent {
                        snapshot: current,
                        at: Instant::now(),
                    };
                });
            }));
        }
    }

    async fn fetch_artwork(client: &reqwest::Client, raw_url: &str) -> Option<Vec<u8>> {
        if raw_url.starts_with("file://") {
            let path = url::Url::parse(raw_url).ok()?.to_file_path().ok()?;
            return tokio::fs::read(path).await.ok();
        }
        if raw_url.starts_with("http://") || raw_url.starts_with("https://") {
            let sized = cover::sized(raw_url, ARTWORK_SIZE);
            let response = client.get(sized).send().await.ok()?;
            if !response.status().is_success() {
                return None;
            }
            return response.bytes().await.ok().map(|b| b.to_vec());
        }
        None
    }

    pub fn init(cx: &mut App) {
        let entity = cx.new(MediaControls::new);
        cx.set_global(MediaControlsHandle(entity));
    }
}

#[cfg(target_os = "macos")]
pub fn init(cx: &mut App) {
    imp::init(cx);
}

#[cfg(any(target_os = "windows", target_os = "linux"))]
pub fn init(cx: &mut App) {
    desktop::init(cx);
}

#[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
pub fn init(_cx: &mut App) {}

#[cfg(any(target_os = "windows", target_os = "linux"))]
pub fn attach_window(window: &gpui::Window, cx: &mut App) {
    desktop::attach_window(window, cx);
}

#[cfg(not(any(target_os = "windows", target_os = "linux")))]
pub fn attach_window(_window: &gpui::Window, _cx: &mut App) {}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn sample(status: PlayerStatus, position_ms: u64) -> NowPlayingSnapshot {
        NowPlayingSnapshot {
            title: "Song".into(),
            artist: "Artist".into(),
            album: Some("Album".into()),
            cover_url: "https://example.com/cover.jpg".into(),
            duration_ms: 180_000,
            position_ms,
            status,
            playback_rate: 1.0,
        }
    }

    #[test]
    fn no_update_when_both_none() {
        let before = Sent {
            snapshot: None,
            at: Instant::now(),
        };
        assert!(!needs_update(&before, None, before.at));
    }

    #[test]
    fn updates_on_appear_clear_and_metadata_changes() {
        let start = Instant::now();
        let empty = Sent {
            snapshot: None,
            at: start,
        };
        let playing = sample(PlayerStatus::Playing, 10_000);
        assert!(needs_update(&empty, Some(&playing), start));

        let sent = Sent {
            snapshot: Some(playing.clone()),
            at: start,
        };
        assert!(needs_update(&sent, None, start));

        let mut paused = playing.clone();
        paused.status = PlayerStatus::Paused;
        assert!(needs_update(&sent, Some(&paused), start));

        let mut faster = playing.clone();
        faster.playback_rate = 1.25;
        assert!(needs_update(&sent, Some(&faster), start));

        let mut renamed = playing.clone();
        renamed.title = "Other Song".into();
        assert!(needs_update(&sent, Some(&renamed), start));

        let mut new_cover = playing;
        new_cover.cover_url = "https://example.com/other.jpg".into();
        assert!(needs_update(&sent, Some(&new_cover), start));
    }

    #[test]
    fn suppresses_normal_progression_and_detects_seeks() {
        let start = Instant::now();
        let playing = sample(PlayerStatus::Playing, 10_000);
        let sent = Sent {
            snapshot: Some(playing),
            at: start,
        };

        // Normal 1x progression after 2s is within SEEK_DRIFT_MS.
        let later = start + Duration::from_secs(2);
        let progressed = sample(PlayerStatus::Playing, 12_100);
        assert!(!needs_update(&sent, Some(&progressed), later));

        // Seek forward beyond drift triggers an update.
        let jumped_forward = sample(PlayerStatus::Playing, 15_000);
        assert!(needs_update(&sent, Some(&jumped_forward), later));

        // Seek backward beyond drift triggers an update.
        let jumped_back = sample(PlayerStatus::Playing, 8_000);
        assert!(needs_update(&sent, Some(&jumped_back), later));

        // Non-1.0 playback rate is accounted for when predicting elapsed position.
        let mut fast = sample(PlayerStatus::Playing, 10_000);
        fast.playback_rate = 2.0;
        let fast_sent = Sent {
            snapshot: Some(fast),
            at: start,
        };
        let mut fast_progressed = sample(PlayerStatus::Playing, 14_200);
        fast_progressed.playback_rate = 2.0;
        assert!(!needs_update(&fast_sent, Some(&fast_progressed), later));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_backend_update_and_clear() {
        let (tx, _rx) = futures::channel::mpsc::unbounded();
        let mut backend = macos::MacMediaControls::new(tx);
        let playing = sample(PlayerStatus::Playing, 5_000);
        backend.update(Some(&playing), None);
        let paused = sample(PlayerStatus::Paused, 5_000);
        backend.update(Some(&paused), None);
        backend.update(None, None);
        backend.clear();
        // Calling clear again must be a safe no-op.
        backend.clear();
    }
}
