use std::{path::Path, process::Command};

fn resolve_version() -> String {
    if let Ok(version) = std::env::var("RESONANCE_VERSION") {
        let trimmed = version.trim();
        let normalized = trimmed
            .strip_prefix("resonance-v")
            .or_else(|| trimmed.strip_prefix('v'))
            .unwrap_or(trimmed);
        if !normalized.is_empty() {
            return normalized.to_owned();
        }
    }

    env!("CARGO_PKG_VERSION").to_owned()
}

fn main() {
    println!("cargo:rerun-if-env-changed=RESONANCE_VERSION");
    println!("cargo:rustc-env=RESONANCE_VERSION={}", resolve_version());

    // gpui's Windows backend loads the window icon from resource ID 1 of the executable.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        embed_resource::compile("assets/windows/resonance.rc", embed_resource::NONE)
            .manifest_optional()
            .unwrap();
    }

    // ort-sys CoreML uses @available(), which needs ___isPlatformVersionAtLeast from clang_rt.osx under release LTO.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos")
        && let Ok(output) = Command::new("clang").arg("--print-resource-dir").output()
        && output.status.success()
        && let Ok(dir) = String::from_utf8(output.stdout)
    {
        let darwin_lib = Path::new(dir.trim()).join("lib/darwin");
        if darwin_lib.join("libclang_rt.osx.a").exists() {
            println!("cargo:rustc-link-search=native={}", darwin_lib.display());
            println!("cargo:rustc-link-lib=static=clang_rt.osx");
        }
    }
}
