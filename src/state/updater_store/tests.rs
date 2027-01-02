use gpui::{AppContext as _, Entity, TestAppContext};

use super::*;

fn updater(cx: &mut TestAppContext) -> Entity<Updater> {
    crate::state::test_data_dir();
    cx.new(|_| Updater::default())
}

fn offer(updater: &Entity<Updater>, version: &str, asked: bool, cx: &mut TestAppContext) -> bool {
    updater.update(cx, |this, cx| {
        this.checked(Ok(Some(Update::sample(version))), asked, cx);
        this.is_dialog_open
    })
}

#[gpui::test]
fn a_skipped_version_is_offered_only_when_asked(cx: &mut TestAppContext) {
    let updater = updater(cx);
    assert!(offer(&updater, "2.3.0", false, cx));
    updater.update(cx, |this, cx| this.skip_update(cx));
    assert!(!offer(&updater, "2.3.0", false, cx));
    assert!(offer(&updater, "2.4.0", false, cx));
    updater.update(cx, |this, cx| this.skip_update(cx));
    assert!(offer(&updater, "2.4.0", true, cx));
}

#[gpui::test]
fn only_a_check_by_hand_reports_a_failure(cx: &mut TestAppContext) {
    let updater = updater(cx);
    let status = |asked, cx: &mut TestAppContext| {
        updater.update(cx, |this, cx| {
            this.checked(Err(UpdateError::Unsupported), asked, cx);
            (this.status, this.error.is_some())
        })
    };
    assert_eq!(status(false, cx), (UpdaterStatus::Idle, false));
    assert_eq!(status(true, cx), (UpdaterStatus::Error, true));
}

#[test]
fn progress_counts_whole_percents() {
    assert_eq!(DownloadProgress::new(1, 3).percent, 33);
    assert_eq!(DownloadProgress::new(5, 0).percent, 0);
    assert_eq!(DownloadProgress::new(9, 8).percent, 100);
}

#[gpui::test]
fn reuses_cached_download_across_checks_and_dismissal(cx: &mut TestAppContext) {
    let updater = updater(cx);
    let executable = std::env::current_exe().unwrap();
    let cached_update = Update::sample_with_size("9.5.0", 7);
    let cached_path = updates::seed_download(&cached_update, &executable, b"payload");

    updater.update(cx, |this, cx| {
        this.checked(Ok(Some(cached_update.clone())), true, cx);
        assert_eq!(this.status, UpdaterStatus::Downloaded);
        assert!(this.is_dialog_open);
        assert_eq!(
            this.downloaded.as_ref().map(|(path, _)| path),
            Some(&cached_path)
        );
    });

    updater.update(cx, |this, cx| {
        this.close_dialog(cx);
        assert_eq!(this.status, UpdaterStatus::Idle);
        assert!(!this.is_dialog_open);
    });
    assert!(cached_path.is_file());

    updater.update(cx, |this, cx| {
        this.checked(Ok(Some(cached_update.clone())), true, cx);
        assert_eq!(this.status, UpdaterStatus::Downloaded);
        assert!(this.is_dialog_open);
    });

    let newer = Update::sample_with_size("9.6.0", 9);
    updater.update(cx, |this, cx| {
        this.checked(Ok(Some(newer)), true, cx);
        assert_eq!(this.status, UpdaterStatus::Available);
        assert!(this.downloaded.is_none());
    });

    let _ = updates::remove(&cached_path);
}

#[gpui::test]
fn download_skips_network_when_already_cached(cx: &mut TestAppContext) {
    let updater = updater(cx);
    let executable = std::env::current_exe().unwrap();
    let cached_update = Update::sample_with_size("9.7.0", 4);
    let cached_path = updates::seed_download(&cached_update, &executable, b"data");

    updater.update(cx, |this, cx| {
        this.status = UpdaterStatus::Available;
        this.update_info = Some(cached_update.clone());
        this.download(cx);
        assert_eq!(this.status, UpdaterStatus::Downloaded);
        assert_eq!(
            this.downloaded.as_ref().map(|(path, _)| path),
            Some(&cached_path)
        );
    });

    let _ = updates::remove(&cached_path);
}

#[gpui::test]
fn install_error_recovery_and_clear_error_handle_cache_state(cx: &mut TestAppContext) {
    let updater = updater(cx);
    let executable = std::env::current_exe().unwrap();
    let cached_update = Update::sample_with_size("9.8.0", 4);
    let cached_path = updates::seed_download(&cached_update, &executable, b"data");

    // Re-entering install while Installing is a no-op and preserves state.
    updater.update(cx, |this, cx| {
        this.status = UpdaterStatus::Installing;
        this.downloaded = Some((cached_path.clone(), executable.clone()));
        this.install(cx);
        assert_eq!(this.status, UpdaterStatus::Installing);
        assert!(this.downloaded.is_some());
    });

    // Transient error with cached file still on disk restores `downloaded`, and `clear_error` keeps it.
    updater.update(cx, |this, cx| {
        this.downloaded = None;
        this.finish_install(
            Err(UpdateError::Install(std::io::Error::other("busy"))),
            cached_path.clone(),
            executable.clone(),
            cx,
        );
        assert_eq!(this.status, UpdaterStatus::Error);
        assert!(this.error.is_some());
        assert_eq!(
            this.downloaded.as_ref().map(|(path, _)| path),
            Some(&cached_path)
        );
        this.clear_error(cx);
        assert_eq!(this.status, UpdaterStatus::Idle);
        assert!(this.error.is_none());
        assert!(cached_path.is_file());
    });

    // Error after corrupt file was deleted does not re-arm `downloaded`.
    let _ = updates::remove(&cached_path);
    updater.update(cx, |this, cx| {
        this.downloaded = None;
        this.finish_install(
            Err(UpdateError::Install(std::io::Error::other("corrupt"))),
            cached_path.clone(),
            executable.clone(),
            cx,
        );
        assert_eq!(this.status, UpdaterStatus::Error);
        assert!(this.downloaded.is_none());
    });
}
