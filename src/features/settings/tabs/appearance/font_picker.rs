//! Searchable dropdown for switching between Default, installed fonts, and Google Fonts.

use std::{collections::HashSet, f32::consts::PI, rc::Rc, sync::Arc, time::Duration};

use futures::stream::{self, StreamExt as _};
use gpui::{
    Anchor, Animation, AnimationExt as _, AnyElement, App, Bounds, Context, Entity, Focusable as _,
    FontWeight, IntoElement, Pixels, Point, Render, SharedString, Subscription, Task,
    Transformation, Window, anchored, canvas, deferred, div, point, prelude::*, px, radians, svg,
};

use crate::{
    i18n::{t, t_with},
    runtime,
    state::{
        FontPrefs,
        google_fonts::{self, CatalogFont},
    },
    theme::{self, ActiveTheme as _},
    ui::{
        InputSize, Spinner, TextInput, TextInputEvent, ToastOptions, ToastVariant, show_toast,
        sync_layer, use_layer,
    },
    util::ease,
};

const POPOVER_WIDTH: f32 = 320.;
const LIST_MAX_HEIGHT: f32 = 336.;
/// Above the settings dialog.
const POPOVER_PRIORITY: usize = 8000;
const RESULT_LIMIT: usize = 40;
const PREVIEW_CONCURRENCY: usize = 3;
const PREVIEW_DEBOUNCE: Duration = Duration::from_millis(150);

enum CatalogState {
    Idle,
    Loading,
    Loaded(Arc<Vec<CatalogFont>>),
    Failed,
}

pub struct FontPicker {
    open: bool,
    pending_focus: bool,
    row: Bounds<Pixels>,
    search: Entity<TextInput>,
    query: String,
    catalog: CatalogState,
    catalog_task: Option<Task<()>>,
    preview_task: Option<Task<()>>,
    preview_gen: u64,
    preview_fetch_failed: HashSet<String>,
    _subscriptions: Vec<Subscription>,
}

impl FontPicker {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let search = cx.new(|cx| {
            TextInput::new(cx)
                .placeholder(t("settings.font.search_placeholder"))
                .input_size(InputSize::Sm)
                .prefix(|_, cx| {
                    svg()
                        .path("icons/mingcute/search2-line.svg")
                        .size(px(14.))
                        .flex_shrink_0()
                        .text_color(cx.colors().text_tertiary)
                        .into_any_element()
                })
        });
        let search_sub = cx.subscribe(&search, |this, _, event, cx| match event {
            TextInputEvent::Change(text) => {
                if this.query != *text {
                    this.query = text.clone();
                    this.schedule_previews(cx);
                    cx.notify();
                }
            }
            TextInputEvent::Escape => this.close(cx),
            _ => {}
        });
        let prefs_sub = cx.observe(&FontPrefs::global(cx), |_, _, cx| cx.notify());
        Self {
            open: false,
            pending_focus: false,
            row: Bounds::default(),
            search,
            query: String::new(),
            catalog: CatalogState::Idle,
            catalog_task: None,
            preview_task: None,
            preview_gen: 0,
            preview_fetch_failed: HashSet::new(),
            _subscriptions: vec![search_sub, prefs_sub],
        }
    }

    fn toggle(&mut self, cx: &mut Context<Self>) {
        if self.open {
            self.close(cx);
        } else {
            self.open = true;
            self.pending_focus = true;
            self.preview_fetch_failed.clear();
            FontPrefs::global(cx).update(cx, |prefs, cx| prefs.ensure_installed_loaded(cx));
            if matches!(self.catalog, CatalogState::Idle) {
                self.load_catalog(false, cx);
            } else {
                self.schedule_previews(cx);
            }
            cx.notify();
        }
    }

    fn close(&mut self, cx: &mut Context<Self>) {
        if self.open {
            self.open = false;
            self.pending_focus = false;
            self.preview_gen = self.preview_gen.wrapping_add(1);
            self.preview_task = None;
            cx.notify();
        }
    }

    fn clear_search(&mut self, cx: &mut Context<Self>) {
        self.query.clear();
        self.search.update(cx, |input, cx| input.set_text("", cx));
        self.schedule_previews(cx);
        cx.notify();
    }

    fn load_catalog(&mut self, force_refresh: bool, cx: &mut Context<Self>) {
        if force_refresh {
            self.preview_fetch_failed.clear();
        }
        self.catalog = CatalogState::Loading;
        self.catalog_task = Some(cx.spawn(async move |this, cx| {
            let result = runtime::io(google_fonts::fetch_catalog(force_refresh))
                .await
                .map_err(anyhow::Error::from)
                .and_then(|res| res);
            let _ = this.update(cx, |this, cx| {
                this.catalog_task = None;
                match result {
                    Ok(fonts) => {
                        this.catalog = CatalogState::Loaded(Arc::new(fonts));
                        if this.open {
                            this.schedule_previews(cx);
                        }
                    }
                    Err(error) => {
                        log::warn!("google fonts catalog failed: {error}");
                        this.catalog = CatalogState::Failed;
                    }
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn visible_google_results(&self, cx: &App) -> Vec<CatalogFont> {
        let CatalogState::Loaded(catalog) = &self.catalog else {
            return Vec::new();
        };
        let prefs = FontPrefs::global(cx).read(cx);
        google_fonts::search_catalog(catalog, &self.query, RESULT_LIMIT + prefs.installed().len())
            .into_iter()
            .filter(|font| !prefs.is_installed(&font.family))
            .take(RESULT_LIMIT)
            .collect()
    }

    fn schedule_previews(&mut self, cx: &mut Context<Self>) {
        self.preview_gen = self.preview_gen.wrapping_add(1);
        let generation = self.preview_gen;
        if !self.open {
            self.preview_task = None;
            return;
        }
        let prefs = FontPrefs::global(cx).read(cx);
        let candidates: Vec<(String, Vec<u16>)> = self
            .visible_google_results(cx)
            .into_iter()
            .filter(|font| {
                prefs.needs_preview(&font.family)
                    && !self.preview_fetch_failed.contains(&font.family)
            })
            .map(|font| (font.family, font.weights))
            .collect();
        if candidates.is_empty() {
            self.preview_task = None;
            return;
        }
        self.preview_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(PREVIEW_DEBOUNCE).await;
            let mut index = 0usize;
            while index < candidates.len() {
                let active = this
                    .read_with(cx, |this, _| this.open && this.preview_gen == generation)
                    .unwrap_or(false);
                if !active {
                    return;
                }
                let end = (index + PREVIEW_CONCURRENCY).min(candidates.len());
                let batch = candidates[index..end].to_vec();
                index = end;
                let results = runtime::io(async move {
                    stream::iter(batch)
                        .map(|(family, weights)| async move {
                            let res = google_fonts::fetch_specimen_ttf(&family, &weights).await;
                            (family, res)
                        })
                        .buffer_unordered(PREVIEW_CONCURRENCY)
                        .collect::<Vec<_>>()
                        .await
                })
                .await;
                let Ok(results) = results else {
                    return;
                };
                let updated = this.update(cx, |this, cx| {
                    if !this.open || this.preview_gen != generation {
                        return;
                    }
                    let mut any = false;
                    FontPrefs::global(cx).update(cx, |prefs, cx| {
                        for (family, res) in results {
                            match res {
                                Ok(bytes) => {
                                    any |= prefs.record_preview(family, bytes, cx);
                                }
                                Err(error) => {
                                    log::debug!("specimen fetch failed for {family}: {error}");
                                    this.preview_fetch_failed.insert(family);
                                }
                            }
                        }
                    });
                    if any {
                        cx.notify();
                    }
                });
                if updated.is_err() {
                    return;
                }
            }
        }));
    }

    fn select_default(&mut self, cx: &mut Context<Self>) {
        FontPrefs::global(cx).update(cx, |prefs, cx| prefs.select_default(cx));
        self.close(cx);
    }

    fn select_installed(&mut self, family: String, cx: &mut Context<Self>) {
        let result = FontPrefs::global(cx).update(cx, |prefs, cx| prefs.activate_installed(&family, cx));
        match result {
            Ok(()) => self.close(cx),
            Err(error) => {
                log::warn!("failed to activate installed font {family}: {error}");
                show_toast(
                    cx,
                    t_with("settings.font.install_error", &[("family", &family)]),
                    ToastVariant::Error,
                    ToastOptions::default(),
                );
            }
        }
    }

    fn uninstall(&mut self, family: String, cx: &mut Context<Self>) {
        FontPrefs::global(cx).update(cx, |prefs, cx| {
            prefs.uninstall(&family, cx);
        });
        self.schedule_previews(cx);
        cx.notify();
    }

    fn install_font(&mut self, font: CatalogFont, cx: &mut Context<Self>) {
        FontPrefs::global(cx).update(cx, |prefs, cx| {
            prefs.start_install(font.family, font.category, font.weights, cx);
        });
    }

    fn section_label(label: SharedString, cx: &App) -> impl IntoElement {
        div()
            .px(px(10.))
            .pt(px(8.))
            .pb(px(4.))
            .text_size(px(11.))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(cx.colors().text_tertiary)
            .child(label)
    }

    fn installed_rows(&self, picker: &Entity<Self>, cx: &App) -> Vec<AnyElement> {
        let colors = cx.colors().clone();
        let prefs = FontPrefs::global(cx).read(cx);
        let active = prefs.active().map(ToOwned::to_owned);
        let needle = self.query.trim().to_lowercase();
        let default_label = t("settings.font.default_name");
        let show_default = needle.is_empty()
            || default_label.to_lowercase().contains(&needle)
            || "default".contains(&needle)
            || "resonance".contains(&needle);

        let mut rows = Vec::new();
        if show_default {
            let is_active = active.is_none();
            let pick = picker.clone();
            let hover = colors.fill_hover;
            rows.push(
                div()
                    .id("font-option-default")
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .px(px(10.))
                    .py(px(7.))
                    .rounded(px(8.))
                    .cursor_pointer()
                    .hover(move |s| s.bg(hover))
                    .on_click(move |_, _, cx| pick.update(cx, |this, cx| this.select_default(cx)))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .items_baseline()
                            .gap(px(6.))
                            .child(
                                div()
                                    .font_family(theme::font::SANS)
                                    .text_size(theme::text::BODY)
                                    .font_weight(if is_active {
                                        FontWeight::SEMIBOLD
                                    } else {
                                        FontWeight::MEDIUM
                                    })
                                    .text_color(colors.text_primary)
                                    .child(default_label),
                            )
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .text_color(colors.text_tertiary)
                                    .child(t("settings.font.default_hint")),
                            ),
                    )
                    .children(is_active.then(|| {
                        svg()
                            .path("icons/mingcute/check-line.svg")
                            .size(px(14.))
                            .flex_shrink_0()
                            .text_color(colors.text_primary)
                    }))
                    .into_any_element(),
            );
        }

        let installed_matches = prefs
            .installed()
            .iter()
            .filter(|entry| needle.is_empty() || entry.family.to_lowercase().contains(&needle))
            .map(|entry| entry.family.clone());

        for (ix, family) in installed_matches.enumerate() {
            let is_active = active.as_deref() == Some(family.as_str());
            let pick = picker.clone();
            let remove_picker = picker.clone();
            let fam_pick = family.clone();
            let fam_remove = family.clone();
            let hover = colors.fill_hover;
            let loaded = prefs.is_loaded(&family);
            rows.push(
                div()
                    .id(("font-installed", ix))
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .px(px(10.))
                    .py(px(7.))
                    .rounded(px(8.))
                    .cursor_pointer()
                    .hover(move |s| s.bg(hover))
                    .on_click(move |_, _, cx| {
                        pick.update(cx, |this, cx| this.select_installed(fam_pick.clone(), cx))
                    })
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .font_family(if loaded {
                                SharedString::from(family.clone())
                            } else {
                                cx.fonts().sans.clone()
                            })
                            .text_size(theme::text::BODY)
                            .font_weight(if is_active {
                                FontWeight::SEMIBOLD
                            } else {
                                FontWeight::NORMAL
                            })
                            .text_color(colors.text_primary)
                            .child(family),
                    )
                    .children(is_active.then(|| {
                        svg()
                            .path("icons/mingcute/check-line.svg")
                            .size(px(14.))
                            .flex_shrink_0()
                            .text_color(colors.text_primary)
                    }))
                    .child(
                        div()
                            .id(("font-remove", ix))
                            .p(px(4.))
                            .rounded(px(6.))
                            .cursor_pointer()
                            .text_color(colors.text_tertiary)
                            .hover(|s| s.text_color(colors.text_primary).bg(colors.fill))
                            .on_click(move |_, _, cx| {
                                cx.stop_propagation();
                                remove_picker
                                    .update(cx, |this, cx| this.uninstall(fam_remove.clone(), cx));
                            })
                            .child(svg().path("icons/mingcute/delete2-line.svg").size(px(13.))),
                    )
                    .into_any_element(),
            );
        }
        rows
    }

    fn google_rows(
        &self,
        picker: &Entity<Self>,
        has_installed: bool,
        cx: &App,
    ) -> Vec<AnyElement> {
        let colors = cx.colors().clone();
        let prefs = FontPrefs::global(cx).read(cx);
        let mut rows = Vec::new();
        match &self.catalog {
            CatalogState::Idle | CatalogState::Loading => {
                rows.push(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .px(px(10.))
                        .py(px(12.))
                        .text_size(theme::text::CAPTION)
                        .text_color(colors.text_tertiary)
                        .child(Spinner::new().size(px(13.)).color(colors.text_tertiary))
                        .child(t("settings.font.loading"))
                        .into_any_element(),
                );
            }
            CatalogState::Failed => {
                let retry_picker = picker.clone();
                rows.push(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(8.))
                        .px(px(10.))
                        .py(px(10.))
                        .child(
                            div()
                                .text_size(theme::text::CAPTION)
                                .text_color(colors.text_tertiary)
                                .child(t("settings.font.catalog_error")),
                        )
                        .child(
                            div()
                                .id("font-retry-catalog")
                                .px(px(8.))
                                .py(px(4.))
                                .rounded(px(7.))
                                .bg(colors.fill)
                                .cursor_pointer()
                                .text_size(theme::text::CAPTION)
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(colors.text_primary)
                                .hover(|s| s.bg(colors.fill_hover))
                                .on_click(move |_, _, cx| {
                                    retry_picker
                                        .update(cx, |this, cx| this.load_catalog(true, cx));
                                })
                                .child(t("settings.font.retry")),
                        )
                        .into_any_element(),
                );
            }
            CatalogState::Loaded(_) => {
                let matches = self.visible_google_results(cx);
                if matches.is_empty() {
                    if !has_installed {
                        rows.push(
                            div()
                                .px(px(10.))
                                .py(px(12.))
                                .text_size(theme::text::CAPTION)
                                .text_color(colors.text_tertiary)
                                .child(t("settings.font.no_results"))
                                .into_any_element(),
                        );
                    }
                    return rows;
                }
                for (ix, font) in matches.into_iter().enumerate() {
                    let is_installing = prefs.is_installing(&font.family);
                    let preview_font = prefs
                        .preview_family(&font.family)
                        .unwrap_or_else(|| cx.fonts().sans.clone());
                    let display_name = font.family.clone();
                    let category = font.category.clone();
                    let pick = picker.clone();
                    let hover = colors.fill_hover;
                    rows.push(
                        div()
                            .id(("font-google", ix))
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .px(px(10.))
                            .py(px(7.))
                            .rounded(px(8.))
                            .cursor_pointer()
                            .hover(move |s| s.bg(hover))
                            .on_click(move |_, _, cx| {
                                pick.update(cx, |this, cx| this.install_font(font.clone(), cx));
                            })
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .child(
                                        div()
                                            .truncate()
                                            .font_family(preview_font)
                                            .text_size(theme::text::LABEL)
                                            .text_color(colors.text_primary)
                                            .child(display_name),
                                    )
                                    .children((!category.is_empty()).then(|| {
                                        div()
                                            .text_size(px(10.))
                                            .text_color(colors.text_tertiary)
                                            .child(category)
                                    })),
                            )
                            .child(if is_installing {
                                Spinner::new()
                                    .size(px(13.))
                                    .color(colors.text_tertiary)
                                    .into_any_element()
                            } else {
                                svg()
                                    .path("icons/mingcute/download2-line.svg")
                                    .size(px(14.))
                                    .flex_shrink_0()
                                    .text_color(colors.text_tertiary)
                                    .into_any_element()
                            })
                            .into_any_element(),
                    );
                }
            }
        }
        rows
    }

    fn popover(
        &self,
        anchor: Point<Pixels>,
        picker: Entity<Self>,
        cx: &App,
    ) -> impl IntoElement {
        let colors = cx.colors().clone();
        let installed_rows = self.installed_rows(&picker, cx);
        let google_rows = self.google_rows(&picker, !installed_rows.is_empty(), cx);

        let clear_picker = picker.clone();
        let has_query = !self.query.is_empty();
        let search_row = div()
            .flex()
            .items_center()
            .gap(px(4.))
            .p(px(8.))
            .border_b_1()
            .border_color(colors.border_primary)
            .child(div().flex_1().min_w_0().child(self.search.clone()))
            .children(has_query.then(|| {
                div()
                    .id("font-search-clear")
                    .p(px(4.))
                    .rounded(px(6.))
                    .cursor_pointer()
                    .text_color(colors.text_tertiary)
                    .hover(|s| s.text_color(colors.text_primary).bg(colors.fill))
                    .on_click(move |_, _, cx| {
                        clear_picker.update(cx, |this, cx| this.clear_search(cx));
                    })
                    .child(svg().path("icons/mingcute/close-line.svg").size(px(13.)))
            }));

        let list = div()
            .id("font-picker-list")
            .max_h(px(LIST_MAX_HEIGHT))
            .overflow_y_scroll()
            .p(px(6.))
            .flex()
            .flex_col()
            .gap(px(1.))
            .children((!installed_rows.is_empty()).then(|| {
                div()
                    .flex()
                    .flex_col()
                    .gap(px(1.))
                    .child(Self::section_label(t("settings.font.section_installed"), cx))
                    .children(installed_rows)
            }))
            .children((!google_rows.is_empty()).then(|| {
                div()
                    .flex()
                    .flex_col()
                    .gap(px(1.))
                    .child(Self::section_label(t("settings.font.section_google"), cx))
                    .children(google_rows)
            }));

        let outside = picker;
        let row = self.row;
        let body = div()
            .id("font-popover")
            .occlude()
            .w(px(POPOVER_WIDTH))
            .rounded(px(14.))
            .bg(colors.bg_panel)
            .border_1()
            .border_color(colors.border_primary)
            .shadow(theme::shadow(12., 32., 0.35))
            .overflow_hidden()
            .on_mouse_down_out(move |event, _, cx| {
                if !row.contains(&event.position) {
                    outside.update(cx, |this, cx| this.close(cx));
                }
            })
            .child(search_row)
            .child(list)
            .with_animation(
                "font-popover-enter",
                Animation::new(Duration::from_millis(160))
                    .with_easing(ease::cubic_bezier(0.32, 0.72, 0., 1.)),
                |body, delta| body.opacity(delta).mt(px(-4. * (1. - delta))),
            );
        deferred(
            anchored()
                .position(anchor)
                .anchor(Anchor::TopRight)
                .snap_to_window_with_margin(px(8.))
                .child(body),
        )
        .with_priority(POPOVER_PRIORITY)
    }
}

impl Render for FontPicker {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.pending_focus && self.open {
            self.pending_focus = false;
            let handle = self.search.read(cx).focus_handle(cx);
            window.focus(&handle, cx);
        }
        let entity = cx.entity();
        let layer = use_layer("font-popover-layer".into(), window, cx);
        let closing = entity.clone();
        sync_layer(
            &layer,
            self.open.then(|| {
                Rc::new(move |_: &mut Window, cx: &mut App| {
                    closing.update(cx, |this, cx| this.close(cx))
                }) as Rc<dyn Fn(&mut Window, &mut App)>
            }),
            cx,
        );

        let colors = cx.colors();
        let active_label: SharedString = FontPrefs::global(cx)
            .read(cx)
            .active()
            .map(ToOwned::to_owned)
            .map(SharedString::from)
            .unwrap_or_else(|| t("settings.font.default_name"));
        let hover = colors.fill_hover;
        let open = self.open;

        let trigger = div()
            .id("font-picker-trigger")
            .flex()
            .items_center()
            .gap(px(8.))
            .h(px(34.))
            .min_w(px(190.))
            .max_w(px(260.))
            .pl(px(12.))
            .pr(px(10.))
            .rounded(px(11.))
            .bg(if open { hover } else { colors.fill })
            .cursor_pointer()
            .hover(move |s| s.bg(hover))
            .font_family(cx.fonts().sans.clone())
            .text_size(theme::text::BODY)
            .font_weight(FontWeight::MEDIUM)
            .text_color(colors.text_primary)
            .on_click(cx.listener(|this, _, _, cx| this.toggle(cx)))
            .child(div().flex_1().min_w_0().truncate().child(active_label))
            .child(
                svg()
                    .path("icons/mingcute/down-line.svg")
                    .size(px(14.))
                    .flex_shrink_0()
                    .text_color(colors.text_tertiary)
                    .with_transformation(Transformation::rotate(radians(if open {
                        PI
                    } else {
                        0.
                    }))),
            );

        let measured = entity.clone();
        let measure = canvas(
            move |bounds, _, cx| {
                measured.update(cx, |this, cx| {
                    if this.row != bounds {
                        this.row = bounds;
                        cx.notify();
                    }
                })
            },
            |_, _, _, _| {},
        )
        .absolute()
        .top_0()
        .left_0()
        .size_full();

        let anchor = point(self.row.right(), self.row.bottom() + px(8.));
        let popover =
            (self.open && self.row.size.width > px(0.)).then(|| self.popover(anchor, entity, cx));

        div()
            .relative()
            .child(measure)
            .child(trigger)
            .children(popover)
    }
}
