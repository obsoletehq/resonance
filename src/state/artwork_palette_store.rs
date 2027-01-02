//! Playback-driven artwork background and bright dominant accent extraction.

use std::time::{Duration, Instant};

use gpui::{App, Task};

use super::{
    Notify,
    accent_store::{MONO_ACCENT, Tones, blend_tones},
    apply_theme, field, stored_map,
};
use crate::{
    player::Player,
    storage,
    util::{color, cover, ease},
};

const STORAGE_KEY: &str = "resonance_artwork_palette_v1";
/// Matches `Backdrop`'s requested cover size so both share one image cache entry.
const COVER_SIZE_PX: u32 = 226;
const ACCENT_SWITCH: Duration = Duration::from_millis(1_400);
const ACCENT_STEP: Duration = Duration::from_millis(25);

#[derive(Clone, Copy, Debug)]
struct AccentTransition {
    from: Tones,
    to: Tones,
    started: Instant,
}

impl AccentTransition {
    fn at(&self, now: Instant) -> (Tones, bool) {
        let elapsed = now.saturating_duration_since(self.started);
        if elapsed >= ACCENT_SWITCH {
            return (self.to, false);
        }
        let raw = elapsed.as_secs_f32() / ACCENT_SWITCH.as_secs_f32();
        let eased = ease::cubic_bezier(0.42, 0., 0.58, 1.)(raw);
        (blend_tones(self.from, self.to, eased), true)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExtractedAccent {
    Color(String),
    Mono,
}

/// Resolves the active accent from the artwork palette preference, extracted color, and manual pick.
pub(crate) fn resolve_accent<'a>(
    enabled: bool,
    extracted: Option<&'a ExtractedAccent>,
    manual: &'a str,
) -> &'a str {
    match (enabled, extracted) {
        (true, Some(ExtractedAccent::Color(hex))) => hex.as_str(),
        (true, Some(ExtractedAccent::Mono)) => MONO_ACCENT,
        _ => manual,
    }
}

/// Setting and runtime extraction state for artwork palette background and accents.
pub struct ArtworkPalette {
    enabled: bool,
    cover_url: String,
    extracted: Option<ExtractedAccent>,
    last: Option<(Tones, bool)>,
    transition: Option<AccentTransition>,
    transition_task: Option<Task<()>>,
    load: Option<Task<()>>,
}

global_store!(ArtworkPalette);

impl Default for ArtworkPalette {
    fn default() -> Self {
        Self {
            enabled: false,
            cover_url: String::new(),
            extracted: None,
            last: None,
            transition: None,
            transition_task: None,
            load: None,
        }
    }
}

impl ArtworkPalette {
    pub(super) fn load() -> Self {
        Self {
            enabled: field(&stored_map(STORAGE_KEY), "enabled").unwrap_or(false),
            ..Self::default()
        }
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    pub fn extracted(&self) -> Option<&ExtractedAccent> {
        self.extracted.as_ref()
    }

    /// Returns the currently displayed tones, starting or advancing a smooth transition when
    /// `target` changes within the same light/dark mode. Returns `(tones, animating)`.
    pub(super) fn advance_tones(&mut self, target: Tones, is_dark: bool, now: Instant) -> (Tones, bool) {
        let Some((last_tones, last_is_dark)) = self.last else {
            self.last = Some((target, is_dark));
            self.transition = None;
            return (target, false);
        };
        if last_is_dark != is_dark {
            self.last = Some((target, is_dark));
            self.transition = None;
            return (target, false);
        }
        if let Some(active) = self.transition {
            if active.to == target {
                let (blended, still_going) = active.at(now);
                self.last = Some((blended, is_dark));
                if !still_going {
                    self.transition = None;
                }
                return (blended, still_going);
            }
            let (current, _) = active.at(now);
            self.transition = Some(AccentTransition {
                from: current,
                to: target,
                started: now,
            });
            self.last = Some((current, is_dark));
            return (current, true);
        }
        if target == last_tones {
            return (target, false);
        }
        self.transition = Some(AccentTransition {
            from: last_tones,
            to: target,
            started: now,
        });
        (last_tones, true)
    }

    pub(super) fn snap_tones(&mut self, target: Tones, is_dark: bool) -> (Tones, bool) {
        self.last = Some((target, is_dark));
        self.transition = None;
        self.transition_task = None;
        (target, false)
    }

    pub(super) fn set_transition_task(&mut self, task: Option<Task<()>>) {
        self.transition_task = task;
    }

    pub(super) fn has_transition(&self) -> bool {
        self.transition.is_some()
    }

    pub(super) fn clear_transition(&mut self) {
        self.transition = None;
        self.transition_task = None;
    }

    pub fn set_enabled(&mut self, enabled: bool, cx: &mut impl Notify) {
        if self.enabled == enabled {
            return;
        }
        self.enabled = enabled;
        if !enabled {
            self.load = None;
            self.cover_url.clear();
            self.extracted = None;
        }
        storage::save(STORAGE_KEY, &serde_json::json!({ "enabled": enabled }));
        cx.changed();
    }
}

/// Starts tracking the current track cover to keep the artwork accent up to date.
pub fn init(cx: &mut App) {
    let store = ArtworkPalette::global(cx);
    let player = Player::global(cx);
    cx.observe(&player, |_, cx| sync_cover(cx)).detach();
    cx.observe(&store, |_, cx| sync_cover(cx)).detach();
    sync_cover(cx);
}

fn sync_cover(cx: &mut App) {
    let enabled = ArtworkPalette::global(cx).read(cx).enabled();
    let url = if enabled {
        Player::global(cx)
            .read(cx)
            .current_track()
            .map(|track| track.cover_url().to_owned())
            .unwrap_or_default()
    } else {
        String::new()
    };

    let store = ArtworkPalette::global(cx);
    let (needs_spawn, presence_flipped) = store.update(cx, |state, cx| {
        if state.cover_url == url {
            return (false, false);
        }
        let was_empty = state.cover_url.is_empty();
        let presence_flipped = was_empty != url.is_empty();
        state.cover_url = url.clone();
        state.load = None;
        if url.is_empty() {
            let changed = state.extracted.take().is_some();
            if changed {
                cx.notify();
            }
            return (false, presence_flipped);
        }
        (true, presence_flipped)
    });

    if presence_flipped {
        cx.refresh_windows();
    }

    if !needs_spawn {
        return;
    }

    let request = color::artwork_accent(cover::sized(&url, COVER_SIZE_PX));
    let expected_url = url.clone();
    let task = cx.spawn(async move |cx| {
        let result = request.await;
        cx.update(|cx| {
            ArtworkPalette::global(cx).update(cx, |state, cx| {
                if !state.enabled || state.cover_url != expected_url {
                    return;
                }
                let next = match result {
                    Ok(Some(hex)) => Some(ExtractedAccent::Color(hex)),
                    Ok(None) => Some(ExtractedAccent::Mono),
                    Err(error) => {
                        log::debug!("artwork accent: {error}");
                        state.cover_url.clear();
                        if state.extracted.take().is_some() {
                            cx.notify();
                        }
                        return;
                    }
                };
                if state.extracted != next {
                    state.extracted = next;
                    cx.notify();
                }
            });
        });
    });

    store.update(cx, |state, _| {
        if state.cover_url == url {
            state.load = Some(task);
        }
    });
}

/// Schedules the next accent blend tick while a color transition is active.
pub(super) fn schedule_transition_tick(cx: &mut App) {
    let store = ArtworkPalette::global(cx);
    if !store.read(cx).has_transition() {
        store.update(cx, |state, _| state.set_transition_task(None));
        return;
    }
    let task = cx.spawn(async move |cx| {
        cx.background_executor().timer(ACCENT_STEP).await;
        cx.update(|cx| {
            let active = ArtworkPalette::global(cx).read(cx).has_transition();
            if active {
                apply_theme(cx.window_appearance(), cx);
            }
        });
    });
    store.update(cx, |state, _| state.set_transition_task(Some(task)));
}

/// True when the full-window artwork background should replace the flat canvas and page backdrop.
pub fn has_artwork_background(cx: &App) -> bool {
    let enabled = ArtworkPalette::global(cx).read(cx).enabled();
    enabled
        && Player::global(cx)
            .read(cx)
            .current_track()
            .is_some_and(|track| !track.cover_url().is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_accent_from_artwork_when_enabled_with_fallback() {
        let color = ExtractedAccent::Color("#FF9933".into());
        assert_eq!(resolve_accent(true, Some(&color), "#508BFF"), "#FF9933");
        assert_eq!(
            resolve_accent(true, Some(&ExtractedAccent::Mono), "#508BFF"),
            MONO_ACCENT
        );
        assert_eq!(resolve_accent(true, None, "#508BFF"), "#508BFF");
        assert_eq!(resolve_accent(false, Some(&color), "#508BFF"), "#508BFF");
    }

    #[test]
    fn persists_enabled_toggle_and_clears_extracted_when_disabled() {
        super::super::test_data_dir();
        let mut store = ArtworkPalette::default();
        assert!(!store.enabled());
        store.set_enabled(true, &mut ());
        assert!(store.enabled());
        assert!(ArtworkPalette::load().enabled());

        store.extracted = Some(ExtractedAccent::Color("#FF9933".into()));
        store.cover_url = "https://example.com/cover.jpg".into();
        store.set_enabled(false, &mut ());
        assert!(!store.enabled());
        assert!(store.extracted().is_none());
        assert!(store.cover_url.is_empty());
        assert!(!ArtworkPalette::load().enabled());
    }

    #[test]
    fn smoothly_transitions_accent_tones_and_retargets_mid_flight() {
        let mut store = ArtworkPalette::default();
        let now = Instant::now();
        let a = Tones {
            fill: 0x2080ff,
            text: 0x2080ff,
            ink: 0x10140d,
        };
        let b = Tones {
            fill: 0xff8020,
            text: 0xff8020,
            ink: 0x10140d,
        };
        let c = Tones {
            fill: 0x20ff80,
            text: 0x20ff80,
            ink: 0x10140d,
        };
        assert_eq!(store.advance_tones(a, true, now), (a, false));
        assert_eq!(store.advance_tones(b, true, now), (a, true));

        let (mid, going) = store.advance_tones(b, true, now + Duration::from_millis(700));
        assert!(going);
        assert_ne!(mid, a);
        assert_ne!(mid, b);

        // Retargeting mid-flight starts from `mid`, not from `a` or `b`.
        let (retargeted, going) = store.advance_tones(c, true, now + Duration::from_millis(700));
        assert!(going);
        assert_eq!(retargeted, mid);

        let (done, going) = store.advance_tones(c, true, now + Duration::from_millis(2_500));
        assert!(!going);
        assert_eq!(done, c);

        // Theme polarity flip snaps immediately instead of blending white into black.
        assert_eq!(store.advance_tones(a, false, now + Duration::from_millis(2_600)), (a, false));

        // Manual accent changes when disabled snap immediately and clear any in-flight transition.
        assert_eq!(store.advance_tones(b, false, now + Duration::from_millis(2_700)), (a, true));
        assert!(store.has_transition());
        assert_eq!(store.snap_tones(c, false), (c, false));
        assert!(!store.has_transition());
    }
}
