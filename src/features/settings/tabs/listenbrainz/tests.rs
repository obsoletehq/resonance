use std::time::Duration;

use gpui::AppContext as _;

use super::ListenBrainzTab;
use crate::{
    state::{ListenBrainzSession, ListenBrainzStore},
    theme::ThemeMode,
};

#[test]
#[ignore = "draws pictures"]
fn snapshot_settings_listenbrainz() {
    for (mode, name) in [
        (ThemeMode::Dark, "listenbrainz-dark"),
        (ThemeMode::Light, "listenbrainz-light"),
    ] {
        let mut shot = crate::snapshot::Snapshot::open(660., 560., mode, |window, cx| {
            ListenBrainzStore::global(cx).update(cx, |store, cx| store.clear_session(cx));
            cx.new(|cx| ListenBrainzTab::new(window, cx))
        });
        shot.settle(Duration::from_secs(1));
        shot.save(name);
        shot.update(|_, cx| {
            ListenBrainzStore::global(cx).update(cx, |store, cx| {
                store.set_session(
                    ListenBrainzSession {
                        username: "resonance_listener".into(),
                        user_token: "snapshot-token".into(),
                        listen_count: Some(12_480),
                    },
                    cx,
                );
            });
        });
        shot.settle(Duration::from_secs(1));
        shot.save(&format!("{name}-connected"));
    }
}
