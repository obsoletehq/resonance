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

/// A complete release of this player.
fn resonance(version: &str) -> Release {
    let file = windows_file_name(version);
    release(&format!("resonance-v{version}"), &[&file])
}

/// A complete release published before the rename.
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
    let update = find(vec![resonance("2.3.0"), resonance("2.10.0"), resonance("2.9.1")]).unwrap();
    assert_eq!(update.version, "2.10.0");
    assert_eq!(update.url, "https://example.com/resonance-v2.10.0/Resonance_2.10.0_x64.exe");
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

    let update =
        newest_for_this_system(vec![release("resonance-v2.1.0", &assets)], &Version::new(2, 0, 0))
            .expect("a newer release of this system");

    let own = file_name("2.1.0").expect("this system has a release file");
    assert_eq!(update.file, own);
    assert!(update.url.ends_with(&format!("/{own}")));
}

#[test]
fn a_newer_preview_is_offered_and_the_same_one_is_not() {
    let current = Version::parse("2.0.0-preview.3").unwrap();
    let newest_release = || vec![resonance("2.0.0-preview.4"), resonance("2.0.0-preview.3")];
    let found = newest(
        newest_release(),
        &current,
        windows_file_name,
        |v| Some(legacy_windows_file_name(v)),
    )
    .expect("a newer preview");
    assert_eq!(found.version, "2.0.0-preview.4");
    let same = Version::parse("2.0.0-preview.4").unwrap();
    assert_eq!(
        newest(
            newest_release(),
            &same,
            windows_file_name,
            |v| Some(legacy_windows_file_name(v))
        ),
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
    // the app it replaced waits for the next start
    assert_eq!(
        fs::read_to_string(beside(&current, "old").join("Contents/MacOS/resonance")).unwrap(),
        "current"
    );
    fs::remove_dir_all(dir).unwrap();
}

