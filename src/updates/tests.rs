use super::*;

fn release(tag: &str, files: &[&str]) -> Release {
    let assets = if files.is_empty() {
        Vec::new()
    } else {
        files
            .iter()
            .copied()
            .chain(std::iter::once(CHECKSUMS_ASSET))
            .map(|name| Asset {
                name: name.to_owned(),
                browser_download_url: format!("https://example.com/{tag}/{name}"),
                size: 0,
            })
            .collect()
    };
    Release {
        tag_name: tag.to_owned(),
        body: Some("Notes".to_owned()),
        draft: false,
        assets,
    }
}

fn resonance(version: &str) -> Release {
    let file = windows_file_name(version);
    release(&format!("resonance-v{version}"), &[&file])
}

fn legacy(version: &str) -> Release {
    let file = legacy_windows_file_name(version);
    release(&format!("liner-v{version}"), &[&file])
}

fn find(releases: Vec<Release>) -> Option<Update> {
    newest(releases, &Version::new(2, 2, 0), windows_file_name, |v| {
        Some(legacy_windows_file_name(v))
    })
}

#[test]
fn non_windows_ignores_legacy_windows_only_release() {
    let found = newest(
        vec![legacy("2.3.0")],
        &Version::new(2, 2, 0),
        |v| format!("Resonance_{v}_macos-arm64.dmg"),
        |_| None,
    );
    assert_eq!(found, None);
}

#[test]
fn parses_sha256sums_and_rejects_untrusted_hosts() {
    let hash = "a".repeat(64);
    let sums = format!("{hash}  Resonance_2.5.0_macos-arm64.dmg\n");
    assert_eq!(
        parse_expected_sha256(&sums, "Resonance_2.5.0_macos-arm64.dmg").as_deref(),
        Some(hash.as_str())
    );
    assert_eq!(parse_expected_sha256(&sums, "other.dmg"), None);
    assert!(check_url("https://github.com/obsoletehq/resonance/releases").is_ok());
    assert!(check_url("https://evil.example.com/update.dmg").is_err());
    assert!(check_url("http://github.com/obsoletehq/resonance/releases").is_err());

    let mut without_sums = resonance("2.6.0");
    without_sums.assets.retain(|a| a.name != CHECKSUMS_ASSET);
    assert_eq!(find(vec![without_sums]), None);
}

#[test]
fn takes_the_newest_release_of_this_player() {
    let update = find(vec![
        resonance("2.3.0"),
        resonance("2.10.0"),
        resonance("2.9.1"),
    ])
    .unwrap();
    assert_eq!(update.version, "2.10.0");
    assert_eq!(
        update.url,
        "https://example.com/resonance-v2.10.0/Resonance_2.10.0_x64.exe"
    );
}

#[test]
fn reads_legacy_releases() {
    let update = find(vec![legacy("2.3.0")]).unwrap();
    assert_eq!(update.version, "2.3.0");
    assert_eq!(
        update.url,
        "https://example.com/liner-v2.3.0/Liner_2.3.0_x64.exe"
    );
}

#[test]
fn prefers_a_newer_resonance_release_over_a_legacy_one() {
    let update = find(vec![legacy("2.4.0"), resonance("2.5.0")]).unwrap();
    assert_eq!(update.version, "2.5.0");
    assert_eq!(
        update.url,
        "https://example.com/resonance-v2.5.0/Resonance_2.5.0_x64.exe"
    );
}

#[test]
fn ignores_other_apps_and_old_versions() {
    let files = ["Resonance_9.0.0_x64.exe"];
    assert_eq!(
        find(vec![
            release("v9.0.0", &files),
            release("mobile-v9.0.0", &files),
            release("resonance-vnext", &files),
            resonance("2.2.0"),
            resonance("2.1.9"),
        ]),
        None
    );
}

#[test]
fn ignores_drafts_and_unfinished_releases() {
    let mut draft = resonance("3.0.0");
    draft.draft = true;
    let without_files = release("resonance-v2.9.0", &[]);
    assert_eq!(find(vec![draft, without_files]), None);
}

fn folder(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("resonance-updates-{name}-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn replaces_the_executable_and_keeps_the_old_one_aside() {
    let dir = folder("install");
    let executable = dir.join("resonance.exe");
    let downloaded = beside(&executable, "new");
    let previous = beside(&executable, "old");
    fs::write(&executable, "current").unwrap();
    fs::write(&downloaded, "next").unwrap();
    fs::write(&previous, "older").unwrap();

    install_file(&downloaded, &executable).unwrap();

    assert_eq!(fs::read_to_string(&executable).unwrap(), "next");
    assert_eq!(fs::read_to_string(&previous).unwrap(), "current");
    assert!(!downloaded.exists());
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_missing_update_leaves_the_executable_alone() {
    let dir = folder("missing");
    let executable = dir.join("resonance.exe");
    fs::write(&executable, "current").unwrap();

    assert!(install_file(&beside(&executable, "new"), &executable).is_err());

    assert_eq!(fs::read_to_string(&executable).unwrap(), "current");
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn names_the_file_of_this_system() {
    let name = file_name("2.0.0-preview.4").expect("this system has a release file");
    if cfg!(target_os = "windows") {
        assert_eq!(name, "Resonance_2.0.0-preview.4_x64.exe");
    } else if cfg!(target_os = "macos") {
        assert_eq!(name, "Resonance_2.0.0-preview.4_macos-arm64.dmg");
    } else {
        assert_eq!(name, "Resonance_2.0.0-preview.4_linux_x64.AppImage");
    }
}

#[test]
fn offers_the_file_of_this_system_and_no_other() {
    // every system's file in one release: the installer must take the one it can unpack
    let assets: Vec<String> = [
        "Resonance_2.1.0_macos-arm64.dmg",
        "Resonance_2.1.0_x64.exe",
        "Resonance_2.1.0_linux_x64.AppImage",
    ]
    .iter()
    .map(|file| (*file).to_owned())
    .collect();
    let assets: Vec<&str> = assets.iter().map(String::as_str).collect();

    let update = newest_for_this_system(
        vec![release("resonance-v2.1.0", &assets)],
        &Version::new(2, 0, 0),
    )
    .expect("a newer release of this system");

    let own = file_name("2.1.0").expect("this system has a release file");
    assert_eq!(update.file, own);
    assert!(update.url.ends_with(&format!("/{own}")));
}

#[test]
fn a_newer_preview_is_offered_and_the_same_one_is_not() {
    let current = Version::parse("2.0.0-preview.3").unwrap();
    let newest_release = || vec![resonance("2.0.0-preview.4"), resonance("2.0.0-preview.3")];
    let found = newest(newest_release(), &current, windows_file_name, |v| {
        Some(legacy_windows_file_name(v))
    })
    .expect("a newer preview");
    assert_eq!(found.version, "2.0.0-preview.4");
    let same = Version::parse("2.0.0-preview.4").unwrap();
    assert_eq!(
        newest(newest_release(), &same, windows_file_name, |v| Some(
            legacy_windows_file_name(v)
        )),
        None
    );
}

#[cfg(target_os = "macos")]
#[test]
fn finds_the_app_bundle_of_the_executable() {
    let executable = PathBuf::from("/Applications/Resonance.app/Contents/MacOS/resonance");
    assert_eq!(
        app_bundle(&executable).unwrap(),
        PathBuf::from("/Applications/Resonance.app")
    );
    assert!(app_bundle(Path::new("/tmp/target/debug/resonance")).is_err());
}

#[cfg(target_os = "macos")]
#[test]
fn restarts_the_app_bundle_and_not_the_bare_executable() {
    let executable = PathBuf::from("/Applications/Resonance.app/Contents/MacOS/resonance");
    assert_eq!(
        restart_path(&executable),
        PathBuf::from("/Applications/Resonance.app")
    );
    assert_eq!(
        restart_path(Path::new("/tmp/target/debug/resonance")),
        PathBuf::from("/tmp/target/debug/resonance")
    );
}

#[cfg(target_os = "macos")]
#[test]
fn leaves_the_terminal_only_when_started_in_one_without_arguments() {
    assert!(detach_wanted(true, false, true));
    assert!(!detach_wanted(false, false, true));
    assert!(!detach_wanted(true, true, true));
    assert!(!detach_wanted(true, false, false));
}

#[cfg(target_os = "macos")]
#[test]
fn unpacks_the_app_out_of_the_image_and_swaps_it_in() {
    let dir = folder("image");
    let current = dir.join("Resonance.app");
    fs::create_dir_all(current.join("Contents/MacOS")).unwrap();
    fs::write(current.join("Contents/MacOS/resonance"), "current").unwrap();
    fs::write(current.join("Contents/Info.plist"), "current plist").unwrap();

    let payload = dir.join("payload/Resonance.app");
    fs::create_dir_all(payload.join("Contents/MacOS")).unwrap();
    fs::write(payload.join("Contents/MacOS/resonance"), "next").unwrap();
    fs::write(payload.join("Contents/Info.plist"), "next plist").unwrap();
    let image = dir.join("Resonance_2.1.0_macos-arm64.dmg");
    let created = std::process::Command::new("hdiutil")
        .args(["create", "-quiet", "-volname", "Resonance", "-srcfolder"])
        .arg(dir.join("payload"))
        .arg(&image)
        .arg("-format")
        .arg("UDZO")
        .status()
        .unwrap();
    assert!(created.success());

    let staged = dir.join("staged.app");
    unpack_image(&image, &staged).unwrap();
    assert_eq!(
        fs::read_to_string(staged.join("Contents/MacOS/resonance")).unwrap(),
        "next"
    );
    replace_bundle(&staged, &current).unwrap();

    assert_eq!(
        fs::read_to_string(current.join("Contents/MacOS/resonance")).unwrap(),
        "next"
    );
    assert_eq!(
        fs::read_to_string(current.join("Contents/Info.plist")).unwrap(),
        "next plist"
    );
    assert_eq!(
        fs::read_to_string(beside(&current, "old").join("Contents/MacOS/resonance")).unwrap(),
        "current"
    );
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn writes_download_atomically_and_checks_cached_size() {
    let dir = folder("cached-size");
    let executable = dir.join("resonance.exe");
    let update = Update::sample_with_size("9.9.1", 5);
    let target = download_path(&executable, &update);
    let _ = remove(&target);

    assert_eq!(downloaded_path(&update, &executable), None);

    write_download(&target, b"12345").unwrap();
    assert!(!beside(&target, "part").exists());
    assert_eq!(downloaded_path(&update, &executable), Some(target.clone()));

    let wrong_size = Update::sample_with_size("9.9.1", 6);
    assert_eq!(downloaded_path(&wrong_size, &executable), None);

    write_download(&target, b"").unwrap();
    let unknown_size = Update::sample_with_size("9.9.1", 0);
    assert_eq!(downloaded_path(&unknown_size, &executable), None);

    let _ = remove(&target);
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn cleans_up_stale_updates_and_preserves_newer_and_unrelated_files() {
    let dir = folder("cleanup");
    let current = Version::new(2, 1, 0);

    let updates_dir = dir.join("updates");
    fs::create_dir_all(updates_dir.join("Resonance.app/Contents")).unwrap();
    fs::write(updates_dir.join("Resonance_2.0.0_macos-arm64.dmg"), "old").unwrap();
    fs::write(updates_dir.join("Resonance_2.1.0_macos-arm64.dmg"), "same").unwrap();
    fs::write(updates_dir.join("Resonance_2.2.0_macos-arm64.dmg"), "new").unwrap();
    fs::write(
        updates_dir.join("Resonance_2.2.0_macos-arm64.dmg.part"),
        "part",
    )
    .unwrap();
    fs::write(updates_dir.join("notes.txt"), "keep").unwrap();

    cleanup_updates_dir(&updates_dir, &current);

    assert!(!updates_dir.join("Resonance.app").exists());
    assert!(!updates_dir.join("Resonance_2.0.0_macos-arm64.dmg").exists());
    assert!(!updates_dir.join("Resonance_2.1.0_macos-arm64.dmg").exists());
    assert!(updates_dir.join("Resonance_2.2.0_macos-arm64.dmg").exists());
    assert!(
        !updates_dir
            .join("Resonance_2.2.0_macos-arm64.dmg.part")
            .exists()
    );
    assert!(updates_dir.join("notes.txt").exists());

    let win_dir = dir.join("win");
    fs::create_dir_all(&win_dir).unwrap();
    let exe = win_dir.join("resonance.exe");
    fs::write(&exe, "exe").unwrap();
    fs::write(win_dir.join("resonance.exe.2.0.0.new"), "old").unwrap();
    fs::write(win_dir.join("resonance.exe.2.1.0.new"), "same").unwrap();
    fs::write(win_dir.join("resonance.exe.2.2.0.new"), "new").unwrap();
    fs::write(win_dir.join("resonance.exe.2.2.0.new.part"), "part").unwrap();
    fs::write(win_dir.join("resonance.exe.new"), "legacy").unwrap();
    fs::write(win_dir.join("resonance.exe.config"), "keep").unwrap();
    fs::write(win_dir.join("other.2.0.0.new"), "keep").unwrap();

    cleanup_windows_downloads(&exe, &current);

    assert!(!win_dir.join("resonance.exe.2.0.0.new").exists());
    assert!(!win_dir.join("resonance.exe.2.1.0.new").exists());
    assert!(win_dir.join("resonance.exe.2.2.0.new").exists());
    assert!(!win_dir.join("resonance.exe.2.2.0.new.part").exists());
    assert!(!win_dir.join("resonance.exe.new").exists());
    assert!(win_dir.join("resonance.exe.config").exists());
    assert!(win_dir.join("other.2.0.0.new").exists());

    fs::remove_dir_all(dir).unwrap();
}

#[cfg(target_os = "macos")]
#[test]
fn relaunch_command_passes_dummy_zero_arg_before_pid_and_target() {
    let command = relaunch_command(4242, Path::new("/Applications/Resonance.app"));
    assert_eq!(command.get_program(), "/bin/sh");
    let args: Vec<_> = command.get_args().collect();
    assert_eq!(
        args,
        vec![
            "-c",
            RELAUNCH_SCRIPT,
            "_",
            "4242",
            "/Applications/Resonance.app"
        ]
    );
}

#[cfg(target_os = "macos")]
#[test]
fn corrupt_image_is_removed_when_install_app_fails() {
    let dir = folder("corrupt-dmg");
    let bundle = dir.join("Resonance.app");
    let executable = bundle.join("Contents/MacOS/resonance");
    fs::create_dir_all(executable.parent().unwrap()).unwrap();
    fs::write(&executable, "current").unwrap();
    let corrupt_dmg = dir.join("Resonance_2.9.0_macos-arm64.dmg");
    fs::write(&corrupt_dmg, b"not a valid disk image").unwrap();

    assert!(install_app(&corrupt_dmg, &executable).is_err());
    assert!(!corrupt_dmg.exists());
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn build_version_is_valid_semver() {
    assert!(Version::parse(VERSION).is_ok(), "VERSION={VERSION}");
    assert_eq!(VERSION, env!("RESONANCE_VERSION"));
}
