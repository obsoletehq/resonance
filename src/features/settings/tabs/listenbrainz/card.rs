//! Account card, token entry row, and offline queue banner for the ListenBrainz settings tab.

use gpui::{
    AnyElement, App, Entity, FontWeight, IntoElement, SharedString, div, prelude::*, px, rgb, svg,
};

use crate::{
    features::{
        listenbrainz::{self, client},
        settings::controls::matches_search,
    },
    i18n::{t, t_with},
    state::{Connectivity, ListenBrainzAuthState, ListenBrainzStore},
    theme::{ActiveTheme as _, radius, text},
    ui::{AccountCard, ConfirmPill, TextInput, account_card_action},
};

const ICON: &str = "icons/mingcute/listenbrainz-fill.svg";

const SEARCH_KEYS: [&str; 6] = [
    "settings.tabs.listenbrainz",
    "settings.listenbrainz.description",
    "settings.listenbrainz.connect",
    "settings.listenbrainz.disconnect",
    "settings.listenbrainz.signed_out_title",
    "settings.listenbrainz.open_in_browser",
];

fn format_count(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (idx, ch) in digits.chars().rev().enumerate() {
        if idx > 0 && idx % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out.chars().rev().collect()
}

fn primary_pill(
    id: &'static str,
    label: SharedString,
    disabled: bool,
    on_click: impl Fn(&mut App) + 'static,
    cx: &App,
) -> AnyElement {
    let colors = cx.colors();
    let hover = colors.text_primary;
    let base = account_card_action(div().id(id))
        .flex()
        .items_center()
        .bg(colors
            .text_primary
            .opacity(if disabled { 0.35 } else { 0.85 }))
        .text_color(colors.bg_primary);
    let el = if disabled {
        base.cursor_default()
    } else {
        base.hover(move |s| s.bg(hover))
            .on_click(move |_, _, cx| on_click(cx))
    };
    el.child(label).into_any_element()
}

fn secondary_pill(
    id: &'static str,
    label: SharedString,
    icon: Option<&'static str>,
    disabled: bool,
    on_click: impl Fn(&mut App) + 'static,
    cx: &App,
) -> AnyElement {
    let colors = cx.colors();
    let hover = colors.fill_hover;
    let fg = colors
        .text_primary
        .opacity(if disabled { 0.45 } else { 1.0 });
    let base = account_card_action(div().id(id))
        .flex()
        .items_center()
        .gap(px(6.))
        .bg(colors.fill)
        .text_color(fg);
    let el = if disabled {
        base.cursor_default()
    } else {
        base.hover(move |s| s.bg(hover))
            .on_click(move |_, _, cx| on_click(cx))
    };
    el.children(
        icon.map(|path| svg().path(path).size(px(13.)).text_color(fg)),
    )
    .child(label)
    .into_any_element()
}

fn profile_link_button(url: String, cx: &App) -> impl IntoElement {
    let colors = cx.colors();
    let (rest, hover, bg_hover) = (colors.text_tertiary, colors.text_primary, colors.fill_hover);
    div()
        .id("listenbrainz-open-profile")
        .group("listenbrainz-open-profile")
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(px(22.))
        .rounded_full()
        .cursor_pointer()
        .hover(move |s| s.bg(bg_hover))
        .on_click(move |_, _, cx| cx.open_url(&url))
        .child(
            svg()
                .path("icons/mingcute/external-link-line.svg")
                .size(px(13.))
                .text_color(rest)
                .group_hover("listenbrainz-open-profile", move |s| s.text_color(hover)),
        )
}

/// The ListenBrainz account card, plus token input panel when disconnected.
pub fn account_section(
    query: &str,
    token_input: &Entity<TextInput>,
    cx: &App,
) -> Option<AnyElement> {
    let store = ListenBrainzStore::global(cx).read(cx);
    let session = store.session().cloned();
    let auth_state = store.auth_state().clone();

    if let Some(session) = session {
        let subtitle = match session.listen_count {
            Some(count) => t_with(
                "settings.listenbrainz.listen_count",
                &[("count", &format_count(count))],
            ),
            None => t("settings.listenbrainz.connected"),
        };
        if !matches_search(query, &[&session.username, &subtitle], &SEARCH_KEYS) {
            return None;
        }
        let profile_url = client::profile_url(&session.username);
        let disconnect = ConfirmPill::new(
            "listenbrainz-disconnect",
            t("settings.listenbrainz.disconnect"),
            t("settings.listenbrainz.disconnect"),
            t("common.confirm"),
        )
        .on_confirm(|_, cx| listenbrainz::disconnect(cx));

        let card = AccountCard::new(ICON, session.username)
            .subtitle(subtitle)
            .title_accessory(profile_link_button(profile_url, cx))
            .action(disconnect);
        return Some(card.into_any_element());
    }

    let title = t("settings.listenbrainz.signed_out_title");
    let subtitle = t("settings.listenbrainz.signed_out_description");
    if !matches_search(query, &[&title, &subtitle], &SEARCH_KEYS) {
        return None;
    }

    let validating = auth_state == ListenBrainzAuthState::Validating;
    let error_msg = match auth_state {
        ListenBrainzAuthState::Error(msg) => Some(msg),
        _ => None,
    };
    let has_token = !token_input.read(cx).text().trim().is_empty();
    let input_for_click = token_input.clone();
    let connect_label = if validating {
        t("settings.listenbrainz.connecting")
    } else {
        t("settings.listenbrainz.connect")
    };

    let open_browser = secondary_pill(
        "listenbrainz-open-browser",
        t("settings.listenbrainz.open_in_browser"),
        Some("icons/mingcute/external-link-line.svg"),
        false,
        |cx| cx.open_url(client::TOKEN_SETTINGS_URL),
        cx,
    );

    let card = AccountCard::new(ICON, title)
        .subtitle(subtitle)
        .action(open_browser);

    let colors = cx.colors();
    let error_color = if cx.theme().is_dark {
        rgb(0xf87171)
    } else {
        rgb(0xdc2626)
    };

    let token_row = div()
        .flex()
        .flex_col()
        .gap(px(8.))
        .rounded(radius::ITEM)
        .bg(colors.fill)
        .p(px(12.))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(8.))
                .child(div().flex_1().min_w_0().child(token_input.clone()))
                .child(primary_pill(
                    "listenbrainz-connect",
                    connect_label,
                    validating || !has_token,
                    move |cx| {
                        let token = input_for_click.read(cx).text().to_owned();
                        listenbrainz::connect_with_token(token, cx);
                    },
                    cx,
                )),
        )
        .children(error_msg.map(|msg| {
            div()
                .text_size(text::CAPTION)
                .text_color(error_color)
                .child(msg)
        }));

    Some(
        div()
            .flex()
            .flex_col()
            .gap(px(10.))
            .child(card)
            .child(token_row)
            .into_any_element(),
    )
}

/// Compact banner shown beneath the account card when offline listens are queued.
pub fn queue_banner(query: &str, cx: &App) -> Option<AnyElement> {
    if !query.trim().is_empty() {
        return None;
    }
    let store = ListenBrainzStore::global(cx).read(cx);
    let count = store.queue_len();
    if count == 0 {
        return None;
    }
    let connected = store.is_connected();
    let syncing = store.is_syncing_queue();
    let online = Connectivity::global(cx).read(cx).is_online();
    let count_str = format_count(count as u64);
    let label = t_with("settings.listenbrainz.queue_pending", &[("count", &count_str)]);
    let colors = cx.colors();

    let button_label = if syncing {
        t("settings.listenbrainz.syncing")
    } else {
        t("settings.listenbrainz.sync_now")
    };

    Some(
        div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(12.))
            .rounded(radius::ITEM)
            .bg(colors.fill)
            .px(px(12.))
            .py(px(9.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .min_w_0()
                    .child(
                        svg()
                            .path("icons/mingcute/time-line.svg")
                            .size(px(15.))
                            .flex_none()
                            .text_color(colors.text_secondary),
                    )
                    .child(
                        div()
                            .truncate()
                            .text_size(text::CAPTION)
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(colors.text_secondary)
                            .child(label),
                    ),
            )
            .children(connected.then(|| {
                secondary_pill(
                    "listenbrainz-sync-now",
                    button_label,
                    None,
                    syncing || !online,
                    listenbrainz::flush_queue,
                    cx,
                )
            }))
            .into_any_element(),
    )
}
