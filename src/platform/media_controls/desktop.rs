//! Windows (SMTC) and Linux (MPRIS over zbus) media controls via `souvlaki`.

use std::time::{Duration, Instant};

use futures::{
    StreamExt as _,
    channel::mpsc::{UnboundedSender, unbounded},
};
#[cfg(target_os = "windows")]
use gpui::Window;
use gpui::{App, AppContext as _, Context, Entity, Global, Subscription, Task};
use souvlaki::{
    MediaControlEvent, MediaControls, MediaMetadata, MediaPlayback, MediaPosition, PlatformConfig,
    SeekDirection,
};

use super::{NowPlayingSnapshot, Sent, needs_update};
use crate::player::{Player, PlayerStatus};

const DEFAULT_SEEK_STEP_MS: i64 = 10_000;

#[derive(Clone, Copy, Debug)]
enum DesktopCommand {
    Play,
    Pause,
    TogglePlayPause,
    Next,
    Previous,
    Seek(u64),
    SeekBy(i64),
    SetVolume(f32),
    Raise,
    Quit,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SentMetadata {
    title: String,
    artist: String,
    album: Option<String>,
    cover_url: String,
    duration_ms: u64,
}

impl From<&NowPlayingSnapshot> for SentMetadata {
    fn from(snap: &NowPlayingSnapshot) -> Self {
        Self {
            title: snap.title.clone(),
            artist: snap.artist.clone(),
            album: snap.album.clone(),
            cover_url: snap.cover_url.clone(),
            duration_ms: snap.duration_ms,
        }
    }
}

struct DesktopMediaControlsHandle(#[allow(dead_code)] Entity<DesktopMediaControls>);
impl Global for DesktopMediaControlsHandle {}

struct DesktopMediaControls {
    controls: MediaControls,
    sent: Sent,
    sent_metadata: Option<SentMetadata>,
    #[cfg(target_os = "linux")]
    sent_volume: Option<f32>,
    _commands: Task<()>,
    _subscriptions: [Subscription; 2],
}

fn cover_url_for_os(url: &str) -> Option<&str> {
    if url.is_empty() {
        return None;
    }
    #[cfg(target_os = "windows")]
    {
        // souvlaki strips "file://" literally, which yields invalid "/C:/..." paths on Windows
        // and aborts `set_metadata` before duration/display updates run.
        if url.starts_with("http://") || url.starts_with("https://") {
            Some(url)
        } else {
            None
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        Some(url)
    }
}

fn to_playback(snap: Option<&NowPlayingSnapshot>) -> MediaPlayback {
    let Some(snap) = snap else {
        return MediaPlayback::Stopped;
    };
    let progress = Some(MediaPosition(Duration::from_millis(snap.position_ms)));
    match snap.status {
        PlayerStatus::Playing | PlayerStatus::Loading => MediaPlayback::Playing { progress },
        PlayerStatus::Paused => MediaPlayback::Paused { progress },
        PlayerStatus::Idle | PlayerStatus::Error => MediaPlayback::Stopped,
    }
}

fn map_event(event: MediaControlEvent) -> Option<DesktopCommand> {
    match event {
        MediaControlEvent::Play => Some(DesktopCommand::Play),
        MediaControlEvent::Pause | MediaControlEvent::Stop => Some(DesktopCommand::Pause),
        MediaControlEvent::Toggle => Some(DesktopCommand::TogglePlayPause),
        MediaControlEvent::Next => Some(DesktopCommand::Next),
        MediaControlEvent::Previous => Some(DesktopCommand::Previous),
        MediaControlEvent::Seek(SeekDirection::Forward) => {
            Some(DesktopCommand::SeekBy(DEFAULT_SEEK_STEP_MS))
        }
        MediaControlEvent::Seek(SeekDirection::Backward) => {
            Some(DesktopCommand::SeekBy(-DEFAULT_SEEK_STEP_MS))
        }
        MediaControlEvent::SeekBy(SeekDirection::Forward, dur) => {
            Some(DesktopCommand::SeekBy(dur.as_millis() as i64))
        }
        MediaControlEvent::SeekBy(SeekDirection::Backward, dur) => {
            Some(DesktopCommand::SeekBy(-(dur.as_millis() as i64)))
        }
        MediaControlEvent::SetPosition(MediaPosition(pos)) => {
            Some(DesktopCommand::Seek(pos.as_millis() as u64))
        }
        MediaControlEvent::SetVolume(vol) => {
            if vol.is_finite() {
                Some(DesktopCommand::SetVolume(vol.clamp(0.0, 1.0) as f32))
            } else {
                None
            }
        }
        MediaControlEvent::Raise => Some(DesktopCommand::Raise),
        MediaControlEvent::Quit => Some(DesktopCommand::Quit),
        _ => None,
    }
}

fn start(hwnd: Option<*mut std::ffi::c_void>, cx: &mut App) {
    let config = PlatformConfig {
        dbus_name: "resonance",
        display_name: "Resonance",
        hwnd,
    };
    let mut controls = match MediaControls::new(config) {
        Ok(controls) => controls,
        Err(error) => {
            log::warn!("media controls init failed: {error}");
            return;
        }
    };
    let (tx, mut rx) = unbounded::<DesktopCommand>();
    let tx_clone: UnboundedSender<DesktopCommand> = tx;
    if let Err(error) = controls.attach(move |event| {
        if let Some(cmd) = map_event(event) {
            let _ = tx_clone.unbounded_send(cmd);
        }
    }) {
        log::warn!("media controls attach failed: {error}");
        return;
    }

    let entity = cx.new(|cx: &mut Context<DesktopMediaControls>| {
        let commands = cx.spawn(async move |_this, cx| {
            while let Some(command) = rx.next().await {
                let _ = cx.update(|cx| match command {
                    DesktopCommand::Raise => crate::app::show_main_window(cx),
                    DesktopCommand::Quit => cx.quit(),
                    command => {
                        let player = Player::global(cx);
                        player.update(cx, |player, cx| match command {
                            DesktopCommand::Play => player.resume(cx),
                            DesktopCommand::Pause => player.pause(cx),
                            DesktopCommand::TogglePlayPause => player.toggle_play_pause(cx),
                            DesktopCommand::Next => player.next(cx),
                            DesktopCommand::Previous => player.previous(cx),
                            DesktopCommand::Seek(ms) => player.seek(ms, cx),
                            DesktopCommand::SeekBy(delta_ms) => {
                                let target = if delta_ms >= 0 {
                                    player.position_now().saturating_add(delta_ms as u64)
                                } else {
                                    player
                                        .position_now()
                                        .saturating_sub(delta_ms.unsigned_abs())
                                };
                                player.seek(target, cx);
                            }
                            DesktopCommand::SetVolume(vol) => player.set_volume(vol, cx),
                            DesktopCommand::Raise | DesktopCommand::Quit => {}
                        });
                    }
                });
            }
        });

        let subscriptions = [
            cx.observe(&Player::global(cx), |this, _, cx| this.sync(cx)),
            cx.on_app_quit(|this, _| {
                let _ = this.controls.set_playback(MediaPlayback::Stopped);
                let _ = this.controls.detach();
                async {}
            }),
        ];

        let mut this = DesktopMediaControls {
            controls,
            sent: Sent {
                snapshot: None,
                at: Instant::now(),
            },
            sent_metadata: None,
            #[cfg(target_os = "linux")]
            sent_volume: None,
            _commands: commands,
            _subscriptions: subscriptions,
        };
        this.sync(cx);
        this
    });
    cx.set_global(DesktopMediaControlsHandle(entity));
}

impl DesktopMediaControls {
    fn snapshot(cx: &App) -> (Option<NowPlayingSnapshot>, f32) {
        let player = Player::global(cx);
        let player = player.read(cx);
        let volume = player.state().volume;
        let Some(track) = player.current_track() else {
            return (None, volume);
        };
        let state = player.state();
        let duration_ms = match state.duration_ms {
            0 => track.duration_ms,
            known => known,
        };
        let snapshot = NowPlayingSnapshot {
            title: track.title.clone(),
            artist: track.artists_line(),
            album: track.album.as_ref().map(|album| album.title.clone()),
            cover_url: track.cover_url().to_owned(),
            duration_ms,
            position_ms: player.position_now(),
            status: state.status,
            playback_rate: state.playback_rate,
        };
        (Some(snapshot), volume)
    }

    fn sync(&mut self, cx: &mut Context<Self>) {
        let (now_snapshot, volume) = Self::snapshot(cx);

        #[cfg(target_os = "linux")]
        if self
            .sent_volume
            .is_none_or(|prev| (prev - volume).abs() > 0.005)
        {
            if let Err(error) = self.controls.set_volume(f64::from(volume.clamp(0.0, 1.0))) {
                log::debug!("media controls set_volume: {error}");
            }
            self.sent_volume = Some(volume);
        }
        #[cfg(not(target_os = "linux"))]
        let _ = volume;

        let at = Instant::now();
        if !needs_update(&self.sent, now_snapshot.as_ref(), at) {
            return;
        }

        let next_meta = now_snapshot.as_ref().map(SentMetadata::from);
        if next_meta != self.sent_metadata {
            if let Some(snap) = now_snapshot.as_ref() {
                let metadata = MediaMetadata {
                    title: Some(snap.title.as_str()),
                    artist: Some(snap.artist.as_str()),
                    album: Some(snap.album.as_deref().unwrap_or("")),
                    cover_url: cover_url_for_os(&snap.cover_url),
                    duration: (snap.duration_ms > 0)
                        .then(|| Duration::from_millis(snap.duration_ms)),
                };
                if let Err(error) = self.controls.set_metadata(metadata) {
                    log::debug!("media controls set_metadata: {error}");
                }
            }
            self.sent_metadata = next_meta;
        }

        if let Err(error) = self
            .controls
            .set_playback(to_playback(now_snapshot.as_ref()))
        {
            log::debug!("media controls set_playback: {error}");
        }

        self.sent = Sent {
            snapshot: now_snapshot,
            at,
        };
    }
}

#[cfg(target_os = "linux")]
pub(super) fn init(cx: &mut App) {
    if std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_none() {
        log::debug!("media controls skipped: DBUS_SESSION_BUS_ADDRESS is not set");
        return;
    }
    start(None, cx);
}

#[cfg(not(target_os = "linux"))]
pub(super) fn init(_cx: &mut App) {}

#[cfg(target_os = "windows")]
pub(super) fn attach_window(window: &Window, cx: &mut App) {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};

    // Use qualified syntax because `gpui::Window` has an inherent `window_handle()` method
    // that returns `AnyWindowHandle` and shadows the `HasWindowHandle` trait method.
    let Ok(handle) = HasWindowHandle::window_handle(window) else {
        log::warn!("media controls skipped: window has no native handle");
        return;
    };
    let RawWindowHandle::Win32(win32) = handle.as_raw() else {
        log::warn!("media controls skipped: expected Win32 window handle");
        return;
    };
    start(Some(win32.hwnd.get() as *mut std::ffi::c_void), cx);
}

#[cfg(not(target_os = "windows"))]
pub(super) fn attach_window(_window: &gpui::Window, _cx: &mut App) {}
