// SPDX-License-Identifier: GPL-3.0-only

//! `settings.toml`'s own mechanics: per-table defaults, per-table isolation
//! on a broken table, saving one table without disturbing another, an
//! unparseable file left untouched and an unwritable directory not being
//! fatal.

use crate::common;
use std::collections::BTreeMap;
use std::fs;

use focusforge_core::params::{ParamValue, ParamValues};
use focusforge_gui::editor_settings::{self, EditorSettings};
use focusforge_gui::function_bar_settings;
use focusforge_gui::function_registry::FunctionId;
use focusforge_gui::input_config::{self, Provenance};
use focusforge_gui::input_map::InputTable;
use focusforge_gui::recent::{self, RecentEntry};
use focusforge_gui::window_language::Language;

#[test]
fn appearance_presentation_loads_defaults_and_round_trips_saved_choice() {
    use focusforge_gui::appearance_settings::{self, AppearanceSettings, SourcePresentation};

    let absent = tempfile::tempdir().unwrap();
    assert_eq!(
        appearance_settings::load(absent.path()),
        AppearanceSettings::default(),
        "an absent settings file keeps the default presentation"
    );

    for source in [
        "[recent]\nkeep = \"yes\"\n",
        "[appearance]\npresentation = 3\n",
        "[appearance]\npresentation = \"gallery\"\n",
    ] {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("settings.toml"), source).unwrap();
        assert_eq!(
            appearance_settings::load(dir.path()),
            AppearanceSettings::default(),
            "{source:?} must fall back without accepting an invalid appearance choice"
        );
    }

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("settings.toml");
    fs::write(
        &path,
        "[recent]\nkeep = \"yes\"\n\n[appearance]\npresentation = \"list\"\nsharpness_heatmap = false\n",
    )
    .unwrap();
    assert_eq!(
        appearance_settings::load(dir.path()),
        AppearanceSettings {
            presentation: SourcePresentation::List,
            ..AppearanceSettings::default()
        }
    );
    appearance_settings::save(
        dir.path(),
        AppearanceSettings {
            presentation: SourcePresentation::Large,
            ..AppearanceSettings::default()
        },
        Language::System,
    )
    .unwrap();
    let saved = fs::read_to_string(path).unwrap();
    assert!(saved.contains("[recent]\nkeep = \"yes\""));
    assert!(saved.contains("[appearance]\npresentation = \"large\"\nreduce_motion = false"));
    assert!(!saved.contains("sharpness_heatmap"), "{saved}");
    assert_eq!(
        appearance_settings::load(dir.path()),
        AppearanceSettings {
            presentation: SourcePresentation::Large,
            ..AppearanceSettings::default()
        },
        "the saved appearance choice survives a fresh load"
    );
}

#[test]
fn absent_tables_read_as_defaults() {
    // Neither table, no file at all.
    let dir = tempfile::tempdir().unwrap();
    assert!(recent::load(dir.path()).is_empty());
    let loaded = input_config::load(dir.path());
    assert!(loaded.problems.is_empty());
    assert_eq!(loaded.table, InputTable::default());
    assert_eq!(loaded.provenance, Provenance::Defaults);

    // `[input]` present, `[recent]` absent.
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("settings.toml"), "[input]\n").unwrap();
    assert!(recent::load(dir.path()).is_empty());
    let loaded = input_config::load(dir.path());
    assert!(loaded.problems.is_empty());
    assert_eq!(loaded.table, InputTable::default());

    // `[recent]` present, `[input]` absent.
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("settings.toml"),
        "[[recent.entries]]\nname = \"a\"\nfolder = \"/a\"\npath = \"/a.ffp\"\nopened_at = 1\n",
    )
    .unwrap();
    let entries = recent::load(dir.path());
    assert_eq!(entries.len(), 1);
    let loaded = input_config::load(dir.path());
    assert!(loaded.problems.is_empty());
    assert_eq!(loaded.table, InputTable::default());
    assert_eq!(loaded.provenance, Provenance::Defaults);
}

#[test]
fn broken_table_resets_only_itself() {
    // A malformed `[recent]` (wrong type) after a valid `[input]`: `[input]`
    // still loads, `[recent]` reads as empty.
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("settings.toml"),
        "[input]\n\n[[input.bindings]]\ntrigger = \"wheel\"\nstacking = \"pan\"\n\n\
         [recent]\nentries = 3\n",
    )
    .unwrap();
    assert!(recent::load(dir.path()).is_empty());
    let loaded = input_config::load(dir.path());
    assert!(
        loaded.problems.is_empty(),
        "{:?}",
        loaded
            .problems
            .iter()
            .map(|e| e.to_string())
            .collect::<Vec<_>>()
    );
    assert_eq!(
        loaded.table.bindings[0].stacking,
        Some(focusforge_gui::input_map::Action::Pan)
    );

    // A refused `[input]` placed after a valid `[recent]`: `[recent]` still
    // loads intact, and each of `[input]`'s three refusal kinds names
    // `settings.toml` and the line the refusing text is actually on in the
    // whole file -- never the table-relative line it would be if `[input]`
    // were the first table.
    let settings_path_for = |dir: &std::path::Path| dir.join("settings.toml");

    // Unknown trigger: "banana-drag" is on line 11.
    {
        let dir = tempfile::tempdir().unwrap();
        let src = "[recent]\n[[recent.entries]]\nname = \"a\"\nfolder = \"/a\"\npath = \"/a.ffp\"\nopened_at = 1\n\n\
                   [input]\n\n[[input.bindings]]\ntrigger = \"banana-drag\"\nstacking = \"pan\"\n";
        fs::write(dir.path().join("settings.toml"), src).unwrap();
        let entries = recent::load(dir.path());
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "a");
        let loaded = input_config::load(dir.path());
        assert_eq!(loaded.table, InputTable::default());
        assert_eq!(loaded.problems.len(), 1);
        match &loaded.problems[0] {
            input_config::ConfigError::UnknownTrigger {
                path,
                spelling,
                line,
            } => {
                assert_eq!(path, &settings_path_for(dir.path()));
                assert_eq!(spelling, "banana-drag");
                assert_eq!(*line, 11, "must report the line within the whole file");
            }
            other => panic!("expected UnknownTrigger, got {other}"),
        }
    }

    // Duplicate trigger: two `[[input.bindings]]` rows naming "wheel"; the
    // first row's span starts on line 10, the duplicate's on line 14.
    {
        let dir = tempfile::tempdir().unwrap();
        let src = "[recent]\n[[recent.entries]]\nname = \"a\"\nfolder = \"/a\"\npath = \"/a.ffp\"\nopened_at = 1\n\n\
                   [input]\n\n[[input.bindings]]\ntrigger = \"wheel\"\nstacking = \"zoom-at-cursor\"\n\n\
                   [[input.bindings]]\ntrigger = \"wheel\"\nstacking = \"pan\"\n";
        fs::write(dir.path().join("settings.toml"), src).unwrap();
        let entries = recent::load(dir.path());
        assert_eq!(entries.len(), 1);
        let loaded = input_config::load(dir.path());
        assert_eq!(loaded.problems.len(), 1);
        match &loaded.problems[0] {
            input_config::ConfigError::DuplicateTrigger {
                path,
                line,
                first_line,
                ..
            } => {
                assert_eq!(path, &settings_path_for(dir.path()));
                assert_eq!(
                    *first_line, 10,
                    "must report the line within the whole file"
                );
                assert_eq!(*line, 14, "must report the line within the whole file");
            }
            other => panic!("expected DuplicateTrigger, got {other}"),
        }
    }
}

#[test]
fn saving_recent_keeps_hand_edited_input() {
    for input_first in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let input_block = "[input]\n# a hand edit\n\n[[input.bindings]]\ntrigger = \"wheel\"\nstacking = \"pan\"\n";
        let export_block = "[export]\nformat = \"tiff\"\n";
        let recent_block = "[recent]\n[[recent.entries]]\nname = \"old\"\nfolder = \"/old\"\npath = \"/old\"\nopened_at = 1\n";
        let src = if input_first {
            format!("{input_block}\n{export_block}\n{recent_block}")
        } else {
            format!("{recent_block}\n{export_block}\n{input_block}")
        };
        fs::write(dir.path().join("settings.toml"), &src).unwrap();

        recent::save(
            dir.path(),
            &[
                RecentEntry {
                    name: "one".into(),
                    folder: "/one".into(),
                    path: "/one.ffp".into(),
                    opened_at: 10,
                },
                RecentEntry {
                    name: "two".into(),
                    folder: "/two".into(),
                    path: "/two.ffp".into(),
                    opened_at: 20,
                },
            ],
        )
        .unwrap();

        let after = fs::read_to_string(dir.path().join("settings.toml")).unwrap();
        assert!(
            after.contains("# a hand edit"),
            "input_first={input_first}: {after}"
        );
        assert!(
            after.contains("trigger = \"wheel\""),
            "input_first={input_first}: {after}"
        );
        assert!(
            after.contains("format = \"tiff\""),
            "input_first={input_first}: {after}"
        );

        let loaded = input_config::load(dir.path());
        assert!(loaded.problems.is_empty());
        assert_eq!(
            loaded.table.bindings[0].stacking,
            Some(focusforge_gui::input_map::Action::Pan)
        );

        let entries = recent::load(dir.path());
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].name, "one");
        assert_eq!(entries[1].name, "two");
    }
}

#[test]
fn unparseable_file_is_never_overwritten() {
    use focusforge_gui::appearance_settings::{self, AppearanceSettings, SourcePresentation};

    for original in ["not valid toml {{{", "[inp"] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        fs::write(&path, original).unwrap();

        assert!(recent::load(dir.path()).is_empty());
        let loaded = input_config::load(dir.path());
        assert_eq!(loaded.table, InputTable::default());
        assert_eq!(loaded.problems.len(), 1, "{original:?}");
        match &loaded.problems[0] {
            input_config::ConfigError::Parse { path: p, .. } => assert_eq!(p, &path),
            other => panic!("expected Parse, got {other}"),
        }

        let result = recent::save(dir.path(), &[]);
        assert!(result.is_err(), "{original:?}");
        assert!(
            appearance_settings::save(
                dir.path(),
                AppearanceSettings {
                    presentation: SourcePresentation::Large,
                    ..AppearanceSettings::default()
                },
                Language::System,
            )
            .is_err()
        );

        let after = fs::read(&path).unwrap();
        assert_eq!(
            after,
            original.as_bytes(),
            "the unparseable file must be untouched"
        );
    }
}

#[test]
fn non_utf8_file_is_never_overwritten() {
    use focusforge_gui::appearance_settings::{self, AppearanceSettings, SourcePresentation};

    // A `settings.toml` that exists but cannot even be read as UTF-8 must
    // never be treated as "absent": that would silently wipe its `[input]`
    // table on the very next `[recent]` save.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("settings.toml");
    let original: &[u8] = b"[input]\n# \xff\xfe garbage\n";
    fs::write(&path, original).unwrap();

    assert!(recent::load(dir.path()).is_empty());
    let loaded = input_config::load(dir.path());
    assert_eq!(loaded.table, InputTable::default());
    assert_eq!(loaded.problems.len(), 1);
    match &loaded.problems[0] {
        input_config::ConfigError::CouldNotRead { path: p, .. } => assert_eq!(p, &path),
        other => panic!("expected CouldNotRead, got {other}"),
    }

    let result = recent::save(dir.path(), &[]);
    assert!(
        result.is_err(),
        "a save must refuse, not silently wipe the file"
    );
    assert!(
        appearance_settings::save(
            dir.path(),
            AppearanceSettings {
                presentation: SourcePresentation::Large,
                ..AppearanceSettings::default()
            },
            Language::System,
        )
        .is_err()
    );

    let after = fs::read(&path).unwrap();
    assert_eq!(after, original, "the unreadable file must be untouched");
}

#[cfg(unix)]
#[test]
fn unwritable_config_dir_is_not_fatal() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let sub = dir.path().join("focusforge");
    fs::create_dir_all(&sub).unwrap();
    fs::set_permissions(&sub, fs::Permissions::from_mode(0o500)).unwrap();

    assert!(recent::load(&sub).is_empty());
    let loaded = input_config::load(&sub);
    assert_eq!(loaded.table, InputTable::default());

    let result = recent::save(
        &sub,
        &[RecentEntry {
            name: "a".into(),
            folder: "/a".into(),
            path: "/a".into(),
            opened_at: 1,
        }],
    );
    assert!(result.is_err());

    fs::set_permissions(&sub, fs::Permissions::from_mode(0o700)).unwrap();

    // Not fatal: a controller whose config_dir points there still lists the
    // entry just recorded, in memory for the session.
    let mut controller = focusforge_gui::AppController::new();
    controller.install_recent(recent::load(&sub), sub.clone());
    fs::set_permissions(&sub, fs::Permissions::from_mode(0o500)).unwrap();
    controller.record_recent_for_test("b".into(), "/b".into(), "/b".into(), 2);
    assert_eq!(controller.recent_rows(0).len(), 1);
    fs::set_permissions(&sub, fs::Permissions::from_mode(0o700)).unwrap();

    // A regular file where the directory should be: `create_dir_all` fails
    // outright, before any read or write is attempted.
    let dir = tempfile::tempdir().unwrap();
    let file_in_place_of_dir = dir.path().join("not_a_dir");
    fs::write(&file_in_place_of_dir, b"not a directory").unwrap();

    assert!(recent::load(&file_in_place_of_dir).is_empty());
    let loaded = input_config::load(&file_in_place_of_dir);
    assert_eq!(loaded.table, InputTable::default());

    let result = recent::save(
        &file_in_place_of_dir,
        &[RecentEntry {
            name: "a".into(),
            folder: "/a".into(),
            path: "/a".into(),
            opened_at: 1,
        }],
    );
    assert!(result.is_err());
}

#[test]
fn old_recent_and_input_files_are_not_read() {
    let old_recent = "[[entries]]\nname = \"old\"\nfolder = \"/old\"\nopened_at = 5\n";
    let old_input = "[[bindings]]\ntrigger = \"wheel\"\nstacking = \"pan\"\n";
    let export_only = "[export]\nformat = \"tiff\"\n";

    for settings in [None, Some(export_only)] {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("recent.toml"), old_recent).unwrap();
        fs::write(dir.path().join("input.toml"), old_input).unwrap();
        if let Some(text) = settings {
            fs::write(dir.path().join("settings.toml"), text).unwrap();
        }

        assert!(recent::load(dir.path()).is_empty());
        let loaded = input_config::load(dir.path());
        assert!(loaded.problems.is_empty());
        assert_eq!(loaded.table, InputTable::default());
        assert_eq!(loaded.provenance, Provenance::Defaults);

        assert_eq!(
            fs::read_to_string(dir.path().join("recent.toml")).unwrap(),
            old_recent
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("input.toml")).unwrap(),
            old_input
        );
        match settings {
            None => assert!(!dir.path().join("settings.toml").exists()),
            Some(text) => assert_eq!(
                fs::read_to_string(dir.path().join("settings.toml")).unwrap(),
                text
            ),
        }
    }
}

#[test]
fn recent_row_without_path_reads_as_empty() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("settings.toml");
    let src = "[input]\n\n[[input.bindings]]\ntrigger = \"wheel\"\nstacking = \"pan\"\n\n\
               [[recent.entries]]\nname = \"a\"\nfolder = \"/a\"\npath = \"/a\"\nopened_at = 1\n\n\
               [[recent.entries]]\nname = \"b\"\nfolder = \"/b\"\nopened_at = 2\n";
    fs::write(&path, src).unwrap();

    assert!(recent::load(dir.path()).is_empty());
    let loaded = input_config::load(dir.path());
    assert!(loaded.problems.is_empty());
    assert_eq!(
        loaded.table.bindings[0].stacking,
        Some(focusforge_gui::input_map::Action::Pan)
    );
    assert_eq!(fs::read_to_string(&path).unwrap(), src);
}

#[test]
fn updates_load_falls_back_per_key() {
    use focusforge_gui::update_settings::{self, UpdateSettings};

    let absent = tempfile::tempdir().unwrap();
    assert_eq!(
        update_settings::load(absent.path()),
        UpdateSettings::default(),
        "no file reads as on / none"
    );
    assert!(UpdateSettings::default().check_on_start);

    let on_none = UpdateSettings::default();
    let cases = [
        ("[recent]\nkeep = 5\n", on_none.clone()),
        ("[updates]\ncheck_on_start = \"yes\"\n", on_none.clone()),
        ("[updates]\nskipped_version = 3\n", on_none.clone()),
        (
            "[updates]\ncheck_on_start = false\nskipped_version = 3\n",
            UpdateSettings {
                check_on_start: false,
                skipped_version: None,
            },
        ),
        (
            "[updates]\ncheck_on_start = \"yes\"\nskipped_version = \"0.4.0\"\n",
            UpdateSettings {
                check_on_start: true,
                skipped_version: Some("0.4.0".into()),
            },
        ),
    ];
    for (source, expected) in cases {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("settings.toml"), source).unwrap();
        assert_eq!(
            update_settings::load(dir.path()),
            expected,
            "{source:?} must keep each key independent of the other"
        );
    }
}

#[test]
fn updates_save_round_trips_and_keeps_siblings() {
    use focusforge_gui::update_settings::{self, UpdateSettings};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("settings.toml");
    let sibling = "# my notes\n[recent]\nkeep = \"yes\" # hand edited\n";
    fs::write(&path, sibling).unwrap();

    let unset = UpdateSettings {
        check_on_start: false,
        skipped_version: None,
    };
    update_settings::save(dir.path(), &unset).unwrap();
    let saved = fs::read_to_string(&path).unwrap();
    assert!(saved.contains("check_on_start = false"), "{saved}");
    assert!(
        !saved.contains("skipped_version"),
        "an unset skip is omitted: {saved}"
    );
    assert_eq!(update_settings::load(dir.path()), unset);

    let set = UpdateSettings {
        check_on_start: true,
        skipped_version: Some("1.2.3".into()),
    };
    update_settings::save(dir.path(), &set).unwrap();
    let saved = fs::read_to_string(&path).unwrap();
    assert!(saved.contains("skipped_version = \"1.2.3\""), "{saved}");
    assert_eq!(update_settings::load(dir.path()), set);
    assert!(
        saved.starts_with(sibling),
        "the hand-edited sibling table stays byte-identical: {saved}"
    );
}

fn brush_values(overrides: &[(&str, ParamValue)]) -> ParamValues {
    let mut values = EditorSettings::default().functions["brush"].clone();
    for (key, value) in overrides {
        values.insert((*key).to_string(), value.clone());
    }
    values
}

fn brush_settings(values: ParamValues) -> EditorSettings {
    EditorSettings {
        functions: BTreeMap::from([("brush".to_string(), values)]),
    }
}

fn float(value: f64) -> ParamValue {
    ParamValue::Float(value)
}

fn mode(id: &str) -> ParamValue {
    ParamValue::Enum(id.to_string())
}

#[test]
fn editor_function_sets_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("settings.toml");

    let defaults = EditorSettings::default();
    assert_eq!(
        brush_values(&[]),
        defaults.functions["brush"],
        "the defaults are the registry's"
    );
    assert_eq!(
        defaults.functions.keys().collect::<Vec<_>>(),
        ["brush"],
        "a function without settings has no block"
    );
    assert_eq!(editor_settings::load(dir.path()), defaults);
    assert!(!path.exists(), "load writes nothing when there is no file");

    let cases = [
        brush_values(&[
            ("size", float(2000.0)),
            ("softness", float(37.5)),
            ("opacity", float(80.0)),
            ("mode", mode("darken")),
            ("preview", ParamValue::Bool(true)),
        ]),
        brush_values(&[("size", float(1.0)), ("softness", float(0.0))]),
        brush_values(&[("size", float(16384.0)), ("opacity", float(1.0))]),
        brush_values(&[("mode", mode("detail"))]),
        brush_values(&[]),
    ];
    for values in cases {
        let settings = brush_settings(values);
        editor_settings::save(dir.path(), &settings).unwrap();
        let table: toml::Table = fs::read_to_string(&path).unwrap().parse().unwrap();
        let editor = table["editor"].as_table().unwrap();
        assert_eq!(editor.keys().collect::<Vec<_>>(), ["brush"], "{table}");
        assert!(
            editor["brush"].as_table().is_some_and(|b| b.len() == 5),
            "{table}"
        );
        assert_eq!(editor_settings::load(dir.path()), settings, "{table}");
    }

    let text = fs::read_to_string(&path).unwrap();
    assert_eq!(text.matches("[editor.brush]").count(), 1, "{text}");
    assert!(!text.contains("pipette"), "{text}");

    // A TOML integer where a float is declared loads as that float.
    fs::write(&path, "[editor.brush]\nopacity = 80\nsize = 100\n").unwrap();
    let loaded = editor_settings::load(dir.path());
    assert_eq!(loaded.functions["brush"]["opacity"], float(80.0));
    assert_eq!(loaded.functions["brush"]["size"], float(100.0));
}

#[test]
fn editor_function_set_invalid_values_fall_back_per_value() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("settings.toml");

    let valid = [
        ("size", float(300.0)),
        ("softness", float(37.5)),
        ("opacity", float(80.0)),
        ("mode", mode("lighten")),
        ("preview", ParamValue::Bool(true)),
    ];
    let valid_toml =
        "size = 300.0\nsoftness = 37.5\nopacity = 80\nmode = \"lighten\"\npreview = true\n";
    fs::write(&path, format!("[editor.brush]\n{valid_toml}")).unwrap();
    assert_eq!(
        editor_settings::load(dir.path()),
        brush_settings(brush_values(&valid)),
        "a well-formed block is read, so the cases below are not defaults by accident"
    );

    // One bad line replaces its valid twin; every other value stays.
    let bad: [(&str, &str, &str); 11] = [
        ("opacity", "opacity = 0", "opacity below the minimum"),
        ("softness", "softness = 250", "softness above the maximum"),
        ("size", "size = 20000", "size above the maximum"),
        ("size", "size = nan", "size not finite"),
        ("size", "size = \"big\"", "size as a string"),
        ("preview", "preview = 1", "preview as an integer"),
        ("opacity", "opacity = true", "opacity as a boolean"),
        ("mode", "mode = \"screen\"", "unknown mode"),
        ("mode", "mode = 3", "mode as an integer"),
        ("softness", "softness = [1, 2]", "softness as an array"),
        ("size", "size = { a = 1 }", "size as an inline table"),
    ];
    for (key, line, case) in bad {
        let mut lines: Vec<&str> = valid_toml.lines().filter(|l| !l.starts_with(key)).collect();
        lines.push(line);
        lines.push("unknown = 5");
        let contents = format!("[editor.brush]\n{}\n", lines.join("\n"));
        fs::write(&path, &contents).unwrap();
        let mut expected = valid.to_vec();
        expected.retain(|(k, _)| *k != key);
        assert_eq!(
            editor_settings::load(dir.path()),
            brush_settings(brush_values(&expected)),
            "{case}"
        );
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            contents,
            "{case}: untouched"
        );
    }

    let structural: [(&str, &[u8]); 8] = [
        ("empty file", b""),
        ("no [editor] table", b"[recent]\nx = 1\n"),
        ("no brush block", b"[editor]\nother = true\n"),
        ("[editor.brush] is not a table", b"[editor]\nbrush = 3\n"),
        ("[editor] is not a table", b"editor = true\n"),
        ("not TOML", b"[editor.brush\nsize = 5 ===\n"),
        (
            "non-UTF-8",
            b"[input]\n# \xff\xfe\n[editor.brush]\nsize = 5\n",
        ),
        ("empty brush block", b"[editor.brush]\n"),
    ];
    for (case, contents) in structural {
        fs::write(&path, contents).unwrap();
        assert_eq!(
            editor_settings::load(dir.path()),
            EditorSettings::default(),
            "{case}"
        );
        assert_eq!(fs::read(&path).unwrap(), contents, "{case}: file untouched");
    }
}

#[test]
fn editor_function_set_save_failure_leaves_file_untouched() {
    use focusforge_gui::settings::WriteError;

    let on = brush_settings(brush_values(&[("preview", ParamValue::Bool(true))]));
    type Case<'a> = (&'a str, &'a [u8], fn(&WriteError) -> bool);
    let files: [Case; 2] = [
        ("unparseable", b"[editor\npreview = false ===\n", |e| {
            matches!(e, WriteError::Parse { .. })
        }),
        ("non-UTF-8", b"[input]\n# \xff\xfe garbage\n", |e| {
            matches!(e, WriteError::CouldNotRead { .. })
        }),
    ];
    for (case, original, expected) in files {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        fs::write(&path, original).unwrap();

        let err = editor_settings::save(dir.path(), &on).expect_err(case);
        assert!(expected(&err), "{case}: wrong error: {err:?}");

        let mut controller = common::fused_tab("editor_save_failure", 1);
        controller.install_recent(Vec::new(), dir.path().to_path_buf());
        controller.toggle_brush_preview();
        assert!(
            controller.brush_preview(),
            "{case}: the session still flips"
        );
        controller.set_brush_mode(focusforge_gui::job::BrushMode::Darken);
        assert_eq!(
            controller.brush_toolbar_view().mode,
            focusforge_gui::job::BrushMode::Darken,
            "{case}: the mode still changes"
        );
        assert_eq!(fs::read(&path).unwrap(), original, "{case}: file untouched");
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("focusforge");
        fs::create_dir_all(&sub).unwrap();
        fs::set_permissions(&sub, fs::Permissions::from_mode(0o500)).unwrap();

        let err = editor_settings::save(&sub, &on).expect_err("unwritable dir");
        assert!(
            matches!(err, WriteError::Write { .. }),
            "unwritable dir: wrong error: {err:?}"
        );
        let mut controller = common::fused_tab("editor_save_unwritable", 1);
        controller.install_recent(Vec::new(), sub.clone());
        controller.toggle_brush_preview();
        assert!(controller.brush_preview(), "unwritable dir: session flips");
        assert!(!sub.join("settings.toml").exists());

        fs::set_permissions(&sub, fs::Permissions::from_mode(0o700)).unwrap();
    }
}

#[test]
fn saving_editor_function_sets_keeps_hand_edited_siblings() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("settings.toml");
    let before = "# my notes\n[input]\n# rebinding kept\n\n[recent]\nkeep = \"yes\" # hand edited\n\n\
                  [appearance]\npresentation = \"large\" # chosen\n\n[zzz]\n# unknown table\nx = [1, 2] # c\n";
    fs::write(&path, before).unwrap();

    let settings = brush_settings(brush_values(&[("preview", ParamValue::Bool(true))]));
    editor_settings::save(dir.path(), &settings).unwrap();
    let saved = fs::read_to_string(&path).unwrap();
    assert!(
        saved.starts_with(before),
        "siblings byte-identical: {saved}"
    );
    assert!(saved.contains("preview = true"), "{saved}");
    assert_eq!(editor_settings::load(dir.path()), settings);

    // Rewriting an `[editor]` table that sits between siblings changes only
    // that table.
    let after = "# tail\n[zzz2]\n# unknown table\ny = [3] # c\n";
    let middle = format!("{before}[editor.brush]\npreview = true\n\n{after}");
    fs::write(&path, &middle).unwrap();
    let settings = brush_settings(brush_values(&[("size", float(200.0))]));
    editor_settings::save(dir.path(), &settings).unwrap();
    let saved = fs::read_to_string(&path).unwrap();
    assert!(saved.starts_with(before), "leading siblings kept: {saved}");
    assert!(saved.ends_with(after), "trailing sibling kept: {saved}");
    assert!(saved.contains("size = 200.0"), "{saved}");
    assert_eq!(saved.matches("[editor.brush]").count(), 1, "{saved}");
    assert_eq!(editor_settings::load(dir.path()), settings);

    // `[editor]` first.
    let first = format!("[editor]\n[editor.brush]\nsize = 5.0\n\n{before}");
    fs::write(&path, &first).unwrap();
    editor_settings::save(dir.path(), &settings).unwrap();
    let saved = fs::read_to_string(&path).unwrap();
    assert!(saved.ends_with(before), "trailing siblings kept: {saved}");
    assert_eq!(editor_settings::load(dir.path()), settings);
}

#[test]
fn legacy_editor_preview_key_is_read_into_the_brush_set() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("settings.toml");
    let on = brush_values(&[("preview", ParamValue::Bool(true))]);

    fs::write(&path, "[editor]\npreview = true\n").unwrap();
    assert_eq!(
        editor_settings::load(dir.path()),
        brush_settings(on.clone())
    );

    // The block's own key wins over the legacy one.
    let both = "[editor]\npreview = true\n\n[editor.brush]\npreview = false\nsize = 90\n";
    fs::write(&path, both).unwrap();
    let loaded = editor_settings::load(dir.path());
    assert_eq!(
        loaded,
        brush_settings(brush_values(&[("size", float(90.0))]))
    );
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        both,
        "load writes nothing"
    );

    // A legacy value that is not a boolean is no value.
    fs::write(&path, "[editor]\npreview = 1\n").unwrap();
    assert_eq!(editor_settings::load(dir.path()), EditorSettings::default());

    // The next save moves the value into the block and drops the old key.
    fs::write(&path, "[editor]\npreview = true\n").unwrap();
    editor_settings::save(dir.path(), &editor_settings::load(dir.path())).unwrap();
    let table: toml::Table = fs::read_to_string(&path).unwrap().parse().unwrap();
    let editor = table["editor"].as_table().unwrap();
    assert!(!editor.contains_key("preview"), "{table}");
    assert_eq!(editor["brush"]["preview"], toml::Value::Boolean(true));
    assert_eq!(editor_settings::load(dir.path()), brush_settings(on));
}

fn pin_controller(dir: &std::path::Path, name: &str) -> focusforge_gui::AppController {
    let mut c = common::scratch_controller(name);
    c.set_function_bar_capacity(1);
    c.install_recent(vec![], dir.to_path_buf());
    c
}

fn chip_ids(c: &focusforge_gui::AppController) -> Vec<FunctionId> {
    c.function_chips().iter().map(|chip| chip.id).collect()
}

#[test]
fn pins_round_trip_keeps_other_tables() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("settings.toml");
    let before = "# my notes\n[input]\n# rebinding kept\n\n[recent]\nkeep = \"yes\" # hand edited\n\n\
                  [editor.brush]\npreview = true # chosen\n\n[zzz]\n# unknown table\nx = [1, 2] # c\n";
    fs::write(&path, before).unwrap();

    let mut c = pin_controller(dir.path(), "pins_round_trip");
    assert_eq!(chip_ids(&c), FunctionId::ALL);
    c.toggle_function_pin(FunctionId::Pipette);
    let saved = fs::read_to_string(&path).unwrap();
    assert!(
        saved.starts_with(before),
        "siblings byte-identical: {saved}"
    );
    let table: toml::Table = saved.parse().unwrap();
    assert_eq!(
        table["function-bar"]["pinned"].as_array().unwrap(),
        &[toml::Value::String("brush".into())]
    );
    assert!(table["editor"].get("pinned").is_none(), "{saved}");
    assert_eq!(function_bar_settings::load(dir.path()), [FunctionId::BRUSH]);

    c.toggle_function_pin(FunctionId::Pipette);
    assert_eq!(function_bar_settings::load(dir.path()), FunctionId::ALL);
    assert!(fs::read_to_string(&path).unwrap().starts_with(before));

    c.toggle_function_pin(FunctionId::Pipette);
    c.toggle_function_pin(FunctionId::BRUSH);
    assert!(function_bar_settings::load(dir.path()).is_empty());
    let text = fs::read_to_string(&path).unwrap();
    assert!(text.contains("pinned = []"), "{text}");

    c.toggle_function_pin(FunctionId::Pipette);
    let mut restarted = common::scratch_controller("pins_round_trip_restart");
    restarted.set_function_bar_capacity(1);
    restarted.set_pinned_functions(&function_bar_settings::load(dir.path()));
    assert_eq!(chip_ids(&restarted), [FunctionId::Pipette]);
}

#[test]
fn pins_load_tolerates_bad_tables() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("settings.toml");
    let load = || function_bar_settings::load(dir.path());

    assert_eq!(load(), FunctionId::ALL, "no file");
    fs::write(&path, "[recent]\nx = 1\n").unwrap();
    assert_eq!(load(), FunctionId::ALL, "no table");
    fs::write(&path, "[function-bar]\npinned = []\n").unwrap();
    assert!(load().is_empty(), "an explicit empty list stays empty");

    fs::write(
        &path,
        "[function-bar]\npinned = [\"pipette\", \"heal\", \"pipette\", \"brush\"]\n",
    )
    .unwrap();
    assert_eq!(load(), [FunctionId::Pipette, FunctionId::BRUSH]);
    let mut c = common::scratch_controller("pins_load_dupes");
    c.set_function_bar_capacity(1);
    c.set_pinned_functions(&load());
    assert_eq!(chip_ids(&c), FunctionId::ALL, "installed in registry order");

    for wrong in ["function-bar = 3\n", "[function-bar]\npinned = \"brush\"\n"] {
        fs::write(&path, wrong).unwrap();
        assert_eq!(load(), FunctionId::ALL, "{wrong:?}");
    }
    fs::write(&path, "[function-bar]\npinned = [\"brush\", 1]\n").unwrap();
    assert_eq!(
        load(),
        [FunctionId::BRUSH],
        "a non-string entry is dropped alone"
    );
    fs::write(&path, "[function-bar]\nother = 1\n").unwrap();
    assert_eq!(load(), FunctionId::ALL, "a table without pinned");
}

#[test]
fn pins_toggle_never_overwrites_a_file_it_cannot_read() {
    let originals: [&[u8]; 2] = [b"not valid toml {{{", b"[input]\n# \xff\xfe garbage\n"];
    for original in originals {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        fs::write(&path, original).unwrap();

        assert_eq!(function_bar_settings::load(dir.path()), FunctionId::ALL);
        assert!(function_bar_settings::save(dir.path(), &[FunctionId::BRUSH]).is_err());

        let mut c = pin_controller(dir.path(), "pins_unreadable");
        c.toggle_function_pin(FunctionId::Pipette);
        assert_eq!(
            chip_ids(&c),
            [FunctionId::BRUSH],
            "the toggle still applies"
        );
        assert_eq!(fs::read(&path).unwrap(), original, "the file is untouched");
    }
}
