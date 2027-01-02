//! Another text for a track: found by hand, from a file or recognized. Port of the picker of
//! `Lyrics.tsx`.

use std::{path::PathBuf, time::Duration};

use gpui::{
    AnyElement, AppContext as _, Context, Entity, FontWeight, InteractiveElement as _, IntoElement,
    ParentElement as _, PathPromptOptions, Render, SharedString, StatefulInteractiveElement as _,
    Styled as _, Subscription, Task, Window, div, prelude::FluentBuilder as _, px, svg,
};

use super::{recognition::Recognition, recognition_panel, store::LyricsState};
use crate::{
    i18n::t,
    lyrics::{self, SearchCandidate, lrc, matching::strip_noise},
    models::{Lyrics, Track},
    state::{
        Modal, Modals,
        chosen_lyrics::{ChosenLyrics, Origin},
    },
    theme::{self, ActiveTheme as _, radius},
    ui::{
        Dialog, DialogActions, DialogButton, DialogHeader, InputSize, Spinner, TextInput,
        TextInputEvent, ToastOptions, ToastVariant, show_toast,
    },
    util::format,
};

const TYPING_PAUSE: Duration = Duration::from_millis(280);
/// A text of this length or closer is probably of this very recording.
const SAME_LENGTH_MS: u64 = 4_000;
const LARGEST_FILE: u64 = 1 << 20;

fn merge_candidates(items: &mut Vec<SearchCandidate>, incoming: Vec<SearchCandidate>) {
    for candidate in incoming {
        if let Some(existing) = items.iter_mut().find(|c| c.provider == candidate.provider) {
            *existing = candidate;
        } else {
            items.push(candidate);
        }
    }
    items.sort_by_key(|item| {
        (
            !item.lyrics.has_words(),
            !item.lyrics.synced,
            item.provider_rank,
        )
    });
}

enum Results {
    Searching(Vec<SearchCandidate>),
    Found(Vec<SearchCandidate>),
    Failed,
}

/// Shows while `Modals.open` is `Modal::LyricsSearch`.
pub struct LyricsSearchDialog {
    track: Option<Track>,
    initial_query: String,
    query: Entity<TextInput>,
    results: Results,
    search: Option<Task<()>>,
    picking: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl LyricsSearchDialog {
    pub fn new(_window: &mut Window, cx: &mut Context<Self>) -> Self {
        let query = cx.new(|cx| {
            TextInput::new(cx)
                .placeholder(t("lyrics_search.placeholder"))
                .input_size(InputSize::Sm)
                .prefix(|_, cx| {
                    svg()
                        .path("icons/mingcute/search2-line.svg")
                        .size(px(16.))
                        .flex_none()
                        .text_color(cx.colors().text_secondary)
                        .into_any_element()
                })
        });
        let state = LyricsState::global(cx);
        let recognition = Recognition::global(cx);
        let subscriptions = vec![
            cx.observe(&Modals::global(cx), |this: &mut Self, _, cx| this.sync(cx)),
            cx.observe(&state, |_, _, cx| cx.notify()),
            cx.observe(&recognition, |_, _, cx| cx.notify()),
            cx.subscribe(&query, |this, _, event, cx| match event {
                TextInputEvent::Change(_) => this.search(TYPING_PAUSE, cx),
                TextInputEvent::Submit => this.search(Duration::ZERO, cx),
                _ => {}
            }),
        ];
        let mut dialog = Self {
            track: None,
            initial_query: String::new(),
            query,
            results: Results::Searching(Vec::new()),
            search: None,
            picking: None,
            _subscriptions: subscriptions,
        };
        dialog.sync(cx);
        dialog
    }

    fn sync(&mut self, cx: &mut Context<Self>) {
        let track = match &Modals::global(cx).read(cx).open {
            Some(Modal::LyricsSearch(track)) => Some(track.clone()),
            _ => None,
        };
        if track == self.track {
            return;
        }
        self.search = None;
        self.picking = None;
        if let Some(track) = &track {
            let title = strip_noise(&track.title);
            let query = match track.artists_line() {
                artists if artists.is_empty() => title,
                artists => format!("{artists} - {title}"),
            };
            self.initial_query = query.clone();
            self.query.update(cx, |input, cx| input.set_text(query, cx));
        } else {
            self.initial_query.clear();
        }
        self.track = track;
        if self.track.is_some() {
            self.search(Duration::ZERO, cx);
        }
        cx.notify();
    }

    fn search(&mut self, pause: Duration, cx: &mut Context<Self>) {
        let query = self.query.read(cx).text().trim().to_owned();
        if query.is_empty() {
            self.search = None;
            self.results = Results::Found(Vec::new());
            cx.notify();
            return;
        }
        let track = self.track.clone();
        let use_track_meta = query == self.initial_query.trim();
        let seeded: Vec<SearchCandidate> = if use_track_meta {
            let state = LyricsState::global(cx).read(cx);
            match (&track, state.track(), state.lyrics()) {
                (Some(current), Some(loaded_track), Some(loaded))
                    if current.id == loaded_track.id =>
                {
                    loaded
                        .source
                        .as_deref()
                        .and_then(|source| {
                            lyrics::DEFAULT_PROVIDERS
                                .iter()
                                .position(|p| p.name() == source)
                                .map(|rank| SearchCandidate {
                                    provider: source.to_owned(),
                                    provider_rank: rank,
                                    title: current.title.clone(),
                                    subtitle: current.artists_line(),
                                    duration_ms: 0,
                                    lyrics: (**loaded).clone(),
                                })
                        })
                        .into_iter()
                        .collect()
                }
                _ => Vec::new(),
            }
        } else {
            Vec::new()
        };
        self.results = Results::Searching(seeded.clone());
        cx.notify();
        self.search = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(pause).await;
            let mut stream = lyrics::search_stream(track, query, use_track_meta);
            let mut items: Vec<SearchCandidate> = seeded;
            let mut any_ok = !items.is_empty();
            let mut had_error = false;
            while let Some(batch) = stream.recv().await {
                match batch {
                    Ok(new_items) => {
                        any_ok = true;
                        if !new_items.is_empty() {
                            merge_candidates(&mut items, new_items);
                            let snapshot = items.clone();
                            if this
                                .update(cx, |this, cx| {
                                    this.results = Results::Searching(snapshot);
                                    cx.notify();
                                })
                                .is_err()
                            {
                                return;
                            }
                        }
                    }
                    Err(error) => {
                        log::debug!("lyrics search provider: {error}");
                        had_error = true;
                    }
                }
            }
            this.update(cx, |this, cx| {
                this.results = if items.is_empty() && !any_ok && had_error {
                    Results::Failed
                } else {
                    Results::Found(items)
                };
                cx.notify();
            })
            .ok();
        }));
    }

    fn choose(&mut self, origin: Origin, lyrics: Lyrics, cx: &mut Context<Self>) {
        let Some(track) = &self.track else {
            return;
        };
        let id = track.id.clone();
        Recognition::global(cx).update(cx, |this, cx| this.cancel(&id, cx));
        LyricsState::global(cx).update(cx, |state, cx| {
            state.choose(&id, ChosenLyrics { origin, lyrics }, cx);
        });
        close(cx);
    }

    fn pick_file(&mut self, cx: &mut Context<Self>) {
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: None,
        });
        self.picking = Some(cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = picked.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            let lyrics = cx.background_spawn(async move { read_file(path) }).await;
            this.update(cx, |this, cx| match lyrics {
                Some(lyrics) => this.choose(Origin::File, lyrics, cx),
                None => {
                    show_toast(
                        cx,
                        t("lyrics_search.file_empty"),
                        ToastVariant::Error,
                        ToastOptions::default(),
                    );
                }
            })
            .ok();
        }));
    }

    fn row(&self, index: usize, item: &SearchCandidate, cx: &mut Context<Self>) -> AnyElement {
        let colors = cx.colors().clone();
        let duration = item.duration_ms;
        let wanted = self.track.as_ref().map_or(0, |track| track.duration_ms);
        let show_duration =
            duration > 0 && (wanted == 0 || (duration / 1000).abs_diff(wanted / 1000) > 1);
        let same = wanted > 0 && duration > 0 && duration.abs_diff(wanted) <= SAME_LENGTH_MS;
        let badge = |label: SharedString| {
            div()
                .flex_none()
                .px(px(6.))
                .py(px(1.))
                .rounded(px(5.))
                .bg(colors.border_alpha_14)
                .text_size(px(11.))
                .text_color(colors.text_secondary)
                .child(label)
        };
        let sync_badge = if item.lyrics.has_words() {
            Some(t("lyrics_search.word"))
        } else if item.lyrics.synced {
            Some(t("lyrics_search.synced"))
        } else {
            None
        };
        let picked = item.lyrics.clone();
        div()
            .id(("lyrics-result", index))
            .flex()
            .flex_none()
            .items_center()
            .gap(px(10.))
            .px(px(10.))
            .py(px(7.))
            .rounded(radius::CONTROL)
            .cursor_pointer()
            .hover(|s| s.bg(colors.fill_hover))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.choose(Origin::Search, picked.clone(), cx);
            }))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .truncate()
                            .text_size(theme::text::BODY)
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(colors.text_primary)
                            .child(SharedString::from(item.title.clone())),
                    )
                    .child(
                        div()
                            .truncate()
                            .text_size(theme::text::CAPTION)
                            .text_color(colors.text_tertiary)
                            .child(SharedString::from(item.subtitle.clone())),
                    ),
            )
            .child(badge(SharedString::from(item.provider.clone())))
            .when_some(sync_badge, |this, label| this.child(badge(label)))
            .when(show_duration, |this| {
                this.child(
                    div()
                        .flex_none()
                        .text_size(theme::text::CAPTION)
                        .text_color(if same {
                            colors.text_primary
                        } else {
                            colors.text_tertiary
                        })
                        .when(same, |this| this.font_weight(FontWeight::SEMIBOLD))
                        .child(format::duration(duration)),
                )
            })
            .into_any_element()
    }

    fn results(&self, cx: &mut Context<Self>) -> AnyElement {
        let note = |text: SharedString, cx: &Context<Self>| {
            div()
                .text_size(theme::text::LABEL)
                .text_color(cx.colors().text_tertiary)
                .child(text)
                .into_any_element()
        };
        let middle = |child: AnyElement| {
            div()
                .h(px(236.))
                .flex()
                .items_center()
                .justify_center()
                .child(child)
                .into_any_element()
        };
        match &self.results {
            Results::Searching(records) if records.is_empty() => middle(
                Spinner::new()
                    .size(px(20.))
                    .color(cx.colors().text_tertiary)
                    .into_any_element(),
            ),
            Results::Failed => middle(note(t("player.failed_load_lyrics"), cx)),
            Results::Found(records) if records.is_empty() => {
                middle(note(t("lyrics_search.nothing"), cx))
            }
            Results::Searching(records) | Results::Found(records) => {
                let loading_more = matches!(self.results, Results::Searching(_));
                let rows: Vec<_> = records
                    .iter()
                    .enumerate()
                    .map(|(index, record)| self.row(index, record, cx))
                    .collect();
                div()
                    .id("lyrics-results")
                    .h(px(236.))
                    .flex()
                    .flex_col()
                    .mx(px(-10.))
                    .overflow_y_scroll()
                    .children(rows)
                    .when(loading_more, |this| {
                        this.child(
                            div()
                                .flex()
                                .justify_center()
                                .py(px(8.))
                                .child(
                                    Spinner::new()
                                        .size(px(14.))
                                        .color(cx.colors().text_tertiary),
                                ),
                        )
                    })
                    .into_any_element()
            }
        }
    }
}

fn close(cx: &mut gpui::App) {
    Modals::global(cx).update(cx, |modals, cx| modals.close(cx));
}

fn read_file(path: PathBuf) -> Option<Lyrics> {
    if path.metadata().ok()?.len() > LARGEST_FILE {
        return None;
    }
    let bytes = std::fs::read(&path)
        .inspect_err(|error| log::warn!("lyrics file: {error}"))
        .ok()?;
    let name = path.file_name()?.to_string_lossy().into_owned();
    lrc::read(&lrc::decode(&bytes)).map(|lyrics| Lyrics {
        source: Some(name),
        ..lyrics
    })
}

impl Render for LyricsSearchDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut dialog = Dialog::new("lyrics-search")
            .open(self.track.is_some())
            .max_width(px(480.))
            .on_close(|_, cx| close(cx));
        let Some(track) = self.track.clone() else {
            return dialog;
        };
        let chosen = {
            let state = LyricsState::global(cx);
            let state = state.read(cx);
            state.track().is_some_and(|current| current.id == track.id)
                && matches!(state.chosen(), Some(Origin::Search | Origin::File))
        };
        let results = self.results(cx);
        let recognition = recognition_panel::block(&track, cx);
        let id = track.id.clone();
        dialog = dialog.child(
            div()
                .flex()
                .flex_col()
                .px(px(20.))
                .pb(px(20.))
                .child(
                    DialogHeader::new(t("lyrics_search.title"))
                        .description(format!("{} · {}", track.title, track.artists_line()))
                        .mb(px(14.)),
                )
                .child(self.query.clone())
                .child(div().mt(px(8.)).child(results))
                .child(div().mt(px(10.)).child(recognition))
                .child(
                    DialogActions::new()
                        .mt(px(14.))
                        .child(
                            DialogButton::new("lyrics-file")
                                .label(t("lyrics_search.load_file"))
                                .on_click(cx.listener(|this, _, _, cx| this.pick_file(cx))),
                        )
                        .when(chosen, |this| {
                            this.child(
                                DialogButton::new("lyrics-reset")
                                    .label(t("lyrics_search.reset"))
                                    .on_click(move |_, _, cx| {
                                        LyricsState::global(cx)
                                            .update(cx, |state, cx| state.forget_choice(&id, cx));
                                        close(cx);
                                    }),
                            )
                        }),
                ),
        );
        dialog
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{LyricLine, LyricWord};

    fn candidate(provider: &str, rank: usize, synced: bool, words: bool) -> SearchCandidate {
        let word = LyricWord {
            start_ms: 1000,
            end_ms: 2000,
            text: "a".into(),
        };
        SearchCandidate {
            provider: provider.into(),
            provider_rank: rank,
            title: "Song".into(),
            subtitle: "Artist".into(),
            duration_ms: 0,
            lyrics: Lyrics {
                lines: vec![LyricLine {
                    start_ms: 1000,
                    end_ms: 2000,
                    text: "a".into(),
                    words: if words { vec![word] } else { Vec::new() },
                }],
                synced,
                source: Some(provider.into()),
            },
        }
    }

    #[test]
    fn merge_candidates_deduplicates_seeded_provider_and_sorts_word_first() {
        let mut items = vec![candidate("NetEase", 6, true, false)];
        merge_candidates(
            &mut items,
            vec![
                candidate("NetEase", 6, true, true),
                candidate("LRCLIB", 4, true, true),
            ],
        );
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].provider, "LRCLIB");
        assert_eq!(items[1].provider, "NetEase");
        assert!(items[1].lyrics.has_words());
    }
}
