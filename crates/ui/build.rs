// SPDX-License-Identifier: GPL-3.0-only

/// The Slint compiler recurses once per early `return` in a function, which
/// `texts.slint` has hundreds of: more than the 1 MiB stack of a build
/// script's main thread on Windows.
const COMPILER_STACK: usize = 64 << 20;

fn main() {
    // The compiler configuration is not `Send`, so the thread builds it.
    std::thread::Builder::new()
        .stack_size(COMPILER_STACK)
        .spawn(compile)
        .expect("spawning the Slint compiler thread")
        .join()
        .expect("compiling the Slint UI");
}

fn compile() {
    // Element lookup by id (tests, the inspection endpoint) needs the compiler's
    // debug info. It is never switched off here: `SLINT_EMIT_DEBUG_INFO=1` still
    // enables it on any build.
    let mut config = slint_build::CompilerConfiguration::new()
        .with_include_paths(vec![std::path::PathBuf::from("ui")])
        // `<translations>/<lang>/LC_MESSAGES/focusforge-ui.po`, compiled into the
        // binary. A `@tr()` without an explicit context has none.
        .with_bundled_translations("translations")
        .with_default_translation_context(slint_build::DefaultTranslationContext::None);
    if cfg!(feature = "element-debug-info") {
        config = config.with_debug_info(true);
    }
    slint_build::compile_with_config("ui/app.slint", config).unwrap();
}
