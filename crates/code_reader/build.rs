#![allow(clippy::disallowed_methods, reason = "build scripts are exempt")]

use std::path::{Path, PathBuf};

fn main() {
    // Copy the icon and .desktop file next to the final executable on every
    // build, on every platform.
    copy_runtime_assets();

    // On Windows targets, also embed the icon into the executable itself.
    // `cfg!(windows)` in a build script reflects the *host*, not the build
    // target, so use `CARGO_CFG_TARGET_OS` to detect Windows targets correctly
    // (including when cross-compiling). Mirrors `crates/gpui/build.rs`.
    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os == "windows" {
        embed_icon();
    }
}

/// Path to a file under the workspace `assets/` directory, relative to this
/// crate (`crates/code_reader`).
fn asset(relative: &str) -> PathBuf {
    let manifest_dir =
        std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR is always set by cargo");
    Path::new(&manifest_dir)
        .join("../../assets")
        .join(relative)
}

/// Copy `icon.ico` and `code-river.desktop` into the cargo profile directory
/// (the folder that holds the compiled binary, e.g. `target/debug`,
/// `target/release`, or `target/<triple>/<profile>` when cross-compiling).
fn copy_runtime_assets() {
    // OUT_DIR is `<...>/<profile>/build/<pkg>-<hash>/out`, so three levels up is
    // the profile directory that holds the final binary. This layout isn't a
    // hard cargo guarantee, but it's stable in practice and the common way to
    // place files alongside the executable from a build script.
    let out_dir = std::env::var("OUT_DIR").expect("OUT_DIR is always set by cargo");
    let profile_dir = Path::new(&out_dir)
        .ancestors()
        .nth(3)
        .expect("OUT_DIR has the expected cargo layout");

    for relative in ["icons/app/icon.ico", "linux/code-river.desktop"] {
        let src = asset(relative);
        println!("cargo:rerun-if-changed={}", src.display());

        let file_name = src
            .file_name()
            .expect("asset path always has a file name");
        let dest = profile_dir.join(file_name);
        std::fs::copy(&src, &dest).unwrap_or_else(|e| {
            panic!("failed to copy {} to {}: {e}", src.display(), dest.display())
        });
    }
}

/// Embed `assets/icons/app/icon.ico` as the executable's icon resource so that
/// Windows Explorer, the taskbar, and Alt-Tab show the app icon.
fn embed_icon() {
    let icon = asset("icons/app/icon.ico")
        .canonicalize()
        .expect("app icon assets/icons/app/icon.ico not found");

    println!("cargo:rerun-if-changed={}", icon.display());

    // Generate the resource script in OUT_DIR with an absolute path to the icon
    // so it resolves regardless of the resource compiler's working/include
    // directory. Backslashes are doubled because `.rc` string literals use
    // C-style escaping. ID `1` makes this the lowest-numbered icon group, which
    // is the one Windows uses as the application icon.
    let out_dir = std::env::var("OUT_DIR").expect("OUT_DIR is always set by cargo");
    let rc_path = Path::new(&out_dir).join("code_reader_icon.rc");
    let icon_literal = icon.to_string_lossy().replace('\\', "\\\\");
    std::fs::write(&rc_path, format!("1 ICON \"{icon_literal}\"\n"))
        .expect("failed to write generated icon .rc file");

    // The manifest is embedded separately by gpui, so it is optional here.
    embed_resource::compile(&rc_path, embed_resource::NONE)
        .manifest_optional()
        .expect("failed to embed application icon resource");
}
