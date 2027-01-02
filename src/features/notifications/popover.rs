use std::collections::HashSet;

use gpui::{Context, IntoElement, Render, Subscription, Window, div};

use crate::{
    i18n,
    state::Notifications,
    ui::{self, ToastOptions, ToastVariant},
};

fn toast_id(id: &str) -> String {
    format!("notification:{id}")
}

pub struct NotificationsPopover {
    shown: HashSet<String>,
    _subscription: Subscription,
}

impl NotificationsPopover {
    pub fn new(_window: &mut Window, cx: &mut Context<Self>) -> Self {
        let store = Notifications::global(cx);
        let subscription = cx.observe(&store, |this, _, cx| this.sync(cx));
        let mut this = Self {
            shown: HashSet::new(),
            _subscription: subscription,
        };
        this.sync(cx);
        this
    }

    fn sync(&mut self, cx: &mut Context<Self>) {
        let ids: Vec<String> = Notifications::global(cx)
            .read(cx)
            .items()
            .iter()
            .map(|item| item.id.clone())
            .collect();
        self.shown.retain(|shown| {
            let current = ids.contains(shown);
            if !current {
                ui::dismiss(cx, &toast_id(shown));
            }
            current
        });
        for id in ids.into_iter().rev() {
            if !self.shown.insert(id.clone()) {
                continue;
            }
            let closed = id.clone();
            ui::show(
                cx,
                i18n::t("notifications.someone"),
                ToastVariant::Info,
                ToastOptions::default()
                    .id(toast_id(&id))
                    .persistent()
                    .on_dismiss(move |cx| {
                        Notifications::global(cx).update(cx, |store, cx| store.close(&closed, cx));
                    }),
            );
        }
    }
}

impl Render for NotificationsPopover {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
    }
}
