//! Port of `OverlayLyricsTray.tsx`: the black tray under the card with the line being sung.
//! Supports per-word sweep animation when the active line carries word timings.

use std::{sync::LazyLock, time::Duration};

use gpui::{
    Animation, AnimationExt as _, Bounds, ContentMask, FontWeight, IntoElement, ParentElement as _,
    ShapedLine, SharedString, Styled as _, TextAlign, TextRun, Window, canvas, div, font,
    linear_color_stop, linear_gradient, point, prelude::FluentBuilder as _, px, size,
};
use parking_lot::Mutex;

use super::{
    pixel_mascot::{self, Pose},
    presence::{LYRICS_TRAY_HEIGHT, WIDTH},
};
use crate::{
    lyrics::language::is_rtl,
    models::LyricWord,
    theme::{self},
    util::{blur::Lru, ease::cubic_bezier},
};

/// The part of the tray tucked under the card.
const TUCK: f32 = 16.;
const CARD_HEIGHT: f32 = 48.;
const PADDING: f32 = 4.;
/// The text's inset from the tray's sides.
const SIDE: f32 = 14.;
const SCROLL_HOLD_MS: i64 = 700;
/// A line with no next one is taken to last this long.
pub const LAST_LINE_MS: i64 = 5_000;
const TEXT_SIZE: f32 = 13.;

/// What the tray shows.
pub struct Tray {
    /// Out, or on its way back under the card.
    pub open: bool,
    /// Counts openings and closings, to restart the slide.
    pub slide: usize,
    /// Counts line changes, to restart the swap.
    pub swap: usize,
    pub line: SharedString,
    pub words: Vec<LyricWord>,
    pub previous: SharedString,
    pub start_ms: i64,
    pub end_ms: i64,
    pub position_ms: i64,
    pub mascot: Option<Pose>,
}

/// Fraction of a word lit at `position_ms` (0 before it starts, 1 after it ends).
pub fn word_progress(word: &LyricWord, position_ms: i64) -> f32 {
    let start = word.start_ms as i64;
    if position_ms < start {
        return 0.;
    }
    let duration = (word.end_ms as i64 - start).max(1) as f32;
    ((position_ms - start) as f32 / duration).clamp(0., 1.)
}

/// How far a line `overflow` pixels too long has scrolled.
pub fn scroll_offset(overflow: f32, start_ms: i64, end_ms: i64, position_ms: i64) -> f32 {
    let hold = if end_ms - start_ms > SCROLL_HOLD_MS * 3 {
        SCROLL_HOLD_MS
    } else {
        0
    };
    let from = start_ms + hold;
    let to = (end_ms - hold).max(from + 1);
    let progress = ((position_ms - from) as f32 / (to - from) as f32).clamp(0., 1.);
    -overflow * progress
}

fn shaped_word(
    text: &SharedString,
    font_family: &SharedString,
    lit: bool,
    window: &Window,
) -> ShapedLine {
    static SHAPED: LazyLock<Mutex<Lru<(SharedString, SharedString, bool), ShapedLine>>> =
        LazyLock::new(|| Mutex::new(Lru::new(256)));
    let key = (font_family.clone(), text.clone(), lit);
    if let Some(line) = SHAPED.lock().get(&key) {
        return line;
    }
    let mut face = font(font_family.clone());
    face.weight = FontWeight::SEMIBOLD;
    let run = TextRun {
        len: text.len(),
        font: face,
        color: theme::white(if lit { 1. } else { 0.35 }),
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    let line = window
        .text_system()
        .shape_line(text.clone(), px(TEXT_SIZE), &[run], None);
    SHAPED.lock().insert(key, line.clone());
    line
}

fn overflow(text: &SharedString, font_family: &SharedString, window: &Window) -> f32 {
    if text.is_empty() {
        return 0.;
    }
    let line = shaped_word(text, font_family, true, window);
    let room = WIDTH - PADDING * 2. - SIDE * 2.;
    (f32::from(line.width()) - room).max(0.)
}

/// Three dots breathing in turn.
fn breathing_dots() -> impl IntoElement {
    div()
        .flex()
        .items_center()
        .gap(px(5.))
        .children((0..3usize).map(|index| {
            div()
                .size(px(5.))
                .rounded_full()
                .bg(theme::white(1.))
                .with_animation(
                    ("overlay-dot", index),
                    Animation::new(Duration::from_millis(1400)).repeat(),
                    move |dot, delta| {
                        let phase = (delta - index as f32 * 0.2 / 1.4).rem_euclid(1.);
                        let wave = 0.5 - 0.5 * (phase * std::f32::consts::TAU).cos();
                        dot.opacity(0.25 + 0.65 * wave)
                    },
                )
        }))
}

fn line_box(
    text: &SharedString,
    font_family: &SharedString,
    offset: Option<f32>,
    window: &Window,
) -> gpui::Div {
    let layer = div().absolute().inset_0().flex().items_center();
    if text.is_empty() {
        return layer.justify_center().child(breathing_dots());
    }
    let long = overflow(text, font_family, window);
    let words = div()
        .flex_none()
        .whitespace_nowrap()
        .text_size(px(TEXT_SIZE))
        .line_height(px(16.))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(theme::white(1.))
        .child(text.clone());
    if long > 0. {
        // the line on its way out stays at its end
        layer.child(words.ml(px(SIDE + offset.unwrap_or(-long))))
    } else {
        layer.justify_center().child(words)
    }
}

/// `(word_x, clip_x, clip_w)` for one word at cumulative `offset` within a line of `total_width`.
fn word_placement(
    start_x: f32,
    total_width: f32,
    offset: f32,
    width: f32,
    progress: f32,
    rtl: bool,
) -> (f32, f32, f32) {
    let clip_w = width * progress;
    if rtl {
        let word_x = start_x + total_width - offset - width;
        (word_x, word_x + width - clip_w, clip_w)
    } else {
        let word_x = start_x + offset;
        (word_x, word_x, clip_w)
    }
}

fn word_line_box(
    words: Vec<LyricWord>,
    font_family: SharedString,
    position_ms: i64,
    scroll: f32,
) -> gpui::Div {
    let rtl = words.iter().any(|word| is_rtl(&word.text));
    let draw = canvas(
        |_, _, _| (),
        move |bounds, (), window, cx| {
            let mut shaped = Vec::with_capacity(words.len());
            let mut total_width = 0f32;
            for word in &words {
                let text: SharedString = word.text.clone().into();
                let dim = shaped_word(&text, &font_family, false, window);
                let lit = shaped_word(&text, &font_family, true, window);
                let width = f32::from(dim.width());
                total_width += width;
                shaped.push((word, dim, lit, width));
            }
            let box_w = f32::from(bounds.size.width);
            let box_h = f32::from(bounds.size.height);
            let room = WIDTH - PADDING * 2. - SIDE * 2.;
            let start_x = if total_width > room {
                if rtl {
                    f32::from(bounds.origin.x) + box_w - SIDE - total_width - scroll
                } else {
                    f32::from(bounds.origin.x) + SIDE + scroll
                }
            } else {
                f32::from(bounds.origin.x) + (box_w - total_width) * 0.5
            };
            let y = f32::from(bounds.origin.y) + (box_h - 16.) * 0.5;
            let mut offset = 0f32;
            for (word, dim, lit, width) in shaped {
                let progress = word_progress(word, position_ms);
                let (word_x, clip_x, clip_w) =
                    word_placement(start_x, total_width, offset, width, progress, rtl);
                let at = point(px(word_x), px(y));
                let _ = dim.paint(at, px(16.), TextAlign::Left, None, window, cx);
                if progress > 0. {
                    let mask = Bounds::new(
                        point(px(clip_x), px(y - 2.)),
                        size(px(clip_w), px(20.)),
                    );
                    window.with_content_mask(Some(ContentMask { bounds: mask }), |window| {
                        let _ = lit.paint(at, px(16.), TextAlign::Left, None, window, cx);
                    });
                }
                offset += width;
            }
        },
    )
    .size_full();
    div().absolute().inset_0().child(draw)
}

/// The tray, placed in the window under the card.
pub fn lyrics_tray(tray: Tray, font_family: SharedString, window: &Window) -> impl IntoElement {
    let ease = cubic_bezier(0.22, 1., 0.36, 1.);
    let offset = scroll_offset(
        overflow(&tray.line, &font_family, window),
        tray.start_ms,
        tray.end_ms,
        tray.position_ms,
    );
    let entering_layer = if tray.line.is_empty() || tray.words.is_empty() {
        line_box(&tray.line, &font_family, Some(offset), window)
    } else {
        word_line_box(tray.words, font_family.clone(), tray.position_ms, offset)
    };
    let entering = entering_layer.with_animation(
        ("overlay-line-in", tray.swap),
        Animation::new(Duration::from_millis(300)).with_easing(ease.clone()),
        |layer, delta| layer.top(px(12. * (1. - delta))).opacity(delta),
    );
    let leaving = (tray.swap > 0).then(|| {
        line_box(&tray.previous, &font_family, None, window).with_animation(
            ("overlay-line-out", tray.swap),
            Animation::new(Duration::from_millis(300)).with_easing(ease.clone()),
            |layer, delta| layer.top(px(-12. * delta)).opacity(1. - delta),
        )
    });
    let edge = |angle: f32| {
        div()
            .absolute()
            .top_0()
            .bottom_0()
            .w(px(24.))
            .bg(linear_gradient(
                angle,
                linear_color_stop(theme::black(1.), 0.),
                linear_color_stop(theme::black(0.), 1.),
            ))
    };
    let height = TUCK + LYRICS_TRAY_HEIGHT - PADDING;
    let open = tray.open;
    div()
        .absolute()
        .left(px(PADDING))
        .right(px(PADDING))
        .top(px(PADDING + CARD_HEIGHT - TUCK))
        .h(px(height))
        .rounded_b(px(16.))
        .bg(theme::black(1.))
        .child(
            div()
                .absolute()
                .left_0()
                .right_0()
                .top(px(TUCK))
                .bottom_0()
                .overflow_hidden()
                .children(leaving)
                .child(entering)
                .child(edge(90.).left_0())
                .child(edge(270.).right_0()),
        )
        .when_some(tray.mascot, |this, pose| {
            // half off the tray's bottom left corner, in the window's margin
            this.child(
                div()
                    .absolute()
                    .left(px(-3.))
                    .bottom(px(-6. + f32::from(pose.lift)))
                    .child(pixel_mascot::mascot(pose)),
            )
        })
        .with_animation(
            ("overlay-tray", tray.slide),
            Animation::new(Duration::from_millis(360)).with_easing(ease),
            move |tray, delta| {
                let out = if open { delta } else { 1. - delta };
                tray.top(px(PADDING + CARD_HEIGHT
                    - TUCK
                    - LYRICS_TRAY_HEIGHT * (1. - out)))
                    .opacity(out)
            },
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_lines_hold_at_both_ends() {
        assert_eq!(scroll_offset(100., 0, 4000, 700), 0.);
        assert_eq!(scroll_offset(100., 0, 4000, 2000), -50.);
        assert_eq!(scroll_offset(100., 0, 4000, 3300), -100.);
        assert_eq!(scroll_offset(100., 0, 1000, 500), -50.);
    }

    #[test]
    fn word_progress_sweeps_over_word_timing() {
        let word = LyricWord {
            start_ms: 1000,
            end_ms: 1400,
            text: "hello ".into(),
        };
        assert_eq!(word_progress(&word, 999), 0.);
        assert_eq!(word_progress(&word, 1000), 0.);
        assert_eq!(word_progress(&word, 1200), 0.5);
        assert_eq!(word_progress(&word, 1400), 1.);
        assert_eq!(word_progress(&word, 2000), 1.);
    }

    #[test]
    fn word_placement_mirrors_layout_and_sweep_for_rtl() {
        // LTR: first word at x=10, sweeps left-to-right from 10..30
        assert_eq!(word_placement(10., 100., 0., 40., 0.5, false), (10., 10., 20.));
        // RTL: first word at right edge (10 + 100 - 40 = 70), sweeps right-to-left (90..110)
        assert_eq!(word_placement(10., 100., 0., 40., 0.5, true), (70., 90., 20.));
    }
}
