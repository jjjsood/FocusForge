// SPDX-License-Identifier: GPL-3.0-only

fn main() {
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
