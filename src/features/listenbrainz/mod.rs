//! ListenBrainz scrobbling, Now Playing, token validation, and offline queue sync.

pub mod client;
pub mod tracker;

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use gpui::{App, AppContext as _, Context, Entity, Global, Subscription, Task};

use self::{
    client::{ListenBrainzError, ListenTrack, MAX_LISTEN_BATCH},
    tracker::ListenTracker,
};
use crate::{
    i18n::{t, t_with},
    player::{Player, PlayerStatus},
    runtime,
    state::{Connectivity, ListenBrainzAuthState, ListenBrainzSession, ListenBrainzStore},
    ui::{ToastOptions, ToastVariant, show_toast},
};

const TICK_INTERVAL: Duration = Duration::from_secs(1);
const BACKOFF_SECS: [u64; 4] = [10, 30, 120, 300];

struct ListenBrainzHandle(Entity<ListenBrainzService>);
impl Global for ListenBrainzHandle {}

struct ListenBrainzService {
    tracker: ListenTracker,
    tick_task: Option<Task<()>>,
    connect_task: Option<Task<()>>,
    flush_task: Option<Task<()>>,
    retry_task: Option<Task<()>>,
    backoff_step: usize,
    was_online: bool,
    was_active: bool,
    _subscriptions: [Subscription; 3],
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

impl ListenBrainzService {
    fn new(cx: &mut Context<Self>) -> Self {
        let was_online = Connectivity::global(cx).read(cx).is_online();
        let subscriptions = [
            cx.observe(&Player::global(cx), |this, _, cx| this.on_player_event(cx)),
            cx.observe(&ListenBrainzStore::global(cx), |this, _, cx| {
                this.on_store_event(cx)
            }),
            cx.observe(&Connectivity::global(cx), |this, _, cx| {
                let online = Connectivity::global(cx).read(cx).is_online();
                let reconnected = !this.was_online && online;
                this.was_online = online;
                if reconnected {
                    this.backoff_step = 0;
                    this.retry_task = None;
                    this.schedule_flush(cx);
                }
            }),
        ];
        let was_active = {
            let store = ListenBrainzStore::global(cx).read(cx);
            store.is_connected() && store.settings().enabled
        };
        let mut this = Self {
            tracker: ListenTracker::default(),
            tick_task: None,
            connect_task: None,
            flush_task: None,
            retry_task: None,
            backoff_step: 0,
            was_online,
            was_active,
            _subscriptions: subscriptions,
        };
        if ListenBrainzStore::global(cx).read(cx).is_connected() && was_online {
            this.refresh_listen_count(cx);
            if was_active {
                this.schedule_flush(cx);
            }
        }
        this
    }

    fn on_store_event(&mut self, cx: &mut Context<Self>) {
        let (active, syncing) = {
            let store = ListenBrainzStore::global(cx).read(cx);
            (
                store.is_connected() && store.settings().enabled,
                store.is_syncing_queue(),
            )
        };
        let prev = self.was_active;
        self.was_active = active;

        if !active {
            self.tracker.reset();
            self.tick_task = None;
            self.flush_task = None;
            self.retry_task = None;
            if syncing {
                ListenBrainzStore::global(cx)
                    .update(cx, |store, cx| store.set_syncing_queue(false, cx));
            }
        } else if !prev {
            self.backoff_step = 0;
            self.schedule_flush(cx);
            self.on_player_event(cx);
        }
    }

    fn on_player_event(&mut self, cx: &mut Context<Self>) {
        let status = Player::global(cx).read(cx).state().status;
        if status == PlayerStatus::Playing && self.was_active {
            self.ensure_ticker(cx);
        } else {
            self.tick_task = None;
        }
        self.step_tracker(cx);
    }

    fn ensure_ticker(&mut self, cx: &mut Context<Self>) {
        if self.tick_task.is_some() {
            return;
        }
        self.tick_task = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(TICK_INTERVAL).await;
                let keep_running = this
                    .update(cx, |this, cx| {
                        this.step_tracker(cx);
                        this.was_active
                            && Player::global(cx).read(cx).state().status == PlayerStatus::Playing
                    })
                    .unwrap_or(false);
                if !keep_running {
                    let _ = this.update(cx, |this, _| this.tick_task = None);
                    break;
                }
            }
        }));
    }

    fn step_tracker(&mut self, cx: &mut Context<Self>) {
        let (user_token, settings) = {
            let store = ListenBrainzStore::global(cx).read(cx);
            let Some(session) = store.session() else {
                self.tracker.reset();
                return;
            };
            (session.user_token.clone(), store.settings().clone())
        };

        if !settings.enabled {
            self.tracker.reset();
            return;
        }

        let (track, duration_ms, status, position_ms) = {
            let player = Player::global(cx).read(cx);
            let state = player.state();
            let track = player.current_track().cloned();
            let duration_ms = match state.duration_ms {
                0 => track.as_ref().map_or(0, |t| t.duration_ms),
                known => known,
            };
            (track, duration_ms, state.status, player.position_now())
        };

        let actions = self.tracker.update(
            track.as_ref().map(|t| (t, duration_ms)),
            status,
            position_ms,
            Instant::now(),
            now_unix(),
        );

        if let Some(np) = actions.now_playing
            && settings.now_playing_enabled
            && Connectivity::global(cx).read(cx).is_online()
        {
            self.send_now_playing(user_token, np, cx);
        }

        if let Some(pending) = actions.listen
            && settings.scrobble_enabled
        {
            ListenBrainzStore::global(cx)
                .update(cx, |store, cx| store.enqueue_listen(pending, cx));
            self.backoff_step = 0;
            self.retry_task = None;
            self.schedule_flush(cx);
        }
    }

    fn send_now_playing(&self, token: String, track: ListenTrack, cx: &mut Context<Self>) {
        let sent_token = token.clone();
        cx.spawn(async move |this, cx| {
            let result =
                runtime::io(async move { client::submit_now_playing(&token, &track).await }).await;
            match result {
                Ok(Ok(())) => {}
                Ok(Err(ListenBrainzError::InvalidToken)) => {
                    let _ = this.update(cx, |this, cx| {
                        this.handle_invalid_token_if_current(&sent_token, cx);
                    });
                }
                Ok(Err(err)) => log::debug!("listenbrainz now playing: {err:?}"),
                Err(err) => log::debug!("listenbrainz now playing io: {err}"),
            }
        })
        .detach();
    }

    fn refresh_listen_count(&self, cx: &mut Context<Self>) {
        let Some(username) = ListenBrainzStore::global(cx)
            .read(cx)
            .session()
            .map(|s| s.username.clone())
        else {
            return;
        };
        let expected_user = username.clone();
        cx.spawn(async move |_, cx| {
            let result =
                runtime::io(async move { client::get_listen_count(&username).await }).await;
            if let Ok(Ok(count)) = result {
                cx.update(|cx| {
                    ListenBrainzStore::global(cx).update(cx, |store, cx| {
                        if store
                            .session()
                            .is_some_and(|s| s.username == expected_user)
                        {
                            store.update_listen_count(Some(count), cx);
                        }
                    });
                });
            }
        })
        .detach();
    }

    fn handle_invalid_token_if_current(&mut self, failed_token: &str, cx: &mut Context<Self>) {
        let still_current = ListenBrainzStore::global(cx)
            .read(cx)
            .session()
            .is_some_and(|s| s.user_token == failed_token);
        if !still_current {
            return;
        }
        self.tracker.reset();
        self.tick_task = None;
        self.flush_task = None;
        self.retry_task = None;
        ListenBrainzStore::global(cx).update(cx, |store, cx| store.clear_session(cx));
        show_toast(
            cx,
            t("settings.listenbrainz.toast_token_expired"),
            ToastVariant::Error,
            ToastOptions::default(),
        );
    }

    fn schedule_flush(&mut self, cx: &mut Context<Self>) {
        if self.flush_task.is_some() {
            return;
        }
        let (user_token, has_items) = {
            let store = ListenBrainzStore::global(cx).read(cx);
            let Some(session) = store.session() else {
                return;
            };
            if !store.settings().enabled {
                return;
            }
            (session.user_token.clone(), store.queue_len() > 0)
        };
        if !has_items || !Connectivity::global(cx).read(cx).is_online() {
            return;
        }

        ListenBrainzStore::global(cx).update(cx, |store, cx| store.set_syncing_queue(true, cx));

        self.flush_task = Some(cx.spawn(async move |this, cx| {
            let mut single_fallback = false;
            loop {
                let batch = cx.update(|cx| {
                    let store = ListenBrainzStore::global(cx).read(cx);
                    if !store.settings().enabled
                        || !store
                            .session()
                            .is_some_and(|s| s.user_token == user_token)
                    {
                        return Vec::new();
                    }
                    let limit = if single_fallback { 1 } else { MAX_LISTEN_BATCH };
                    let count = store.queue_len().min(limit);
                    store.queue()[..count].to_vec()
                });

                if batch.is_empty() {
                    break;
                }

                let batch_len = batch.len();
                let tok = user_token.clone();
                let outcome =
                    runtime::io(async move { client::submit_batch(&tok, &batch).await }).await;

                match outcome {
                    Ok(Ok(sent)) => {
                        let _ = this.update(cx, |this, cx| {
                            this.backoff_step = 0;
                            ListenBrainzStore::global(cx).update(cx, |store, cx| {
                                store.drop_front(sent, cx);
                                if store
                                    .session()
                                    .is_some_and(|s| s.user_token == user_token)
                                {
                                    store.bump_listen_count(sent as u64, cx);
                                }
                            });
                        });
                    }
                    Ok(Err(ListenBrainzError::InvalidToken)) => {
                        let _ = this.update(cx, |this, cx| {
                            this.handle_invalid_token_if_current(&user_token, cx);
                        });
                        return;
                    }
                    Ok(Err(err)) if err.is_retryable() => {
                        log::warn!("listenbrainz flush deferred: {err:?}");
                        let _ = this.update(cx, |this, cx| this.schedule_retry(cx));
                        break;
                    }
                    Ok(Err(err)) => {
                        if let Some(drop_count) = rejected_batch_action(batch_len) {
                            log::warn!(
                                "listenbrainz listen rejected, dropping {drop_count}: {err:?}"
                            );
                            cx.update(|cx| {
                                ListenBrainzStore::global(cx)
                                    .update(cx, |store, cx| store.drop_front(drop_count, cx));
                            });
                            single_fallback = false;
                        } else {
                            log::warn!(
                                "listenbrainz batch of {batch_len} rejected, retrying individually: {err:?}"
                            );
                            single_fallback = true;
                        }
                    }
                    Err(err) => {
                        log::warn!("listenbrainz flush io error: {err}");
                        let _ = this.update(cx, |this, cx| this.schedule_retry(cx));
                        break;
                    }
                }
            }

            let _ = this.update(cx, |this, cx| {
                this.flush_task = None;
                ListenBrainzStore::global(cx)
                    .update(cx, |store, cx| store.set_syncing_queue(false, cx));
            });
        }));
    }

    fn schedule_retry(&mut self, cx: &mut Context<Self>) {
        if self.retry_task.is_some() {
            return;
        }
        let secs = BACKOFF_SECS[self.backoff_step.min(BACKOFF_SECS.len() - 1)];
        self.backoff_step = (self.backoff_step + 1).min(BACKOFF_SECS.len() - 1);
        self.retry_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_secs(secs))
                .await;
            let _ = this.update(cx, |this, cx| {
                this.retry_task = None;
                this.schedule_flush(cx);
            });
        }));
    }

    fn connect_with_token(&mut self, raw_token: String, cx: &mut Context<Self>) {
        let token = raw_token.trim().to_owned();
        if token.is_empty() {
            ListenBrainzStore::global(cx).update(cx, |store, cx| {
                store.set_auth_state(
                    ListenBrainzAuthState::Error(t("settings.listenbrainz.error_empty_token")),
                    cx,
                );
            });
            return;
        }

        self.connect_task = None;
        ListenBrainzStore::global(cx).update(cx, |store, cx| {
            store.set_auth_state(ListenBrainzAuthState::Validating, cx)
        });

        self.connect_task = Some(cx.spawn(async move |this, cx| {
            let tok = token.clone();
            let validation = runtime::io(async move { client::validate_token(&tok).await }).await;
            match validation {
                Ok(Ok(username)) => {
                    let count_user = username.clone();
                    let listen_count =
                        runtime::io(async move { client::get_listen_count(&count_user).await.ok() })
                            .await
                            .ok()
                            .flatten();
                    let session = ListenBrainzSession {
                        username: username.clone(),
                        user_token: token,
                        listen_count,
                    };
                    let _ = this.update(cx, |this, cx| {
                        this.connect_task = None;
                        ListenBrainzStore::global(cx)
                            .update(cx, |store, cx| store.set_session(session, cx));
                        show_toast(
                            cx,
                            t_with(
                                "settings.listenbrainz.toast_connected",
                                &[("user", username.as_str())],
                            ),
                            ToastVariant::Success,
                            ToastOptions::default(),
                        );
                        this.schedule_flush(cx);
                    });
                }
                Ok(Err(ListenBrainzError::InvalidToken)) => {
                    let _ = this.update(cx, |this, cx| {
                        this.connect_task = None;
                        ListenBrainzStore::global(cx).update(cx, |store, cx| {
                            store.set_auth_state(
                                ListenBrainzAuthState::Error(t(
                                    "settings.listenbrainz.error_invalid_token",
                                )),
                                cx,
                            );
                        });
                    });
                }
                err => {
                    log::warn!("listenbrainz validate_token failed: {err:?}");
                    let _ = this.update(cx, |this, cx| {
                        this.connect_task = None;
                        ListenBrainzStore::global(cx).update(cx, |store, cx| {
                            store.set_auth_state(
                                ListenBrainzAuthState::Error(t(
                                    "settings.listenbrainz.error_connect",
                                )),
                                cx,
                            );
                        });
                    });
                }
            }
        }));
    }

    fn disconnect(&mut self, cx: &mut Context<Self>) {
        self.connect_task = None;
        self.flush_task = None;
        self.retry_task = None;
        self.tick_task = None;
        self.tracker.reset();
        ListenBrainzStore::global(cx).update(cx, |store, cx| store.clear_session(cx));
    }
}

pub fn init(cx: &mut App) {
    let service = cx.new(ListenBrainzService::new);
    cx.set_global(ListenBrainzHandle(service));
}

pub fn connect_with_token(token: String, cx: &mut App) {
    if let Some(handle) = cx.try_global::<ListenBrainzHandle>() {
        let entity = handle.0.clone();
        entity.update(cx, |service, cx| service.connect_with_token(token, cx));
    }
}

pub fn disconnect(cx: &mut App) {
    if let Some(handle) = cx.try_global::<ListenBrainzHandle>() {
        let entity = handle.0.clone();
        entity.update(cx, |service, cx| service.disconnect(cx));
    }
}

pub fn flush_queue(cx: &mut App) {
    if let Some(handle) = cx.try_global::<ListenBrainzHandle>() {
        let entity = handle.0.clone();
        entity.update(cx, |service, cx| {
            service.backoff_step = 0;
            service.retry_task = None;
            service.schedule_flush(cx);
        });
    }
}

/// Returns `Some(1)` to drop a single rejected listen, or `None` to fall back to individual
/// submissions when a multi-item batch is rejected so valid neighbors are preserved.
fn rejected_batch_action(batch_len: usize) -> Option<usize> {
    (batch_len <= 1).then_some(batch_len)
}

#[cfg(test)]
mod tests {
    use super::rejected_batch_action;

    #[test]
    fn multi_item_rejected_batch_falls_back_instead_of_dropping_all() {
        assert_eq!(rejected_batch_action(50), None);
        assert_eq!(rejected_batch_action(2), None);
        assert_eq!(rejected_batch_action(1), Some(1));
    }
}
