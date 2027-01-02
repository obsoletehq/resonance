//! Persisted UI font preference, background Google Fonts installs, and process-wide specimen cache.

use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    fs,
    io::Write as _,
    path::{Component, Path, PathBuf},
};

use anyhow::{Context as _, Result, ensure};
use gpui::{App, Context, SharedString, Task};
use serde::{Deserialize, Serialize};

use super::{Notify, google_fonts};
use crate::{
    i18n::t_with,
    runtime, storage,
    ui::{ToastOptions, ToastVariant, show_toast},
    util::sha256::Sha256,
};

const STORAGE_KEY: &str = "resonance_font_v1";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstalledFont {
    pub family: String,
    pub category: String,
    pub weights: Vec<u16>,
    pub files: Vec<String>,
}

#[derive(Default, Serialize, Deserialize)]
struct PersistedFonts {
    #[serde(default)]
    active: Option<String>,
    #[serde(default)]
    installed: Vec<InstalledFont>,
}

struct PreparedInstall {
    weights: Vec<u16>,
    rel_paths: Vec<String>,
    raw_bytes: Vec<Cow<'static, [u8]>>,
    dir: PathBuf,
}

/// Active UI font (`None` = bundled Default), installed Google Fonts, and shared preview/install state.
#[derive(Default)]
pub struct FontPrefs {
    active: Option<String>,
    installed: Vec<InstalledFont>,
    loaded_families: HashSet<String>,
    previews_loaded: HashMap<String, SharedString>,
    previews_failed: HashSet<String>,
    installing: HashSet<String>,
    install_tasks: HashMap<String, Task<()>>,
}

global_store!(FontPrefs);

pub fn fonts_root() -> PathBuf {
    storage::data_dir().join("fonts")
}

/// Deterministic, traversal-safe directory name for a font family.
pub fn font_dir_name(family: &str) -> String {
    let mut slug = String::new();
    let mut last_dash = false;
    for ch in family.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            last_dash = false;
        } else if !last_dash && !slug.is_empty() {
            slug.push('-');
            last_dash = true;
        }
    }
    let slug = slug.trim_matches('-');
    let prefix = if slug.is_empty() { "font" } else { slug };
    let truncated: String = prefix.chars().take(40).collect();
    let mut hasher = Sha256::new();
    hasher.update(family.as_bytes());
    let digest = hasher.finalize_hex();
    format!("{truncated}-{}", &digest[..8])
}

fn is_safe_relative(rel: &str) -> bool {
    let path = Path::new(rel);
    !rel.is_empty()
        && !rel.contains('\\')
        && !path.is_absolute()
        && path
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
}

pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let temp = storage::unique_temp(path);
    let result = fs::File::create(&temp).and_then(|mut file| {
        file.write_all(bytes)?;
        file.sync_all()
    });
    match result {
        Ok(()) => match fs::rename(&temp, path) {
            Ok(()) => Ok(()),
            Err(error) => {
                let _ = fs::remove_file(&temp);
                Err(error)
            }
        },
        Err(error) => {
            let _ = fs::remove_file(&temp);
            Err(error)
        }
    }
}

fn write_font_files(family: &str, files: Vec<(u16, Vec<u8>)>) -> Result<PreparedInstall> {
    ensure!(!files.is_empty(), "no font files to install");
    let dir_name = font_dir_name(family);
    let dir = fonts_root().join(&dir_name);
    let staging = storage::unique_temp(&dir);
    fs::create_dir_all(&staging).context("create font staging directory")?;
    let mut weights = Vec::with_capacity(files.len());
    let mut rel_paths = Vec::with_capacity(files.len());
    let mut raw_bytes = Vec::with_capacity(files.len());
    for (weight, bytes) in files {
        let file_name = format!("{weight}.ttf");
        if let Err(error) = write_atomic(&staging.join(&file_name), &bytes) {
            let _ = fs::remove_dir_all(&staging);
            return Err(error).context("write font file");
        }
        weights.push(weight);
        rel_paths.push(format!("{dir_name}/{file_name}"));
        raw_bytes.push(Cow::Owned(bytes));
    }
    let backup = dir.exists().then(|| storage::unique_temp(&dir));
    if let Some(backup) = &backup
        && let Err(error) = fs::rename(&dir, backup)
    {
        let _ = fs::remove_dir_all(&staging);
        return Err(error).context("backup existing font directory");
    }
    if let Err(error) = fs::rename(&staging, &dir) {
        if let Some(backup) = &backup {
            let _ = fs::rename(backup, &dir);
        }
        let _ = fs::remove_dir_all(&staging);
        return Err(error).context("commit font directory");
    }
    if let Some(backup) = backup {
        let _ = fs::remove_dir_all(backup);
    }
    weights.sort_unstable();
    weights.dedup();
    Ok(PreparedInstall {
        weights,
        rel_paths,
        raw_bytes,
        dir,
    })
}

fn remove_font_dir(entry: &InstalledFont) {
    let root = fonts_root();
    let dir_name = entry
        .files
        .first()
        .and_then(|rel| rel.split('/').next())
        .filter(|name| is_safe_relative(name))
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| font_dir_name(&entry.family));
    let dir = root.join(dir_name);
    if dir.is_dir()
        && let Err(error) = fs::remove_dir_all(&dir)
    {
        log::warn!("failed to remove font directory {}: {error}", dir.display());
    }
}

fn read_font_bytes(entry: &InstalledFont) -> Result<Vec<Cow<'static, [u8]>>> {
    let root = fonts_root();
    let mut loaded = Vec::with_capacity(entry.files.len());
    for rel in &entry.files {
        ensure!(is_safe_relative(rel), "unsafe font path: {rel}");
        let bytes = fs::read(root.join(rel)).with_context(|| format!("read font file {rel}"))?;
        loaded.push(Cow::Owned(bytes));
    }
    ensure!(!loaded.is_empty(), "font entry has no files");
    Ok(loaded)
}

impl FontPrefs {
    pub(super) fn load() -> Self {
        let Some(persisted) = storage::load::<PersistedFonts>(STORAGE_KEY) else {
            return Self::default();
        };
        let installed: Vec<InstalledFont> = persisted
            .installed
            .into_iter()
            .filter(|entry| {
                !entry.family.trim().is_empty()
                    && !entry.files.is_empty()
                    && entry.files.iter().all(|rel| is_safe_relative(rel))
            })
            .collect();
        let active = persisted
            .active
            .filter(|name| installed.iter().any(|entry| entry.family == *name));
        Self {
            active,
            installed,
            ..Self::default()
        }
    }

    pub fn active(&self) -> Option<&str> {
        self.active.as_deref()
    }

    pub fn installed(&self) -> &[InstalledFont] {
        &self.installed
    }

    pub fn is_installed(&self, family: &str) -> bool {
        self.installed.iter().any(|entry| entry.family == family)
    }

    pub fn is_loaded(&self, family: &str) -> bool {
        self.loaded_families.contains(family)
    }

    pub fn is_installing(&self, family: &str) -> bool {
        self.installing.contains(family)
    }

    pub fn preview_family(&self, family: &str) -> Option<SharedString> {
        self.previews_loaded.get(family).cloned()
    }

    pub fn needs_preview(&self, family: &str) -> bool {
        !self.previews_loaded.contains_key(family) && !self.previews_failed.contains(family)
    }

    pub fn record_preview(&mut self, family: String, bytes: Vec<u8>, cx: &App) -> bool {
        if self.previews_loaded.contains_key(&family) {
            return false;
        }
        let preview = google_fonts::preview_family_name(&family);
        match cx.text_system().add_fonts(vec![Cow::Owned(bytes)]) {
            Ok(()) => {
                self.previews_loaded.insert(family, preview.into());
                true
            }
            Err(error) => {
                log::debug!("specimen add_fonts failed for {family}: {error}");
                self.previews_failed.insert(family);
                false
            }
        }
    }

    fn persist(&self) {
        let payload = PersistedFonts {
            active: self.active.clone(),
            installed: self.installed.clone(),
        };
        storage::save(STORAGE_KEY, &payload);
    }

    fn register_entry(&mut self, entry: &InstalledFont, cx: &App) -> Result<()> {
        if self.loaded_families.contains(&entry.family) {
            return Ok(());
        }
        let bytes = read_font_bytes(entry)?;
        cx.text_system()
            .add_fonts(bytes)
            .with_context(|| format!("register font {}", entry.family))?;
        self.loaded_families.insert(entry.family.clone());
        Ok(())
    }

    /// Loads only the active installed font at startup; falls back to Default if missing or corrupt.
    pub(super) fn load_active_on_startup(&mut self, cx: &App) {
        let Some(active) = self.active.clone() else {
            return;
        };
        let Some(entry) = self.installed.iter().find(|e| e.family == active).cloned() else {
            self.active = None;
            self.persist();
            return;
        };
        if let Err(error) = self.register_entry(&entry, cx) {
            log::warn!("falling back to default font after failing to load {active}: {error}");
            self.active = None;
            self.persist();
        }
    }

    /// Lazily registers all remaining installed fonts when opening the Font dropdown.
    pub fn ensure_installed_loaded(&mut self, cx: &App) {
        let pending: Vec<InstalledFont> = self
            .installed
            .iter()
            .filter(|entry| !self.loaded_families.contains(&entry.family))
            .cloned()
            .collect();
        for entry in pending {
            if let Err(error) = self.register_entry(&entry, cx) {
                log::warn!("could not load installed font {}: {error}", entry.family);
            }
        }
    }

    pub fn select_default(&mut self, cx: &mut impl Notify) {
        if self.active.is_none() {
            return;
        }
        self.active = None;
        self.persist();
        cx.changed();
    }

    /// Ensures `family` is registered in `cx.text_system()` before selecting it.
    pub fn activate_installed(&mut self, family: &str, cx: &mut Context<Self>) -> Result<()> {
        let entry = self
            .installed
            .iter()
            .find(|e| e.family == family)
            .cloned()
            .context("font is not installed")?;
        self.register_entry(&entry, cx)?;
        if self.active.as_deref() != Some(entry.family.as_str()) {
            self.active = Some(entry.family);
            self.persist();
            cx.changed();
        }
        Ok(())
    }

    /// Downloads and writes a Google Font on the background runtime so UI stays responsive and
    /// installs survive closing or switching Settings tabs.
    pub fn start_install(
        &mut self,
        family: String,
        category: String,
        weights: Vec<u16>,
        cx: &mut Context<Self>,
    ) {
        if self.installing.contains(&family) {
            return;
        }
        self.installing.insert(family.clone());
        let task = cx.spawn({
            let family = family.clone();
            async move |this, cx| {
                let fam = family.clone();
                let prepared = runtime::io(async move {
                    let files = google_fonts::download_family_files(&fam, &weights).await?;
                    tokio::task::spawn_blocking(move || write_font_files(&fam, files))
                        .await
                        .map_err(anyhow::Error::from)?
                })
                .await
                .map_err(anyhow::Error::from)
                .and_then(|res| res);

                let _ = this.update(cx, |this, cx| {
                    this.installing.remove(&family);
                    this.install_tasks.remove(&family);
                    let result = prepared.and_then(|prepared| {
                        if let Err(error) = cx.text_system().add_fonts(prepared.raw_bytes) {
                            let _ = fs::remove_dir_all(&prepared.dir);
                            return Err(error).with_context(|| format!("register font {family}"));
                        }
                        this.finish_install(
                            family.clone(),
                            category,
                            prepared.weights,
                            prepared.rel_paths,
                            cx,
                        );
                        Ok(())
                    });
                    if let Err(error) = result {
                        log::warn!("failed to install font {family}: {error}");
                        show_toast(
                            cx,
                            t_with("settings.font.install_error", &[("family", &family)]),
                            ToastVariant::Error,
                            ToastOptions::default(),
                        );
                        cx.notify();
                    }
                });
            }
        });
        self.install_tasks.insert(family, task);
        cx.notify();
    }

    fn finish_install(
        &mut self,
        family: String,
        category: String,
        weights: Vec<u16>,
        rel_paths: Vec<String>,
        cx: &mut impl Notify,
    ) {
        let entry = InstalledFont {
            family: family.clone(),
            category,
            weights,
            files: rel_paths,
        };
        if let Some(existing) = self.installed.iter_mut().find(|e| e.family == family) {
            *existing = entry;
        } else {
            self.installed.push(entry);
            self.installed.sort_by(|a, b| a.family.cmp(&b.family));
        }
        self.loaded_families.insert(family.clone());
        self.active = Some(family);
        self.persist();
        cx.changed();
    }

    pub fn uninstall(&mut self, family: &str, cx: &mut impl Notify) -> bool {
        let Some(pos) = self.installed.iter().position(|e| e.family == family) else {
            return false;
        };
        let removed = self.installed.remove(pos);
        self.loaded_families.remove(family);
        remove_font_dir(&removed);
        if self.active.as_deref() == Some(family) {
            self.active = None;
        }
        self.persist();
        cx.changed();
        true
    }
}

#[cfg(test)]
mod tests {
    use gpui::{AppContext as _, WindowAppearance};

    use super::*;
    use crate::theme::{ActiveTheme as _, Fonts, Theme, ThemeMode};

    #[test]
    fn sanitizes_font_directory_names_and_rejects_traversal() {
        let name = font_dir_name("../Space Grotesk!");
        assert!(name.starts_with("space-grotesk-"));
        assert!(!name.contains(".."));
        assert!(!name.contains('/'));
        assert!(!is_safe_relative("../evil.ttf"));
        assert!(!is_safe_relative("/abs/font.ttf"));
        assert!(!is_safe_relative(r"inter-12345678\400.ttf"));
        assert!(is_safe_relative("inter-12345678/400.ttf"));
    }

    #[test]
    fn failed_reinstall_preserves_existing_font_directory() {
        super::super::test_data_dir();
        let first = write_font_files("Swap Test", vec![(400, b"original".to_vec())])
            .expect("first write succeeds");
        let file = first.dir.join("400.ttf");
        assert!(write_font_files("Swap Test", Vec::new()).is_err());
        assert_eq!(fs::read(&file).expect("original file intact"), b"original");
        let _ = fs::remove_dir_all(&first.dir);
    }

    #[gpui::test]
    fn installs_persists_activates_and_uninstalls_cleanly(cx: &mut gpui::TestAppContext) {
        super::super::test_data_dir();
        let prepared = write_font_files(
            "Test Sans",
            vec![(400, b"fake400".to_vec()), (700, b"fake700".to_vec())],
        )
        .expect("writes files");
        let dir = prepared.dir.clone();
        assert!(dir.is_dir());

        let entity = cx.new(|_| FontPrefs::default());
        entity.update(cx, |store, cx| {
            store.finish_install(
                "Test Sans".into(),
                "Sans Serif".into(),
                prepared.weights,
                prepared.rel_paths,
                cx,
            );
            assert_eq!(store.active(), Some("Test Sans"));
            assert!(store.is_installed("Test Sans"));

            store.select_default(cx);
            assert_eq!(store.active(), None);
            store.activate_installed("Test Sans", cx).expect("activates");
            assert_eq!(store.active(), Some("Test Sans"));
        });

        let reloaded = FontPrefs::load();
        assert_eq!(reloaded.active(), Some("Test Sans"));
        assert_eq!(reloaded.installed().len(), 1);

        entity.update(cx, |store, cx| {
            assert!(store.uninstall("Test Sans", cx));
            assert_eq!(store.active(), None);
            assert!(!store.is_installed("Test Sans"));
        });
        assert!(!dir.exists());
    }

    #[gpui::test]
    fn missing_active_font_falls_back_to_default(cx: &mut gpui::TestAppContext) {
        super::super::test_data_dir();
        let mut store = FontPrefs::default();
        store.finish_install(
            "Ghost Font".into(),
            "Sans Serif".into(),
            vec![400],
            vec!["ghost-00000000/400.ttf".into()],
            &mut (),
        );
        store.loaded_families.clear();
        cx.update(|cx| store.load_active_on_startup(cx));
        assert_eq!(store.active(), None);
    }

    #[gpui::test]
    fn apply_theme_propagates_all_font_slots_and_reverts_on_default(
        cx: &mut gpui::TestAppContext,
    ) {
        super::super::test_data_dir();
        let fonts = cx.update(|cx| {
            cx.set_global(Theme::resolve(ThemeMode::Dark, WindowAppearance::Dark));
            let fonts = super::super::install(FontPrefs::default(), cx);
            cx.observe(&fonts, |_, cx| {
                super::super::apply_theme(WindowAppearance::Dark, cx)
            })
            .detach();
            super::super::apply_theme(WindowAppearance::Dark, cx);
            assert_eq!(*cx.fonts(), Fonts::default());
            fonts
        });

        fonts.update(cx, |store, cx| {
            store.finish_install(
                "Inter".into(),
                "Sans Serif".into(),
                vec![400],
                vec!["inter-00000000/400.ttf".into()],
                cx,
            );
        });
        cx.read(|cx| {
            assert_eq!(cx.fonts().sans.as_ref(), "Inter");
            assert_eq!(cx.fonts().display.as_ref(), "Inter");
            assert_eq!(cx.fonts().display_tight.as_ref(), "Inter");
            assert_eq!(cx.fonts().heading.as_ref(), "Inter");
            assert_eq!(cx.fonts().wave.as_ref(), "Inter");
            assert_eq!(cx.fonts().mix_label.as_ref(), "Inter");
            assert_eq!(cx.fonts().mix_number.as_ref(), "Inter");
        });

        fonts.update(cx, |store, cx| {
            assert!(store.uninstall("Inter", cx));
        });
        cx.read(|cx| assert_eq!(*cx.fonts(), Fonts::default()));

        fonts.update(cx, |store, cx| {
            store.finish_install(
                "Inter".into(),
                "Sans Serif".into(),
                vec![400],
                vec!["inter-00000000/400.ttf".into()],
                cx,
            );
        });
        fonts.update(cx, |store, cx| store.select_default(cx));
        cx.read(|cx| assert_eq!(*cx.fonts(), Fonts::default()));
    }
}
