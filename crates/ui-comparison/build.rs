// SPDX-License-Identifier: GPL-3.0-only

use std::path::{Path, PathBuf};

/// The catalog the main window bundles.
const CATALOG: &str = "../ui/translations";

fn main() {
    // Element lookup by id (tests, the inspection endpoint) needs the compiler's
    // debug info; `SLINT_EMIT_DEBUG_INFO=1` enables it on any build.
    let mut config = slint_build::CompilerConfiguration::new()
        .with_include_paths(vec![PathBuf::from("../ui/ui")])
        .with_bundled_translations(copy_catalog())
        .with_default_translation_context(slint_build::DefaultTranslationContext::None);
    if cfg!(feature = "element-debug-info") {
        config = config.with_debug_info(true);
    }
    slint_build::compile_with_config("../ui/ui/comparison_window.slint", config).unwrap();
}

/// Copies every language of the main window's catalog under this package's
/// name, which is the file name Slint looks up, so both windows bundle the same
/// language set. Returns the copy's root.
fn copy_catalog() -> PathBuf {
    println!("cargo:rerun-if-changed={CATALOG}");
    let out = std::env::var_os("OUT_DIR").expect("cargo sets OUT_DIR for a build script");
    let copy = PathBuf::from(out).join("translations");
    // A language removed from the catalog must not linger in an earlier copy.
    if copy.exists() {
        std::fs::remove_dir_all(&copy)
            .unwrap_or_else(|error| panic!("removing {}: {error}", copy.display()));
    }
    create_dir(&copy);
    for language in entries(Path::new(CATALOG)) {
        if !language.path().is_dir() {
            continue;
        }
        let source = language.path().join("LC_MESSAGES/focusforge-ui.po");
        let messages = copy.join(language.file_name()).join("LC_MESSAGES");
        create_dir(&messages);
        let target = messages.join("focusforge-ui-comparison.po");
        std::fs::copy(&source, &target)
            .unwrap_or_else(|error| panic!("copying {}: {error}", source.display()));
        for path in [&target, &messages, &copy.join(language.file_name())] {
            backdate(path);
        }
    }
    backdate(&copy);
    copy
}

fn create_dir(path: &Path) {
    std::fs::create_dir_all(path)
        .unwrap_or_else(|error| panic!("creating {}: {error}", path.display()));
}

fn entries(path: &Path) -> Vec<std::fs::DirEntry> {
    std::fs::read_dir(path)
        .and_then(Iterator::collect)
        .unwrap_or_else(|error| panic!("reading {}: {error}", path.display()))
}

/// The compiler lists the copy as a build input, and an input newer than the
/// start of this script runs it again on the next build. Windows refuses to open
/// a directory this way, which costs that one extra run.
fn backdate(path: &Path) {
    let opened = std::fs::File::options()
        .read(true)
        .write(path.is_file())
        .open(path);
    if let Ok(file) = opened {
        let _ = file.set_modified(std::time::SystemTime::UNIX_EPOCH);
    }
}
