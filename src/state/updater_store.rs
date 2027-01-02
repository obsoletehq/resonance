//! Port of `updater/store/updaterStore.ts`, fed by the GitHub releases (`crate::updates`).

use std::{path::PathBuf, time::Duration};

use futures::{StreamExt as _, channel::mpsc};
use gpui::{App, AppContext as _, Context, EventEmitter, Task};

use super::Notify;
use crate::{
    i18n, runtime, storage,
    updates::{self, Update, UpdateError},
};

const DISMISSED_KEY: &str = "updater-dismissed-version";
const FIRST_CHECK: Duration = Duration::from_secs(10);
const CHECK_EVERY: Duration = Duration::from_secs(6 * 60 * 60);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum UpdaterStatus {
    #[default]
    Idle,
    Checking,
    Available,
    Downloading,
    Downloaded,
    Installing,
    Error,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct DownloadProgress {
    /// Whole percents.
    pub percent: u64,
    pub transferred: u64,
    pub total: u64,
}

impl DownloadProgress {
    fn new(transferred: u64, total: u64) -> Self {
        Self {
            percent: (transferred * 100).checked_div(total).unwrap_or(0).min(100),
            transferred,
            total,
        }
    }
}

/// What a check asked for by the listener found, besides an update.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpdaterEvent {
    UpToDate,
}

/// The app updater.
#[derive(Default)]
pub struct Updater {
    pub status: UpdaterStatus,
    pub update_info: Option<Update>,
    pub is_dialog_open: bool,
    pub download_progress: Option<DownloadProgress>,
    pub error: Option<String>,
    pub dismissed_version: Option<String>,
    /// The checked update beside the executable, and the executable it replaces.
    downloaded: Option<(PathBuf, PathBuf)>,
    /// The running check or download; dropping it stops the work.
    work: Option<Task<()>>,
    _timer: Option<Task<()>>,
}

global_store!(Updater);

impl EventEmitter<UpdaterEvent> for Updater {}

pub(super) fn init(cx: &mut App) {
    let updater = super::install(
        Updater {
            dismissed_version: storage::load(DISMISSED_KEY),
            ..Default::default()
        },
        cx,
    );
    // a build under development must not be replaced by a release behind the developer's back
    if cfg!(debug_assertions) {
        return;
    }
    updater.update(cx, |this, cx| {
        this._timer = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(FIRST_CHECK).await;
            while this.update(cx, |this, cx| this.check(false, cx)).is_ok() {
                cx.background_executor().timer(CHECK_EVERY).await;
            }
        }));
    });
}

impl Updater {
    /// Checks at the listener's request: says so when there is nothing new.
    pub fn check_for_updates(&mut self, cx: &mut Context<Self>) {
        self.check(true, cx);
    }

    fn check(&mut self, asked: bool, cx: &mut Context<Self>) {
        match self.status {
            UpdaterStatus::Checking | UpdaterStatus::Downloading | UpdaterStatus::Installing => {
                return;
            }
            // an update already on offer or downloaded stays as it is on background checks
            UpdaterStatus::Available | UpdaterStatus::Downloaded if !asked => return,
            UpdaterStatus::Idle
            | UpdaterStatus::Available
            | UpdaterStatus::Downloaded
            | UpdaterStatus::Error => {}
        }
        self.status = UpdaterStatus::Checking;
        self.error = None;
        cx.notify();
        self.work = Some(cx.spawn(async move |this, cx| {
            let Ok(answer) = runtime::io(updates::check()).await else {
                return;
            };
            let _ = this.update(cx, |this, cx| this.checked(answer, asked, cx));
        }));
    }

    fn checked(
        &mut self,
        answer: Result<Option<Update>, UpdateError>,
        asked: bool,
        cx: &mut Context<Self>,
    ) {
        self.status = UpdaterStatus::Idle;
        match answer {
            Ok(Some(update)) => {
                let skipped = self.dismissed_version.as_ref() == Some(&update.version);
                if asked || !skipped {
                    let cached = std::env::current_exe().ok().and_then(|executable| {
                        updates::downloaded_path(&update, &executable)
                            .map(|downloaded| (downloaded, executable))
                    });
                    self.update_info = Some(update);
                    self.is_dialog_open = true;
                    if let Some((downloaded, executable)) = cached {
                        self.downloaded = Some((downloaded, executable));
                        self.status = UpdaterStatus::Downloaded;
                    } else {
                        self.downloaded = None;
                        self.status = UpdaterStatus::Available;
                    }
                }
            }
            Ok(None) => {
                self.update_info = None;
                self.downloaded = None;
                if asked {
                    cx.emit(UpdaterEvent::UpToDate);
                }
            }
            Err(error) if asked => self.fail(&error),
            Err(error) => log::info!("update check: {error}"),
        }
        cx.notify();
    }

    fn fail(&mut self, error: &UpdateError) {
        log::warn!("update: {error}");
        self.status = UpdaterStatus::Error;
        self.download_progress = None;
        self.error = Some(i18n::t(error.message_key()).to_string());
    }

    /// Downloads the offered update.
    pub fn download(&mut self, cx: &mut Context<Self>) {
        let Some(update) = self.update_info.clone() else {
            return;
        };
        self.is_dialog_open = false;
        if matches!(
            self.status,
            UpdaterStatus::Downloading | UpdaterStatus::Downloaded | UpdaterStatus::Installing
        ) {
            cx.notify();
            return;
        }
        let executable = match std::env::current_exe() {
            Ok(path) => path,
            Err(error) => {
                self.fail(&UpdateError::Install(error));
                cx.notify();
                return;
            }
        };
        if let Some(downloaded) = updates::downloaded_path(&update, &executable) {
            self.status = UpdaterStatus::Downloaded;
            self.downloaded = Some((downloaded, executable));
            self.download_progress = None;
            cx.notify();
            return;
        }
        self.status = UpdaterStatus::Downloading;
        self.download_progress = None;
        cx.notify();
        let (sender, mut steps) = mpsc::unbounded();
        let target = executable.clone();
        let mut last = None;
        let download = runtime::io(async move {
            updates::download(&update, &target, |transferred, total| {
                let step = DownloadProgress::new(transferred, total);
                if last != Some(step.percent) {
                    last = Some(step.percent);
                    let _ = sender.unbounded_send(step);
                }
            })
            .await
        });
        self.work = Some(cx.spawn(async move |this, cx| {
            // the sender goes away with the download
            while let Some(step) = steps.next().await {
                let _ = this.update(cx, |this, cx| {
                    this.download_progress = Some(step);
                    cx.notify();
                });
            }
            let Ok(answer) = download.await else { return };
            let _ = this.update(cx, |this, cx| {
                match answer {
                    Ok(downloaded) => {
                        this.status = UpdaterStatus::Downloaded;
                        this.downloaded = Some((downloaded, executable));
                    }
                    Err(error) => this.fail(&error),
                }
                cx.notify();
            });
        }));
    }

    /// Puts the downloaded update in place and starts it.
    pub fn install(&mut self, cx: &mut Context<Self>) {
        if self.status == UpdaterStatus::Installing {
            return;
        }
        let Some((downloaded, executable)) = self.downloaded.take() else {
            return;
        };
        self.is_dialog_open = false;
        self.status = UpdaterStatus::Installing;
        self.error = None;
        cx.notify();
        let downloaded_for_task = downloaded.clone();
        let executable_for_task = executable.clone();
        let install = runtime::io(async move {
            tokio::task::spawn_blocking(move || {
                updates::install(&downloaded_for_task, &executable_for_task)
            })
            .await
            .map_err(|error| UpdateError::Install(std::io::Error::other(error)))?
        });
        self.work = Some(cx.spawn(async move |this, cx| {
            let Ok(answer) = install.await else { return };
            let _ = this.update(cx, |this, cx| {
                this.work = None;
                this.finish_install(answer, downloaded, executable, cx);
            });
        }));
    }

    fn finish_install(
        &mut self,
        answer: Result<(), UpdateError>,
        downloaded: PathBuf,
        executable: PathBuf,
        cx: &mut Context<Self>,
    ) {
        match answer {
            Ok(()) => {
                self.status = UpdaterStatus::Idle;
                storage::flush();
                let target = updates::restart_path(&executable);
                #[cfg(target_os = "macos")]
                match updates::relaunch(&target) {
                    Ok(()) => {
                        cx.quit();
                        std::thread::spawn(|| {
                            std::thread::sleep(Duration::from_secs(2));
                            log::warn!(
                                "cx.quit() did not terminate within 2s after update install; forcing exit(0)"
                            );
                            std::process::exit(0);
                        });
                    }
                    Err(error) => self.fail(&error),
                }
                #[cfg(not(target_os = "macos"))]
                {
                    cx.set_restart_path(target);
                    cx.restart();
                }
            }
            Err(error) => {
                if downloaded.is_file() {
                    self.downloaded = Some((downloaded, executable));
                }
                self.fail(&error);
            }
        }
        cx.notify();
    }

    /// Offers this version no more, unless the listener checks by hand.
    pub fn skip_update(&mut self, cx: &mut impl Notify) {
        self.dismissed_version = self.update_info.as_ref().map(|info| info.version.clone());
        storage::save(DISMISSED_KEY, &self.dismissed_version);
        self.is_dialog_open = false;
        if matches!(
            self.status,
            UpdaterStatus::Available | UpdaterStatus::Downloaded
        ) {
            self.status = UpdaterStatus::Idle;
        }
        cx.changed();
    }

    /// Closes the offer or downloaded prompt while keeping any cached download on disk.
    pub fn close_dialog(&mut self, cx: &mut impl Notify) {
        self.is_dialog_open = false;
        if self.status == UpdaterStatus::Downloaded {
            self.status = UpdaterStatus::Idle;
        }
        cx.changed();
    }

    /// Clears a shown error without deleting any cached download on disk.
    pub fn clear_error(&mut self, cx: &mut impl Notify) {
        if self.status == UpdaterStatus::Error {
            self.status = UpdaterStatus::Idle;
        }
        self.error = None;
        cx.changed();
    }

    /// Stops a download and drops what it left.
    pub fn reset(&mut self, cx: &mut impl Notify) {
        if let Some((downloaded, _)) = self.downloaded.take()
            && let Err(error) = updates::remove(&downloaded)
        {
            log::warn!("the update stays on the disk: {error}");
        }
        self.status = UpdaterStatus::Idle;
        self.update_info = None;
        self.is_dialog_open = false;
        self.download_progress = None;
        self.error = None;
        self.work = None;
        cx.changed();
    }
}

#[cfg(test)]
mod tests;
