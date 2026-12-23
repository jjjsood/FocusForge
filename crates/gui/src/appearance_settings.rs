// SPDX-License-Identifier: GPL-3.0-only

//! The `[appearance]` table in `settings.toml`.

use std::path::Path;

use serde::Serialize;

use crate::settings::{self, WriteError};
use crate::window_language::Language;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SourcePresentation {
    List,
    #[default]
    ImageList,
    Large,
}

impl SourcePresentation {
    pub const fn slug(self) -> &'static str {
        match self {
            Self::List => "list",
            Self::ImageList => "image-list",
            Self::Large => "large",
        }
    }

    pub fn from_slug(slug: &str) -> Option<Self> {
        match slug {
            "list" => Some(Self::List),
            "image-list" => Some(Self::ImageList),
            "large" => Some(Self::Large),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AppearanceSettings {
    pub presentation: SourcePresentation,
    /// Whether transitions are instant.
    pub reduce_motion: bool,
    /// Whether a trackpad's scroll pans the image and its pinch zooms it.
    pub trackpad_gestures: bool,
}

impl Default for AppearanceSettings {
    fn default() -> Self {
        Self {
            presentation: SourcePresentation::default(),
            reduce_motion: false,
            trackpad_gestures: true,
        }
    }
}

/// The `[appearance]` table, if the file can be read and holds one.
fn read_table(config_dir: &Path) -> Option<toml::Table> {
    let (_, read) = settings::read(config_dir);
    let mut file = read.ok()??.parse::<toml::Table>().ok()?;
    match file.remove("appearance")? {
        toml::Value::Table(table) => Some(table),
        _ => None,
    }
}

/// Every key falls back to its default on its own, so a file that lacks or
/// mangles one keeps the others.
pub fn load(config_dir: &Path) -> AppearanceSettings {
    let defaults = AppearanceSettings::default();
    let Some(table) = read_table(config_dir) else {
        return defaults;
    };
    AppearanceSettings {
        presentation: table
            .get("presentation")
            .and_then(toml::Value::as_str)
            .and_then(SourcePresentation::from_slug)
            .unwrap_or(defaults.presentation),
        reduce_motion: table
            .get("reduce_motion")
            .and_then(toml::Value::as_bool)
            .unwrap_or(defaults.reduce_motion),
        trackpad_gestures: table
            .get("trackpad_gestures")
            .and_then(toml::Value::as_bool)
            .unwrap_or(defaults.trackpad_gestures),
    }
}

/// The saved window language; a missing or unknown value is
/// [`Language::System`].
pub fn load_language(config_dir: &Path) -> Language {
    read_table(config_dir)
        .and_then(|table| Language::from_slug(table.get("language")?.as_str()?))
        .unwrap_or_default()
}

pub fn save(
    config_dir: &Path,
    settings_value: AppearanceSettings,
    language: Language,
) -> Result<(), WriteError> {
    #[derive(Serialize)]
    struct File<'a> {
        presentation: &'a str,
        reduce_motion: bool,
        trackpad_gestures: bool,
        language: &'a str,
    }
    settings::write_table(
        config_dir,
        "appearance",
        settings::to_table(&File {
            presentation: settings_value.presentation.slug(),
            reduce_motion: settings_value.reduce_motion,
            trackpad_gestures: settings_value.trackpad_gestures,
            language: language.slug(),
        }),
    )
    .map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load_from(source: &str) -> AppearanceSettings {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(settings::FILE_NAME), source).unwrap();
        load(dir.path())
    }

    fn language_from(source: &str) -> Language {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(settings::FILE_NAME), source).unwrap();
        load_language(dir.path())
    }

    const LANGUAGES: [(&str, Language); 6] = [
        ("system", Language::System),
        ("en", Language::English),
        ("de", Language::German),
        ("fr", Language::French),
        ("es", Language::Spanish),
        ("it", Language::Italian),
    ];

    // tier: synthetic; layer: GUI controller
    #[test]
    fn language_loads_every_slug_and_anything_else_is_system() {
        for (slug, language) in LANGUAGES {
            let source = format!("[appearance]\nlanguage = \"{slug}\"\n");
            assert_eq!(language_from(&source), language, "{slug}");
        }
        for source in [
            "",
            "appearance = 3\n",
            "[appearance]\n",
            "[appearance]\nlanguage = \"pt\"\n",
            "[appearance]\nlanguage = \"DE\"\n",
            "[appearance]\nlanguage = \"qps\"\n",
            "[appearance]\nlanguage = 3\n",
        ] {
            assert_eq!(language_from(source), Language::System, "{source:?}");
        }
        let absent = tempfile::tempdir().unwrap();
        assert_eq!(load_language(absent.path()), Language::System);
    }

    // tier: synthetic; layer: GUI controller
    #[test]
    fn language_and_the_other_keys_fall_back_alone() {
        let bad_language =
            "[appearance]\npresentation = \"large\"\nreduce_motion = true\nlanguage = 3\n";
        assert_eq!(
            load_from(bad_language),
            AppearanceSettings {
                presentation: SourcePresentation::Large,
                reduce_motion: true,
                ..Default::default()
            }
        );
        let bad_presentation = "[appearance]\npresentation = \"gallery\"\nlanguage = \"it\"\n";
        assert_eq!(language_from(bad_presentation), Language::Italian);
    }

    // tier: synthetic; layer: GUI controller
    #[test]
    fn language_round_trips_and_keeps_the_other_tables() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(settings::FILE_NAME);
        std::fs::write(&path, "[recent]\nmarker = 7\n").unwrap();
        for (slug, language) in LANGUAGES {
            save(dir.path(), AppearanceSettings::default(), language).unwrap();
            assert_eq!(load_language(dir.path()), language, "{slug}");
            let saved = std::fs::read_to_string(&path).unwrap();
            assert!(saved.contains("[recent]\nmarker = 7"), "{slug}: {saved}");
        }
    }

    #[test]
    fn a_stale_sharpness_key_loads_and_is_dropped_on_save() {
        for stale in ["false", "true", "3"] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join(settings::FILE_NAME);
            let source = format!(
                "[appearance]\npresentation = \"large\"\nsharpness_heatmap = {stale}\nreduce_motion = true\n"
            );
            std::fs::write(&path, source).unwrap();
            let kept = AppearanceSettings {
                presentation: SourcePresentation::Large,
                reduce_motion: true,
                ..Default::default()
            };
            assert_eq!(load(dir.path()), kept, "sharpness_heatmap = {stale}");
            save(dir.path(), kept, Language::System).unwrap();
            let saved = std::fs::read_to_string(&path).unwrap();
            assert!(!saved.contains("sharpness_heatmap"), "{stale}: {saved}");
            assert_eq!(load(dir.path()), kept);
        }
    }

    #[test]
    fn reduce_motion_setting_defaults_and_round_trips() {
        let absent = tempfile::tempdir().unwrap();
        assert!(!load(absent.path()).reduce_motion);
        assert!(!load_from("[appearance]\npresentation = \"list\"\n").reduce_motion);
        assert!(load_from("[appearance]\nreduce_motion = true\n").reduce_motion);
        assert!(!load_from("[appearance]\nreduce_motion = false\n").reduce_motion);

        let malformed =
            load_from("[appearance]\npresentation = \"large\"\nreduce_motion = \"yes\"\n");
        assert!(!malformed.reduce_motion, "a bad value falls back alone");
        assert_eq!(malformed.presentation, SourcePresentation::Large);

        let bad_presentation =
            load_from("[appearance]\npresentation = \"gallery\"\nreduce_motion = true\n");
        assert!(bad_presentation.reduce_motion);

        let dir = tempfile::tempdir().unwrap();
        let saved = AppearanceSettings {
            presentation: SourcePresentation::Large,
            reduce_motion: true,
            ..Default::default()
        };
        save(dir.path(), saved, Language::System).unwrap();
        assert_eq!(load(dir.path()), saved);
    }

    // tier: synthetic; layer: GUI controller
    #[test]
    fn trackpad_setting_is_on_unless_saved_as_off() {
        let absent = tempfile::tempdir().unwrap();
        assert!(load(absent.path()).trackpad_gestures);
        for (source, on) in [
            ("", true),
            ("[appearance]\n", true),
            ("[appearance]\ntrackpad_gestures = false\n", false),
            ("[appearance]\ntrackpad_gestures = true\n", true),
            ("[appearance]\ntrackpad_gestures = \"no\"\n", true),
            ("[appearance]\ntrackpad_gestures = 0\n", true),
            (
                "[appearance]\nreduce_motion = 3\ntrackpad_gestures = false\n",
                false,
            ),
        ] {
            assert_eq!(load_from(source).trackpad_gestures, on, "{source:?}");
        }
        let bad_value = load_from("[appearance]\nreduce_motion = true\ntrackpad_gestures = 0\n");
        assert!(
            bad_value.reduce_motion,
            "a bad value changes no other setting"
        );

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(settings::FILE_NAME);
        std::fs::write(&path, "[recent]\nmarker = 7\n").unwrap();
        for trackpad_gestures in [false, true] {
            let saved = AppearanceSettings {
                trackpad_gestures,
                ..Default::default()
            };
            save(dir.path(), saved, Language::System).unwrap();
            assert_eq!(load(dir.path()), saved);
            let text = std::fs::read_to_string(&path).unwrap();
            assert!(text.contains("[recent]\nmarker = 7"), "{text}");
        }
    }
}
