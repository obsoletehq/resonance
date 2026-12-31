//! What a chosen result does (`handlePlayFromSearch`, `handleNavigateItem`, `openRelease.ts`).

use gpui::Context;

use super::{
    SearchPanel,
    model::{Hit, HitKind},
};
use crate::{
    features::collection::{ReleaseHint, open_release},
    player::Player,
    router::{CollectionKind, Preview, Route, navigate},
    state::{Modals, SearchHistory},
};

pub(super) fn close_search(cx: &mut gpui::App) {
    Modals::global(cx).update(cx, |modals, cx| modals.close_search(cx));
}

impl SearchPanel {
    fn remember(hit: &Hit, cx: &mut Context<Self>) {
        let item = hit.history_item();
        SearchHistory::global(cx).update(cx, |history, cx| history.add_item(item, cx));
    }

    /// The row itself: songs play, everything else opens.
    pub(super) fn activate(&mut self, hit: Hit, cx: &mut Context<Self>) {
        if hit.kind != HitKind::Track {
            self.open_hit(hit, cx);
            return;
        }
        Self::remember(&hit, cx);
        let track = hit.track;
        let context = format!("{} Radio", track.title);
        let cover = Some(track.cover_url().to_owned()).filter(|url| !url.is_empty());
        Player::global(cx).update(cx, |player, cx| {
            player.play_track(
                track.clone(),
                vec![track],
                Some(context.into()),
                cover.map(Into::into),
                cx,
            );
        });
    }

    /// Goes to the page of an artist, album or playlist.
    pub(super) fn open_hit(&mut self, hit: Hit, cx: &mut Context<Self>) {
        close_search(cx);
        let (kind, track) = (hit.kind, &hit.track);
        // a song's own page does not exist, and there are no profiles to open
        if matches!(kind, HitKind::Track | HitKind::Profile) {
            return;
        }
        Self::remember(&hit, cx);
        let id = track.id.clone();
        if kind == HitKind::Artist {
            navigate(Route::Artist { id: id.into() }, cx);
            return;
        }
        let subtitle = Some(track.artists_line()).filter(|line| !line.is_empty());
        let preview = Preview {
            title: Some(track.title.clone().into()),
            subtitle: subtitle.map(Into::into),
            cover_url: Some(track.cover_url().to_owned())
                .filter(|url| !url.is_empty())
                .map(Into::into),
        };
        if kind == HitKind::Playlist {
            let route = Route::Collection {
                kind: CollectionKind::Playlist,
                id: id.into(),
                preview,
            };
            navigate(route, cx);
            return;
        }
        // Detached lookup inside open_release so closing search cannot cancel navigation.
        open_release(id.into(), preview, ReleaseHint::default(), cx);
    }
}
