//! Recognition of lyrics: the models, the processor load and when it starts. Port of
//! `WhisperCard`.

use gpui::{App, Context, IntoElement, Render, Subscription, Window, prelude::*, px};

use crate::{
    features::{
        lyrics::{AUTO_LANGUAGE, LANGUAGES, Prefs, Recognition, progress_bar},
        settings::controls::{SegmentedControl, SettingRow, SettingSection},
    },
    i18n::{t, t_with},
    transcribe::{
        self, Load,
        models::{Asset, Model, VOCALS_MEGABYTES},
    },
    ui::{Button, ToggleSwitch},
};

/// The recognition settings.
pub struct LyricsTab {
    _recognition: Subscription,
}

impl LyricsTab {
    pub fn new(_window: &mut Window, cx: &mut Context<Self>) -> Self {
        let recognition = Recognition::global(cx);
        Self {
            _recognition: cx.observe(&recognition, |_, _, cx| cx.notify()),
        }
    }
}

fn change(cx: &mut App, change: impl FnOnce(&mut Prefs)) {
    Recognition::global(cx).update(cx, |recognition, cx| recognition.set_prefs(change, cx));
}

fn description_key(model: Model) -> &'static str {
    match model {
        Model::Base => "recognition.model_base",
        Model::Small => "recognition.model_small",
        Model::Medium => "recognition.model_medium",
        Model::Turbo => "recognition.model_turbo",
    }
}

fn asset_row(
    asset: Asset,
    title: gpui::SharedString,
    title_key: &'static str,
    desc_key: &'static str,
    id_suffix: &str,
    recognition: &Recognition,
    cx: &App,
) -> SettingRow {
    let id = |action: &str| gpui::SharedString::from(format!("{action}-{id_suffix}"));
    let control = match recognition.downloading() {
        Some((busy, percent)) if busy == asset => gpui::div()
            .flex()
            .items_center()
            .gap(px(12.))
            .child(progress_bar(percent, cx).w(px(110.)))
            .child(
                Button::new(id("cancel"))
                    .secondary()
                    .sm()
                    .label(t("common.cancel"))
                    .on_click(|_, _, cx| {
                        Recognition::global(cx).update(cx, |this, cx| this.cancel_download(cx));
                    }),
            ),
        busy if !recognition.is_asset_installed(asset) => gpui::div().child(
            Button::new(id("download"))
                .secondary()
                .sm()
                .disabled(busy.is_some())
                .label(t("recognition.download"))
                .on_click(move |_, _, cx| {
                    Recognition::global(cx).update(cx, |this, cx| this.download(asset, cx));
                }),
        ),
        _ => gpui::div().child(
            Button::new(id("delete"))
                .secondary()
                .sm()
                .label(t("common.delete"))
                .on_click(move |_, _, cx| {
                    Recognition::global(cx).update(cx, |this, cx| this.delete(asset, cx));
                }),
        ),
    };
    SettingRow::new(title)
        .title_key(title_key)
        .description(t(desc_key))
        .desc_key(desc_key)
        .control(control)
}

fn model_row(model: Model, recognition: &Recognition, cx: &App) -> SettingRow {
    let size = model.megabytes().to_string();
    let title = t_with(
        "recognition.model_name",
        &[("model", model.name()), ("size", &size)],
    );
    asset_row(
        Asset::Whisper(model),
        title,
        "recognition.model",
        description_key(model),
        model.name(),
        recognition,
        cx,
    )
}

fn vocals_row(recognition: &Recognition, cx: &App) -> SettingRow {
    let size = VOCALS_MEGABYTES.to_string();
    let title = t_with("recognition.model_vocals_name", &[("size", &size)]);
    asset_row(
        Asset::Vocals,
        title,
        "recognition.isolate_vocals",
        "recognition.model_vocals",
        "vocals",
        recognition,
        cx,
    )
}

impl Render for LyricsTab {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let recognition = Recognition::global(cx);
        let recognition = recognition.read(cx);
        let prefs = recognition.prefs().clone();
        let cores = transcribe::cores();
        let load_hint = t_with(
            "recognition.load_hint",
            &[
                ("threads", &prefs.load.threads(cores).to_string()),
                ("total", &cores.to_string()),
            ],
        );

        let mut models = SettingSection::new().label(t("recognition.models"));
        for model in Model::ALL {
            models = models.row(model_row(model, recognition, cx));
        }
        models = models.row(vocals_row(recognition, cx));

        let mut chosen = SegmentedControl::new("recognition-model", prefs.model);
        for model in Model::ALL {
            chosen = chosen.option(model, model.name());
        }
        let mut language = SegmentedControl::new("recognition-language", prefs.language)
            .option(AUTO_LANGUAGE.to_owned(), t("recognition.language_auto"));
        for code in LANGUAGES {
            language = language.option(code.to_owned(), code.to_uppercase());
        }
        let options = SettingSection::new()
            .label(t("recognition.title"))
            .row(
                SettingRow::keyed("recognition.model", "recognition.model_hint").control(
                    chosen.on_change(|&model, _, cx| change(cx, |prefs| prefs.model = model)),
                ),
            )
            .row(
                SettingRow::keyed("recognition.auto", "recognition.auto_hint").control(
                    ToggleSwitch::new("recognition-auto", prefs.auto)
                        .on_change(|on, _, cx| change(cx, |prefs| prefs.auto = on)),
                ),
            )
            .row(
                SettingRow::keyed(
                    "recognition.isolate_vocals",
                    "recognition.isolate_vocals_hint",
                )
                .control(
                    ToggleSwitch::new("recognition-isolate-vocals", prefs.isolate_vocals)
                        .on_change(|on, _, cx| change(cx, |prefs| prefs.isolate_vocals = on)),
                ),
            )
            .row(
                SettingRow::new(t("recognition.load"))
                    .title_key("recognition.load")
                    .description(load_hint)
                    .control(
                        SegmentedControl::new("recognition-load", prefs.load)
                            .option(Load::Low, t("recognition.load_low"))
                            .option(Load::Medium, t("recognition.load_medium"))
                            .option(Load::High, t("recognition.load_high"))
                            .on_change(|&load, _, cx| change(cx, |prefs| prefs.load = load)),
                    ),
            )
            .row(
                SettingRow::keyed("recognition.language", "recognition.language_hint").control(
                    language.on_change(|code: &String, _, cx| {
                        let code = code.clone();
                        change(cx, |prefs| prefs.language = code);
                    }),
                ),
            );
        gpui::div()
            .flex()
            .flex_col()
            .w_full()
            .gap(px(18.))
            .child(options)
            .child(models)
    }
}
