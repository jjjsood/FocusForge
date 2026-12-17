// SPDX-License-Identifier: GPL-3.0-only

//! The window language, chosen once at startup from the explicit startup
//! choice, then the system language, then English.

/// The languages compiled into the window besides the English source texts.
/// `qps` is a pseudo-language: accented, lengthened English that shows
/// untranslated and clipped texts.
pub const BUNDLED: [&str; 5] = ["de", "fr", "es", "it", "qps"];

/// The language a user can choose for the window. The order is the order of
/// the choices in the Language menu.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum Language {
    /// The system language when the window has it, else English.
    #[default]
    System,
    English,
    German,
    French,
    Spanish,
    Italian,
}

impl Language {
    pub const fn slug(self) -> &'static str {
        match self.code() {
            Some(code) => code,
            None => "system",
        }
    }

    pub fn from_slug(slug: &str) -> Option<Self> {
        [
            Self::System,
            Self::English,
            Self::German,
            Self::French,
            Self::Spanish,
            Self::Italian,
        ]
        .into_iter()
        .find(|language| language.slug() == slug)
    }

    const fn code(self) -> Option<&'static str> {
        match self {
            Self::System => None,
            Self::English => Some("en"),
            Self::German => Some("de"),
            Self::French => Some("fr"),
            Self::Spanish => Some("es"),
            Self::Italian => Some("it"),
        }
    }
}

/// The outcome of [`resolve`].
#[derive(Debug, PartialEq, Eq)]
struct Resolved {
    /// `en` or one of [`BUNDLED`].
    language: &'static str,
    /// Set when the explicit choice names no window language.
    warning: Option<String>,
}

/// Picks the window language. `explicit` wins when it is `en`, empty or one of
/// [`BUNDLED`]; otherwise the base language of `system` (a POSIX or BCP 47
/// locale) is used when it is bundled. `qps` is never picked from `system`.
fn resolve(explicit: Option<&str>, system: Option<&str>) -> Resolved {
    let named = |code: &str| match code {
        "" | "en" => Some("en"),
        code => BUNDLED.into_iter().find(|bundled| *bundled == code),
    };
    if let Some(language) = explicit.and_then(named) {
        return Resolved {
            language,
            warning: None,
        };
    }
    let base = system.and_then(|locale| locale.split(['-', '_', '.', '@', ':']).next());
    Resolved {
        language: base
            .filter(|base| *base != "qps")
            .and_then(named)
            .unwrap_or("en"),
        warning: explicit
            .map(|code| format!("unknown window language `{code}`, using the system language")),
    }
}

/// The language a window started with `choice` runs in on a machine whose
/// locale is `system`.
pub(crate) fn effective(choice: Language, system: Option<&str>) -> &'static str {
    resolve(choice.code(), system).language
}

/// Selects the window language for this thread's windows. Call it after the
/// first component exists.
pub fn apply(explicit: Option<&str>) {
    start(explicit, Language::System);
}

/// [`apply`] with the saved choice behind the startup `flag`; returns the
/// selected language.
pub fn start(flag: Option<&str>, saved: Language) -> &'static str {
    let system = sys_locale::get_locale();
    let resolved = resolve(flag.or(saved.code()), system.as_deref());
    if let Some(warning) = &resolved.warning {
        tracing::warn!("{warning}");
    }
    // Called for `en` as well: an explicit selection also fixes the decimal
    // separator of numbers the window formats.
    if let Err(error) = slint::select_bundled_translation(resolved.language) {
        tracing::warn!(
            "could not select the window language `{}`: {error}",
            resolved.language
        );
    }
    tracing::info!("window language: {}", resolved.language);
    resolved.language
}

/// Prepares this thread for an in-process window test: the headless testing
/// backend, then the English window whatever the machine's locale.
#[cfg(any(test, feature = "test-hooks"))]
pub fn init_test_window() {
    thread_local! {
        static INIT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }
    // A second `init_no_event_loop` call on one thread panics.
    if INIT.replace(true) {
        return;
    }
    i_slint_backend_testing::init_no_event_loop();
    // Selection needs a component on this thread.
    let _first = crate::AppWindow::new().expect("the testing backend creates a window");
    slint::select_bundled_translation("").expect("the window bundles translations");
}

#[cfg(test)]
mod tests {
    use super::*;

    // tier: synthetic; layer: GUI controller
    #[test]
    fn a_system_locale_resolves_to_its_base_language_or_english() {
        for (system, language) in [
            (Some("de_DE.UTF-8"), "de"),
            (Some("de-AT"), "de"),
            (Some("de_DE@euro"), "de"),
            (Some("de:fr"), "de"),
            (Some("fr_CA@euro"), "fr"),
            (Some("es"), "es"),
            (Some("it_IT"), "it"),
            (Some("pt_BR:de"), "en"),
            (Some("qps"), "en"),
            (Some("qps-PL"), "en"),
            (Some("C"), "en"),
            (Some("POSIX"), "en"),
            (Some("ja_JP"), "en"),
            (Some(""), "en"),
            (None, "en"),
        ] {
            let expected = Resolved {
                language,
                warning: None,
            };
            assert_eq!(resolve(None, system), expected, "{system:?}");
        }
    }

    // tier: synthetic; layer: GUI controller
    #[test]
    fn an_explicit_language_beats_the_system_language() {
        for (explicit, language) in [
            ("de", "de"),
            ("fr", "fr"),
            ("es", "es"),
            ("it", "it"),
            ("qps", "qps"),
            ("en", "en"),
            ("", "en"),
        ] {
            let system = if language == "it" { "fr_FR" } else { "it_IT" };
            let expected = Resolved {
                language,
                warning: None,
            };
            assert_eq!(
                resolve(Some(explicit), Some(system)),
                expected,
                "{explicit:?}"
            );
        }
    }

    // tier: synthetic; layer: GUI controller
    #[test]
    fn saved_language_beats_the_system_language_and_english() {
        use Language::{English, French, German, Italian, Spanish, System};
        for (choice, system, language) in [
            (German, Some("fr_FR"), "de"),
            (French, Some("pt-BR"), "fr"),
            (Spanish, None, "es"),
            (Italian, Some(""), "it"),
            (English, Some("de_DE.UTF-8"), "en"),
            (System, Some("de_DE.UTF-8"), "de"),
            (System, Some("de-AT"), "de"),
            (System, Some("fr_CA"), "fr"),
            (System, Some("fr-Latn-FR"), "fr"),
            (System, Some("es-419"), "es"),
            (System, Some("it-IT"), "it"),
            (System, Some("pt-BR"), "en"),
            (System, Some("ja-JP"), "en"),
            (System, Some(""), "en"),
            (System, None, "en"),
        ] {
            assert_eq!(
                effective(choice, system),
                language,
                "{choice:?} on {system:?}"
            );
        }
    }

    // tier: synthetic; layer: GUI controller
    #[test]
    fn saved_choice_is_what_a_start_without_a_flag_selects() {
        init_test_window();
        let system = sys_locale::get_locale();
        for slug in ["system", "en", "de", "fr", "es", "it"] {
            let choice = Language::from_slug(slug).expect("a language slug");
            assert_eq!(
                start(None, choice),
                effective(choice, system.as_deref()),
                "{choice:?} on {system:?}"
            );
        }
    }

    // tier: synthetic; layer: GUI controller
    #[test]
    fn a_language_flag_beats_the_saved_choice() {
        init_test_window();
        for flag in ["en", "qps"] {
            for saved in [Language::German, Language::Italian] {
                assert_eq!(
                    start(Some(flag), saved),
                    flag,
                    "--language {flag} over {saved:?}"
                );
            }
        }
    }

    // tier: synthetic; layer: GUI controller
    #[test]
    fn an_unknown_explicit_code_warns_and_falls_back_to_the_system_choice() {
        for code in ["xx", "pt_BR", "de_DE", "DE"] {
            for (system, language) in [(Some("de_AT.UTF-8"), "de"), (None, "en")] {
                let resolved = resolve(Some(code), system);
                assert_eq!(resolved.language, language, "{code} over {system:?}");
                let warning = resolved.warning.expect("an unknown code warns");
                assert!(warning.contains(&format!("`{code}`")), "{warning}");
            }
        }
    }
}
