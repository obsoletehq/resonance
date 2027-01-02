//! Settings tab for ListenBrainz scrobbling and Now Playing.

mod card;

use gpui::{Context, Entity, IntoElement, Render, Subscription, Window, div, prelude::*, px};

use self::card::{account_section, queue_banner};
use crate::{
    features::{
        listenbrainz,
        settings::controls::{SettingRow, SettingSection, search_query},
    },
    i18n::t,
    state::{Connectivity, ListenBrainzAuthState, ListenBrainzSettings, ListenBrainzStore},
    ui::{InputSize, TextInput, TextInputEvent, ToggleSwitch},
};

pub struct ListenBrainzTab {
    token_input: Entity<TextInput>,
    _subscriptions: [Subscription; 3],
}

impl ListenBrainzTab {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let token_input = cx.new(|cx| {
            TextInput::new(cx)
                .password()
                .input_size(InputSize::Sm)
                .placeholder(t("settings.listenbrainz.token_placeholder"))
        });

        let subscriptions = [
            cx.observe(&ListenBrainzStore::global(cx), |this, store, cx| {
                if store.read(cx).is_connected() && !this.token_input.read(cx).text().is_empty() {
                    this.token_input
                        .update(cx, |input, cx| input.set_text("", cx));
                }
                cx.notify();
            }),
            cx.observe(&Connectivity::global(cx), |_, _, cx| cx.notify()),
            cx.subscribe_in(&token_input, window, |this, input, event, _, cx| {
                match event {
                    TextInputEvent::Change(_) => {
                        if matches!(
                            ListenBrainzStore::global(cx).read(cx).auth_state(),
                            ListenBrainzAuthState::Error(_)
                        ) {
                            ListenBrainzStore::global(cx).update(cx, |store, cx| {
                                store.set_auth_state(ListenBrainzAuthState::Idle, cx)
                            });
                        }
                        cx.notify();
                    }
                    TextInputEvent::Submit => {
                        let token = input.read(cx).text().to_owned();
                        if !token.trim().is_empty()
                            && *ListenBrainzStore::global(cx).read(cx).auth_state()
                                != ListenBrainzAuthState::Validating
                        {
                            listenbrainz::connect_with_token(token, cx);
                        }
                        let _ = this;
                    }
                    _ => {}
                }
            }),
        ];
        Self {
            token_input,
            _subscriptions: subscriptions,
        }
    }
}

fn flag(
    id: &'static str,
    checked: bool,
    change: fn(&mut ListenBrainzSettings, bool),
) -> ToggleSwitch {
    ToggleSwitch::new(id, checked).on_change(move |on, _, cx| {
        ListenBrainzStore::global(cx).update(cx, |store, cx| {
            store.update_settings(|settings| change(settings, on), cx)
        })
    })
}

impl Render for ListenBrainzTab {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let store = ListenBrainzStore::global(cx).read(cx);
        let connected = store.is_connected();
        let settings = store.settings().clone();
        let active = connected && settings.enabled;
        let query = search_query();

        let toggle = |id: &'static str,
                      icon: &'static str,
                      title: &'static str,
                      description: &'static str,
                      checked: bool,
                      disabled: bool,
                      change: fn(&mut ListenBrainzSettings, bool)| {
            SettingRow::keyed(title, description)
                .icon(icon)
                .control(flag(id, checked, change).disabled(disabled))
        };

        let scrobbling = SettingSection::new()
            .label(t("settings.listenbrainz.section_scrobbling"))
            .row(toggle(
                "listenbrainz-enabled",
                "icons/mingcute/play-circle-fill.svg",
                "settings.listenbrainz.enable.title",
                "settings.listenbrainz.enable.description",
                settings.enabled,
                !connected,
                |s, on| s.enabled = on,
            ))
            .row(toggle(
                "listenbrainz-scrobble",
                "icons/mingcute/time-line.svg",
                "settings.listenbrainz.scrobble.title",
                "settings.listenbrainz.scrobble.description",
                settings.scrobble_enabled,
                !active,
                |s, on| s.scrobble_enabled = on,
            ))
            .row(toggle(
                "listenbrainz-now-playing",
                "icons/mingcute/music2-fill.svg",
                "settings.listenbrainz.now_playing.title",
                "settings.listenbrainz.now_playing.description",
                settings.now_playing_enabled,
                !active,
                |s, on| s.now_playing_enabled = on,
            ));

        let account = account_section(&query, &self.token_input, cx);
        let banner = queue_banner(&query, cx);
        let header = (account.is_some() || banner.is_some()).then(|| {
            div()
                .flex()
                .flex_col()
                .gap(px(10.))
                .children(account)
                .children(banner)
        });

        div()
            .flex()
            .flex_col()
            .w_full()
            .gap(px(28.))
            .children(header)
            .child(scrobbling)
    }
}

#[cfg(test)]
mod tests;
