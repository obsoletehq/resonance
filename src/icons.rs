//! Swappable UI icon packs resolved to distinct embedded SVG paths for GPUI's atlas cache.

use std::sync::atomic::{AtomicU8, Ordering};

use gpui::{SharedString, Svg};

use crate::{i18n::t, storage};

const STORAGE_KEY: &str = "resonance_icon_pack_v1";

#[repr(u8)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum IconPack {
    #[default]
    Default = 0,
    Lucide = 1,
    Phosphor = 2,
    FontAwesome = 3,
    Tabler = 4,
    Heroicons = 5,
    MaterialSymbols = 6,
    Remix = 7,
}

impl IconPack {
    pub const ALL: [IconPack; 8] = [
        Self::Default,
        Self::Lucide,
        Self::Phosphor,
        Self::FontAwesome,
        Self::Tabler,
        Self::Heroicons,
        Self::MaterialSymbols,
        Self::Remix,
    ];

    pub fn id(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Lucide => "lucide",
            Self::Phosphor => "phosphor",
            Self::FontAwesome => "fontawesome",
            Self::Tabler => "tabler",
            Self::Heroicons => "heroicons",
            Self::MaterialSymbols => "material-symbols",
            Self::Remix => "remix",
        }
    }

    pub fn label(self) -> SharedString {
        match self {
            Self::Default => t("settings.icon_pack.default"),
            Self::Lucide => "Lucide".into(),
            Self::Phosphor => "Phosphor".into(),
            Self::FontAwesome => "Font Awesome".into(),
            Self::Tabler => "Tabler".into(),
            Self::Heroicons => "Heroicons".into(),
            Self::MaterialSymbols => "Material Symbols".into(),
            Self::Remix => "Remix Icon".into(),
        }
    }

    fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|pack| pack.id() == id)
    }

    fn from_u8(raw: u8) -> Self {
        Self::ALL
            .into_iter()
            .find(|pack| *pack as u8 == raw)
            .unwrap_or(Self::Default)
    }
}

/// Sentinel value indicating `ACTIVE` has not been loaded from storage yet.
const UNLOADED: u8 = u8::MAX;
static ACTIVE: AtomicU8 = AtomicU8::new(UNLOADED);

fn load_stored() -> IconPack {
    storage::load::<String>(STORAGE_KEY)
        .and_then(|id| IconPack::from_id(&id))
        .unwrap_or(IconPack::Default)
}

pub fn pack() -> IconPack {
    let raw = ACTIVE.load(Ordering::Acquire);
    if raw != UNLOADED {
        return IconPack::from_u8(raw);
    }
    let loaded = load_stored();
    match ACTIVE.compare_exchange(UNLOADED, loaded as u8, Ordering::AcqRel, Ordering::Acquire) {
        Ok(_) => loaded,
        Err(actual) => IconPack::from_u8(actual),
    }
}

/// Saves the selected pack; callers refresh windows (`cx.refresh_windows()`).
pub fn set_pack(next: IconPack) {
    ACTIVE.store(next as u8, Ordering::Release);
    storage::save(STORAGE_KEY, &next.id());
}

/// Three representative raw SVG paths for previewing a pack regardless of the active one.
pub fn preview_paths(target: IconPack) -> [&'static str; 3] {
    match target {
        IconPack::Default => [
            "icons/mingcute/home7-fill.svg",
            "icons/mingcute/play-fill.svg",
            "icons/mingcute/heart-fill.svg",
        ],
        IconPack::Lucide => [
            "icons/packs/lucide/home-fill.svg",
            "icons/packs/lucide/play-fill.svg",
            "icons/packs/lucide/heart-fill.svg",
        ],
        IconPack::Phosphor => [
            "icons/packs/phosphor/home-fill.svg",
            "icons/packs/phosphor/play-fill.svg",
            "icons/packs/phosphor/heart-fill.svg",
        ],
        IconPack::FontAwesome => [
            "icons/packs/fontawesome/home-fill.svg",
            "icons/packs/fontawesome/play-fill.svg",
            "icons/packs/fontawesome/heart-fill.svg",
        ],
        IconPack::Tabler => [
            "icons/packs/tabler/home-fill.svg",
            "icons/packs/tabler/play-fill.svg",
            "icons/packs/tabler/heart-fill.svg",
        ],
        IconPack::Heroicons => [
            "icons/packs/heroicons/home-fill.svg",
            "icons/packs/heroicons/play-fill.svg",
            "icons/packs/heroicons/heart-fill.svg",
        ],
        IconPack::MaterialSymbols => [
            "icons/packs/material-symbols/home-fill.svg",
            "icons/packs/material-symbols/play-fill.svg",
            "icons/packs/material-symbols/heart-fill.svg",
        ],
        IconPack::Remix => [
            "icons/packs/remix/home-fill.svg",
            "icons/packs/remix/play-fill.svg",
            "icons/packs/remix/heart-fill.svg",
        ],
    }
}

/// Maps a default UI icon path to its canonical slug. Brand icons and badges return `None`.
pub fn semantic_slug(path: &str) -> Option<&'static str> {
    Some(match path {
        // Navigation & chevrons
        "icons/mingcute/home7-fill.svg" => "home-fill",
        "icons/mingcute/search-line.svg"
        | "icons/mingcute/search2-line.svg"
        | "icons/mingcute/search3-line.svg"
        | "icons/ph/magnifying-glass-bold.svg" => "search",
        "icons/mingcute/search3-fill.svg" => "search-fill",
        "icons/mingcute/bookmarks-fill.svg" => "library-fill",
        "icons/mingcute/settings6-line.svg" => "settings",
        "icons/mingcute/settings4-fill.svg" => "settings-fill",
        "icons/mingcute/left-line.svg" => "chevron-left",
        "icons/mingcute/right-line.svg" => "chevron-right",
        "icons/mingcute/down-line.svg" => "chevron-down",
        "icons/mingcute/arrow-left-line.svg" => "arrow-left",
        "icons/mingcute/back2-line.svg" => "undo",
        "icons/mingcute/external-link-line.svg" => "external-link",
        "icons/mingcute/exit-line.svg" => "exit",
        "icons/player/sidebar-outline.svg" => "panel-right",
        "icons/player/maximize-square3-outline.svg"
        | "icons/solar/maximize-square.svg" => "maximize",

        // Actions
        "icons/lu/lu-plus.svg"
        | "icons/mingcute/add-fill.svg"
        | "icons/mingcute/add-line.svg" => "plus",
        "icons/mingcute/minimize-line.svg" => "minus",
        "icons/mingcute/close-line.svg" | "icons/ph/x-bold.svg" => "close",
        "icons/mingcute/close-circle-fill.svg" => "close-circle-fill",
        "icons/lu/lu-check.svg"
        | "icons/mingcute/check-fill.svg"
        | "icons/mingcute/check-line.svg"
        | "icons/ph/check-bold.svg" => "check",
        "icons/mingcute/check-circle-fill.svg" => "check-circle-fill",
        "icons/lu/lu-copy.svg" | "icons/mingcute/copy-line.svg" => "copy",
        "icons/lu/lu-pencil.svg" => "edit",
        "icons/mingcute/edit2-fill.svg" => "edit-fill",
        "icons/lu/lu-trash2.svg"
        | "icons/mingcute/delete2-line.svg"
        | "icons/solar/trash-bin2.svg" => "trash",
        "icons/lu/lu-eraser.svg" => "eraser",
        "icons/mingcute/refresh1-line.svg" | "icons/mingcute/refresh2-line.svg" => "refresh",
        "icons/mingcute/share-forward-line.svg" => "share",
        "icons/mingcute/share-forward-fill.svg" => "share-fill",
        "icons/mingcute/download2-line.svg" => "download",
        "icons/mingcute/link-line.svg" => "link",
        "icons/lu/lu-arrow-up-narrow-wide.svg" => "sort",
        "icons/mingcute/more1-fill.svg" => "more-horizontal",
        "icons/mingcute/more2-fill.svg" => "more-vertical",
        "icons/mingcute/pin-line.svg" => "pin",
        "icons/basil/pin-solid.svg" | "icons/mingcute/pin-fill.svg" => "pin-fill",
        "icons/mingcute/flag1-line.svg" => "flag",
        "icons/lu/lu-text.svg" => "text-edit",
        "icons/mingcute/eye-line.svg" => "eye",
        "icons/lu/lu-eye-off.svg"
        | "icons/mingcute/eye-close-line.svg"
        | "icons/ph/eye-slash.svg" => "eye-off",
        "icons/mingcute/lock-line.svg" => "lock",
        "icons/lu/lu-heart.svg" | "icons/mingcute/heart-line.svg" => "heart",
        "icons/mingcute/heart-fill.svg" | "icons/player/lu-heart-fill.svg" => "heart-fill",

        // Media & player
        "icons/solar/play.svg" => "play",
        "icons/mingcute/play-fill.svg" | "icons/player/morph-play.svg" => "play-fill",
        "icons/mingcute/play-circle-fill.svg" => "play-circle-fill",
        "icons/mingcute/pause-fill.svg" | "icons/player/morph-pause.svg" => "pause-fill",
        "icons/player/skip-next-bold.svg" | "icons/solar/skip-next.svg" => "skip-next",
        "icons/player/skip-previous-bold.svg" | "icons/solar/skip-previous.svg" => "skip-prev",
        "icons/mingcute/fast-forward-line.svg" => "fast-forward",
        "icons/mingcute/fast-rewind-line.svg" => "fast-rewind",
        "icons/lu/lu-step-forward.svg" => "step-forward",
        "icons/lu/lu-shuffle.svg"
        | "icons/player/shuffle-outline.svg"
        | "icons/solar/shuffle.svg" => "shuffle",
        "icons/player/repeat-outline.svg" | "icons/solar/repeat.svg" => "repeat",
        "icons/player/repeat-one-outline.svg" | "icons/solar/repeat-one.svg" => "repeat-one",
        "icons/player/volume-loud-outline.svg" | "icons/solar/volume-loud.svg" => "volume-high",
        "icons/player/volume-small-outline.svg" | "icons/solar/volume-small.svg" => "volume-low",
        "icons/player/volume-cross-outline.svg" | "icons/solar/volume-cross.svg" => "volume-mute",
        "icons/player/morph-volume-high.svg" => "volume-high-fill",
        "icons/player/morph-volume-low.svg" => "volume-low-fill",
        "icons/player/morph-volume-mute.svg" => "volume-mute-fill",
        "icons/player/tuning2-outline.svg" => "sliders",
        "icons/player/tuning2-bold.svg" => "sliders-fill",
        "icons/player/playback-speed-outline.svg" => "speed",
        "icons/player/playback-speed-bold.svg" => "speed-fill",
        "icons/mingcute/music2-line.svg" | "icons/solar/music-note.svg" => "music",
        "icons/mingcute/music-fill.svg" | "icons/mingcute/music2-fill.svg" => "music-fill",
        "icons/mingcute/album2-line.svg" => "album",
        "icons/mingcute/album-fill.svg" => "album-fill",
        "icons/mingcute/playlist-line.svg" => "playlist",
        "icons/mingcute/playlist-fill.svg" | "icons/mingcute/playlist2-fill.svg" => "playlist-fill",
        "icons/lu/lu-list-plus.svg" => "list-plus",
        "icons/lu/lu-radio.svg" => "radio",
        "icons/mingcute/headphone-line.svg" => "headphones",
        "icons/mingcute/mic-line.svg" => "mic",
        "icons/mingcute/file-music-line.svg" => "file-music",

        // Files, folders & images
        "icons/mingcute/folder-open-line.svg" => "folder-open",
        "icons/lu/lu-folder-plus.svg" | "icons/mingcute/new-folder-line.svg" => "folder-plus",
        "icons/mingcute/folder-check-fill.svg" => "folder-check-fill",
        "icons/lu/lu-image-plus.svg" => "image-plus",
        "icons/lu/lu-image-off.svg" => "image-off",
        "icons/mingcute/camera-line.svg" => "camera",

        // Users & social
        "icons/mingcute/user1-line.svg" => "user",
        "icons/fa/fa-user.svg"
        | "icons/mingcute/user2-fill.svg"
        | "icons/mingcute/user3-fill.svg" => "user-fill",
        "icons/lu/lu-user-x.svg" | "icons/ph/user-minus-bold.svg" => "user-minus",
        "icons/mingcute/user-question-fill.svg" => "user-question-fill",
        "icons/mingcute/group2-fill.svg" | "icons/ph/users-bold.svg" => "users-fill",

        // Layout, status & misc
        "icons/mingcute/grid-line.svg" => "grid",
        "icons/mingcute/grid-fill.svg" => "grid-fill",
        "icons/mingcute/list-check-line.svg" => "list-check",
        "icons/mingcute/list-check-fill.svg" => "list-check-fill",
        "icons/mingcute/alert-line.svg" => "alert",
        "icons/mingcute/information-line.svg" | "icons/solar/info-circle.svg" => "info",
        "icons/solar/question-circle.svg" => "help",
        "icons/mingcute/time-line.svg" => "clock",
        "icons/mingcute/wifi-off-line.svg" => "wifi-off",
        "icons/lu/lu-activity.svg" => "activity",
        "icons/mingcute/sparkles-fill.svg" => "sparkles-fill",
        "icons/solar/palette.svg" => "palette",
        "icons/solar/database.svg" => "database",
        "icons/mingcute/keyboard-fill.svg" => "keyboard-fill",
        "icons/solar/book2.svg" => "book",
        "icons/solar/widget5.svg" => "widget",
        "icons/ph/tray-bold.svg" => "inbox",

        _ => return None,
    })
}

pub fn resolve_for(target: IconPack, path: impl Into<SharedString>) -> SharedString {
    let path = path.into();
    if target == IconPack::Default {
        return path;
    }
    match semantic_slug(&path) {
        Some(slug) => SharedString::from(format!("icons/packs/{}/{slug}.svg", target.id())),
        None => path,
    }
}

/// Resolves an icon path for the active icon pack.
pub fn resolve(path: impl Into<SharedString>) -> SharedString {
    resolve_for(pack(), path)
}

/// Builds a GPUI `Svg` routed through the active icon pack.
pub fn svg(path: impl Into<SharedString>) -> Svg {
    gpui::svg().path(resolve(path))
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeSet, fs, path::Path};

    use regex::Regex;

    use super::*;
    use crate::assets::Assets;

    const BRAND_ICONS: [&str; 7] = [
        "icons/mingcute/discord-fill.svg",
        "icons/mingcute/discord-line.svg",
        "icons/mingcute/github-fill.svg",
        "icons/mingcute/listenbrainz-fill.svg",
        "icons/mingcute/youtube-fill.svg",
        "icons/mingcute/youtube-line.svg",
        "icons/player/soundcloud.svg",
    ];

    fn collect_src_icon_paths() -> BTreeSet<String> {
        let re = Regex::new(r"icons/[a-zA-Z0-9_./-]+\.svg").unwrap();
        let mut found = BTreeSet::new();
        let mut stack = vec![Path::new("src").to_path_buf()];
        while let Some(dir) = stack.pop() {
            for entry in fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    stack.push(path);
                } else if path.extension().and_then(|s| s.to_str()) == Some("rs") {
                    if path.ends_with("src/icons.rs") {
                        continue;
                    }
                    let text = fs::read_to_string(&path).unwrap();
                    for matched in re.find_iter(&text) {
                        found.insert(matched.as_str().to_owned());
                    }
                }
            }
        }
        found
    }

    #[test]
    fn every_source_ui_icon_resolves_to_an_embedded_asset_in_every_pack() {
        let src_icons = collect_src_icon_paths();
        assert!(!src_icons.is_empty());
        for icon in &src_icons {
            if BRAND_ICONS.contains(&icon.as_str()) {
                assert_eq!(semantic_slug(icon), None, "brand icon mapped: {icon}");
                continue;
            }
            assert!(
                semantic_slug(icon).is_some(),
                "unmapped UI icon in src/: {icon}"
            );
            for target in IconPack::ALL {
                let resolved = resolve_for(target, icon.clone());
                assert!(
                    Assets::get(&resolved).is_some(),
                    "missing asset {resolved} for pack {target:?} (from {icon})"
                );
            }
        }
    }

    #[test]
    fn brand_and_badge_icons_pass_through_unchanged() {
        for target in IconPack::ALL {
            for brand in BRAND_ICONS {
                assert_eq!(resolve_for(target, brand).as_ref(), brand);
            }
            let badge = "icons/badge/owner.svg";
            assert_eq!(resolve_for(target, badge).as_ref(), badge);
        }
    }

    #[test]
    fn all_pack_svgs_are_valid_and_normalized_for_gpui() {
        let pack_svgs: Vec<_> = Assets::iter()
            .filter(|name| name.starts_with("icons/packs/") && name.ends_with(".svg"))
            .collect();
        assert!(pack_svgs.len() >= 7 * 100);
        for name in pack_svgs {
            let file = Assets::get(&name).unwrap();
            let text = std::str::from_utf8(&file.data).unwrap();
            assert!(text.contains("<svg"), "{name} missing <svg");
            assert!(
                !text.contains("currentColor"),
                "{name} still contains currentColor"
            );
        }
    }

    #[test]
    fn preview_paths_exist_for_every_pack() {
        for target in IconPack::ALL {
            for path in preview_paths(target) {
                assert!(Assets::get(path).is_some(), "missing preview {path}");
            }
        }
    }

    #[test]
    fn toggle_icon_pairs_are_visually_distinct_in_every_pack() {
        let pairs = [
            ("icons/mingcute/heart-line.svg", "icons/mingcute/heart-fill.svg"),
            ("icons/player/repeat-outline.svg", "icons/player/repeat-one-outline.svg"),
            ("icons/player/volume-small-outline.svg", "icons/player/volume-loud-outline.svg"),
            ("icons/player/morph-volume-low.svg", "icons/player/morph-volume-high.svg"),
            ("icons/lu/lu-image-off.svg", "icons/lu/lu-image-plus.svg"),
        ];
        for target in IconPack::ALL {
            for (a, b) in pairs {
                let path_a = resolve_for(target, a);
                let path_b = resolve_for(target, b);
                let bytes_a = Assets::get(&path_a).unwrap().data;
                let bytes_b = Assets::get(&path_b).unwrap().data;
                assert_ne!(
                    bytes_a.as_ref(),
                    bytes_b.as_ref(),
                    "{target:?} has identical SVG bytes for {a} ({path_a}) and {b} ({path_b})"
                );
            }
        }
    }

    #[test]
    fn set_pack_updates_active_state_and_persists_to_storage() {
        let previous = pack();
        set_pack(IconPack::Lucide);
        assert_eq!(pack(), IconPack::Lucide);
        assert_eq!(load_stored(), IconPack::Lucide);
        ACTIVE.store(UNLOADED, Ordering::Relaxed);
        assert_eq!(pack(), IconPack::Lucide);
        set_pack(previous);
    }
}
