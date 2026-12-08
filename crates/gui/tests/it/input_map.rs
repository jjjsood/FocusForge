// SPDX-License-Identifier: GPL-3.0-only

//! The input table, the loader and the one dispatch point, driven through
//! `AppController` with no window and no fixture images. `Ctrl + Wheel`
//! and `Shift + Wheel` are proven here rather than through a window: the
//! wheel and drag helpers on `i-slint-backend-testing` 1.19.1's public
//! `ElementHandle` carry no keyboard modifiers (slint-ui/slint#13244).

use crate::common;
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use focusforge_core::project::BrushMode;
use focusforge_gui::function_registry::FunctionId;
use focusforge_gui::input_map::{
    Action, ActionEvent, Binding, Button, DEFAULT_BINDINGS, Modifiers, PointerKind, Trigger,
    key_caps,
};
use focusforge_gui::input_map::{InputGroupView, InputRowView, InputTable};
use focusforge_gui::viewport::PaneRect;
use focusforge_gui::{AppController, ChromeKey, OverlayMode, ShellEvent, ShellMode, input_config};

const NONE: Modifiers = Modifiers::NONE;

type EventSink = Arc<dyn Fn(ShellEvent) + Send + Sync>;

fn sink() -> (Arc<Mutex<Vec<ShellEvent>>>, EventSink) {
    let events: Arc<Mutex<Vec<ShellEvent>>> = Arc::new(Mutex::new(Vec::new()));
    let sink_events = events.clone();
    (
        events,
        Arc::new(move |event| sink_events.lock().unwrap().push(event)),
    )
}

/// A controller in editor mode over a tab with a finished stack, the state
/// in which the brush's settings can be edited.
fn fused_editor(name: &str) -> AppController {
    let mut controller = common::fused_tab(name, 1);
    assert!(controller.set_mode(ShellMode::Editor));
    controller
}

// ---------------------------------------------------------------------
// The table itself.
// ---------------------------------------------------------------------

#[test]
fn defaults_match_the_settled_table() {
    // Written out literally rather than derived from the code under test:
    // ten displayed rows map to all trigger keys but the ninth (the paint
    // drag), which is a hidden row.
    let expected = [
        (
            Trigger::Wheel(NONE),
            Some(Action::ZoomAtCursor),
            Some(Action::ZoomAtCursor),
        ),
        (
            Trigger::Wheel(Modifiers { ctrl: true, ..NONE }),
            Some(Action::StepSourceFrame),
            Some(Action::StepSourceFrame),
        ),
        (
            Trigger::Wheel(Modifiers {
                shift: true,
                ..NONE
            }),
            Some(Action::PanHorizontal),
            Some(Action::BrushSize),
        ),
        (
            Trigger::Drag {
                button: Button::Middle,
                mods: NONE,
            },
            Some(Action::Pan),
            Some(Action::Pan),
        ),
        (
            Trigger::Drag {
                button: Button::Left,
                mods: Modifiers {
                    space: true,
                    ..NONE
                },
            },
            Some(Action::Pan),
            Some(Action::Pan),
        ),
        (
            Trigger::Key {
                key: 'z',
                mods: Modifiers { ctrl: true, ..NONE },
            },
            None,
            Some(Action::Undo),
        ),
        (
            Trigger::Key {
                key: 'z',
                mods: Modifiers {
                    ctrl: true,
                    shift: true,
                    ..NONE
                },
            },
            None,
            Some(Action::Redo),
        ),
        (
            Trigger::Click {
                button: Button::Left,
                mods: Modifiers { alt: true, ..NONE },
            },
            Some(Action::PickSourceUnderPointer),
            Some(Action::PickSourceUnderPointer),
        ),
        (
            Trigger::Drag {
                button: Button::Left,
                mods: NONE,
            },
            None,
            Some(Action::Paint),
        ),
    ];
    let mode_keys = [
        ('1', Action::BrushModeNormal),
        ('2', Action::BrushModeLighten),
        ('3', Action::BrushModeDarken),
        ('4', Action::BrushModeDetail),
        ('p', Action::ToggleBrushPreview),
    ];
    let expected: Vec<_> = expected
        .into_iter()
        .chain(
            mode_keys.map(|(key, action)| (Trigger::Key { key, mods: NONE }, None, Some(action))),
        )
        .chain([(
            Trigger::Key {
                key: 'k',
                mods: Modifiers { ctrl: true, ..NONE },
            },
            None,
            Some(Action::OpenFunctionSearch),
        )])
        .chain(
            [
                ('\u{F702}', false, "jog-back"),
                ('\u{F703}', false, "jog-forward"),
                ('\u{F702}', true, "jog-back-fine"),
                ('\u{F703}', true, "jog-forward-fine"),
                ('\u{F70B}', false, "stop-motion"),
            ]
            .map(|(key, shift, name)| {
                let mods = Modifiers { shift, ..NONE };
                (Trigger::Key { key, mods }, Some(action(name)), None)
            }),
        )
        .chain(
            [(false, "toggle-overlay"), (true, "cycle-overlay-mode")].map(|(shift, name)| {
                let mods = Modifiers { shift, ..NONE };
                let bound = Some(action(name));
                (Trigger::Key { key: 'o', mods }, bound, bound)
            }),
        )
        .collect();

    assert_eq!(DEFAULT_BINDINGS.len(), 22);
    assert_eq!(DEFAULT_BINDINGS.len(), expected.len());
    for (i, (binding, (trigger, stacking, editor))) in
        DEFAULT_BINDINGS.iter().zip(expected.iter()).enumerate()
    {
        assert_eq!(binding.trigger, *trigger, "row {i}: trigger");
        assert_eq!(binding.stacking, *stacking, "row {i}: stacking");
        assert_eq!(binding.editor, *editor, "row {i}: editor");
    }

    let cells = |search: bool, input: &str| {
        all_rows(&InputTable::default().display_groups(search))
            .into_iter()
            .find(|row| row.input == input)
            .map(|row| (row.stacking, row.editor))
    };
    assert_eq!(
        cells(false, "P"),
        Some(("—".into(), "Brush preview".into()))
    );
    assert_eq!(cells(false, "Ctrl + K"), None);
    assert_eq!(
        cells(true, "Ctrl + K"),
        Some(("—".into(), "Search tools".into()))
    );

    assert_eq!(
        "open-function-search".parse::<Action>(),
        Ok(Action::OpenFunctionSearch)
    );
    assert_eq!(
        Action::OpenFunctionSearch.to_string(),
        "open-function-search"
    );
    let refusal = "open-fnction-search".parse::<Action>().unwrap_err();
    assert!(
        refusal.to_string().contains("open-function-search"),
        "the accepted names include it: {refusal}"
    );

    assert_eq!(
        "toggle-brush-preview".parse::<Action>(),
        Ok(Action::ToggleBrushPreview)
    );
    assert_eq!(
        Action::ToggleBrushPreview.to_string(),
        "toggle-brush-preview"
    );
    assert!(Action::ALL.contains(&Action::ToggleBrushPreview));
    assert_eq!(Action::ALL.len(), 23);
    for (input, name, label) in [
        ("O", "toggle-overlay", "Overlay"),
        ("Shift + O", "cycle-overlay-mode", "Overlay mode"),
    ] {
        assert_eq!(action(name).to_string(), name);
        assert_eq!(action(name).label(), label);
        assert!(Action::ALL.contains(&action(name)), "{name}");
        assert!(
            refusal.to_string().contains(name),
            "the accepted names include {name}: {refusal}"
        );
        assert_eq!(cells(false, input), Some((label.into(), label.into())));
    }
    for action in Action::ALL {
        assert_eq!(action.to_string().parse::<Action>(), Ok(action));
    }
}

#[test]
fn modes_differ_only_by_declared_overrides() {
    // Only the Shift wheel row, the undo/redo rows, the paint drag and the
    // key rows (mode, preview, function search, motion) differ -- the table's
    // explicit overrides. Every other row's stacking and editor columns must
    // match.
    let overridden = [2usize, 5, 6, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19];
    let table = InputTable::default();
    for (i, binding) in table.bindings.iter().enumerate() {
        if overridden.contains(&i) {
            assert_ne!(
                binding.stacking, binding.editor,
                "row {i} was expected to carry an explicit override"
            );
        } else {
            assert_eq!(
                binding.stacking, binding.editor,
                "row {i} was expected to match across modes"
            );
        }
    }
}

// ---------------------------------------------------------------------
// The config file.
// ---------------------------------------------------------------------

fn action(name: &str) -> Action {
    name.parse().unwrap_or_else(|e| panic!("{e}"))
}

#[test]
fn named_key_triggers_round_trip() {
    for (name, key) in [
        ("arrow-left", '\u{F702}'),
        ("arrow-right", '\u{F703}'),
        ("esc", '\u{1B}'),
        ("f8", '\u{F70B}'),
        ("p", 'p'),
        ("\u{e9}", '\u{e9}'),
    ] {
        for (prefix, ctrl, shift, alt) in [
            ("", false, false, false),
            ("shift+", false, true, false),
            ("ctrl+alt+", true, false, true),
        ] {
            let spelling = format!("{prefix}{name}");
            let mods = Modifiers {
                ctrl,
                shift,
                alt,
                ..NONE
            };
            let trigger = Trigger::Key { key, mods };
            assert_eq!(spelling.parse::<Trigger>(), Ok(trigger), "{spelling}");
            assert_eq!(trigger.to_string(), spelling);
        }
    }

    let caps = |s: &str| key_caps(&s.parse().unwrap());
    assert_eq!(caps("shift+arrow-left"), ["Shift", "\u{2190}"]);
    assert_eq!(caps("arrow-right"), ["\u{2192}"]);
    assert_eq!(caps("esc"), ["Esc"]);
    assert_eq!(caps("f8"), ["F8"]);

    let refusal = "arrow-up".parse::<Trigger>().unwrap_err().to_string();
    assert!(
        refusal.contains("arrow-left, arrow-right, esc, f8"),
        "{refusal}"
    );
}

#[test]
fn motion_rows_show_in_their_own_group() {
    let row = |input: &str, stacking: &str| InputRowView {
        input: input.into(),
        stacking: stacking.into(),
        editor: "\u{2014}".into(),
    };
    for search in [false, true] {
        let groups = InputTable::default().display_groups(search);
        let [.., motion, window] = groups.as_slice() else {
            panic!("{groups:?}");
        };
        assert_eq!(motion.heading, "MOTION");
        assert_eq!(
            motion.rows,
            [
                row("\u{2190} / Shift + \u{2190}", "Jog back / Jog back (fine)"),
                row(
                    "\u{2192} / Shift + \u{2192}",
                    "Jog forward / Jog forward (fine)"
                ),
                row("F8", "Stop motion"),
            ]
        );
        assert_eq!(window.heading, "WINDOW");
        assert_eq!(
            window.rows,
            [InputRowView {
                input: "Esc".into(),
                stacking: "Close panel".into(),
                editor: "Close panel".into(),
            }]
        );
    }
}

#[test]
fn motion_actions_rebind_from_the_settings_file() {
    let load = |rows: String| {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("settings.toml"), format!("[input]\n{rows}")).unwrap();
        let loaded = input_config::load(dir.path());
        assert!(loaded.problems.is_empty(), "{:?}", loaded.problems);
        loaded.table
    };
    let table = load(
        row_toml("arrow-left", Some(action("jog-forward")), None)
            + &row_toml("arrow-right", Some(action("jog-back")), None)
            + &row_toml("f8", None, None),
    );
    let mut expected = InputTable::default();
    expected.bindings[15].stacking = Some(action("jog-forward"));
    expected.bindings[16].stacking = Some(action("jog-back"));
    expected.bindings[19].stacking = None;
    assert_eq!(table, expected);

    let older = load(row_toml("wheel", Some(Action::Pan), Some(Action::Pan)));
    assert_eq!(older.bindings.len(), 22);
    assert_eq!(older.bindings[15..], DEFAULT_BINDINGS[15..]);

    let dir = tempfile::tempdir().unwrap();
    let written = fs::read_to_string(input_config::write_defaults(dir.path()).unwrap()).unwrap();
    let (header, rows) = written
        .split_once("[[input.bindings]]")
        .expect("binding rows after the header");
    for name in [
        "jog-back",
        "jog-forward",
        "jog-back-fine",
        "jog-forward-fine",
        "stop-motion",
        "open-function-search",
    ] {
        assert!(
            header.split([' ', ',', '.', '\n']).any(|word| word == name),
            "header names {name}: {header}"
        );
    }
    for (trigger, name) in [
        ("arrow-left", "jog-back"),
        ("arrow-right", "jog-forward"),
        ("shift+arrow-left", "jog-back-fine"),
        ("shift+arrow-right", "jog-forward-fine"),
        ("f8", "stop-motion"),
    ] {
        let row = format!("trigger = \"{trigger}\"\nstacking = \"{name}\"");
        assert!(rows.contains(&row), "{row}: {rows}");
    }
    assert_eq!(input_config::load(dir.path()).table, InputTable::default());
}

fn row_toml(trigger: &str, stacking: Option<Action>, editor: Option<Action>) -> String {
    let mut s = format!("\n[[input.bindings]]\ntrigger = \"{trigger}\"\n");
    if let Some(a) = stacking {
        s.push_str(&format!("stacking = \"{a}\"\n"));
    }
    if let Some(a) = editor {
        s.push_str(&format!("editor = \"{a}\"\n"));
    }
    s
}

#[test]
fn overlay_action_rows_rebind_like_any_other() {
    let toggle = Action::ToggleOverlay;
    let load = |rows: String| {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("settings.toml"), format!("[input]\n{rows}")).unwrap();
        let loaded = input_config::load(dir.path());
        assert!(loaded.problems.is_empty(), "{:?}", loaded.problems);
        loaded
    };
    let key_o = Trigger::Key {
        key: 'o',
        mods: NONE,
    };

    // The toggle's own key given away leaves the toggle with none.
    let table = load(row_toml("o", None, Some(Action::ToggleBrushPreview))).table;
    for mode in [ShellMode::Stacking, ShellMode::Editor] {
        assert_ne!(table.action(&key_o, mode), Some(toggle), "{mode:?}");
    }
    assert_eq!(table.editor_trigger(toggle), None);
    let groups = table.display_groups(false);
    let brush = groups.iter().find(|g| g.heading == "BRUSH").expect("BRUSH");
    assert!(
        brush.rows.contains(&InputRowView {
            input: "O".into(),
            stacking: "—".into(),
            editor: "Brush preview".into(),
        }),
        "{brush:?}"
    );

    // The toggle moved onto the brush preview's key.
    let table = load(row_toml("p", Some(toggle), Some(toggle))).table;
    let key_p = Trigger::Key {
        key: 'p',
        mods: NONE,
    };
    for mode in [ShellMode::Stacking, ShellMode::Editor] {
        assert_eq!(table.action(&key_p, mode), Some(toggle), "{mode:?}");
    }
    assert_eq!(table.editor_trigger(toggle), Some(key_p));

    let (_, problem) =
        expect_one_problem("[[bindings]]\ntrigger = \"o\"\nstacking = \"toggle-overly\"\n");
    match problem {
        input_config::ConfigError::UnknownAction { spelling, line, .. } => {
            assert_eq!(spelling, "toggle-overly");
            assert_eq!(line, 4, "the line of the stacking value in the whole file");
        }
        other => panic!("expected UnknownAction, got {other}"),
    }

    let (_, problem) = expect_one_problem(
        "[[bindings]]\ntrigger = \"shift+o\"\nstacking = \"pan\"\n\n\
         [[bindings]]\ntrigger = \"shift+o\"\neditor = \"pan\"\n",
    );
    match problem {
        input_config::ConfigError::DuplicateTrigger { trigger, .. } => {
            assert_eq!(trigger, "shift+o");
        }
        other => panic!("expected DuplicateTrigger, got {other}"),
    }

    // A file listing only the rows before the overlay keys.
    let older = load(
        DEFAULT_BINDINGS[..20]
            .iter()
            .map(|b| row_toml(&b.trigger.to_string(), b.stacking, b.editor))
            .collect(),
    );
    assert_eq!(older.table, InputTable::default());
    assert!(
        matches!(
            older.provenance,
            input_config::Provenance::File { overridden: 0, .. }
        ),
        "{:?}",
        older.provenance
    );

    let dir = tempfile::tempdir().unwrap();
    let written = fs::read_to_string(input_config::write_defaults(dir.path()).unwrap()).unwrap();
    let (header, _) = written
        .split_once("[[input.bindings]]")
        .expect("binding rows after the header");
    for name in ["toggle-overlay", "cycle-overlay-mode"] {
        assert!(
            header.split([' ', ',', '.', '\n']).any(|word| word == name),
            "header names {name}: {header}"
        );
    }
}

#[test]
fn user_file_overrides_a_default() {
    // A row matches a default **by trigger identity**: every row below
    // keeps its default trigger spelling and overrides only the action it
    // names, which is what a file row can unambiguously do against this
    // table's fixed thirteen-trigger layout. (Renaming *which* physical
    // gesture performs an action -- e.g. moving `Pan` from `middle-drag`
    // onto `right-drag` -- is refused instead: the schema has no field
    // identifying which default row an unrecognised trigger is meant to
    // replace.)
    let dir = tempfile::tempdir().unwrap();
    let defaults = InputTable::default();

    let mut toml = String::from("[input]\n");
    for (i, binding) in defaults.bindings.iter().enumerate() {
        if i == 7 {
            // Left absent on purpose -- must keep its default.
            continue;
        }
        let (stacking, editor) = if i == 3 {
            // Override the `middle-drag` row's action assignment -- still
            // its default trigger, a different action.
            (Some(Action::PickSourceUnderPointer), Some(Action::Pan))
        } else {
            (binding.stacking, binding.editor)
        };
        toml.push_str(&row_toml(&binding.trigger.to_string(), stacking, editor));
    }
    fs::write(dir.path().join("settings.toml"), &toml).unwrap();

    let loaded = input_config::load(dir.path());
    assert!(
        loaded.problems.is_empty(),
        "unexpected problems: {:?}",
        loaded
            .problems
            .iter()
            .map(|e| e.to_string())
            .collect::<Vec<_>>()
    );

    assert_eq!(
        loaded.table.action(
            &Trigger::Drag {
                button: Button::Middle,
                mods: NONE
            },
            ShellMode::Stacking
        ),
        Some(Action::PickSourceUnderPointer),
        "the overridden row's stacking action must take effect"
    );
    assert_eq!(
        loaded
            .table
            .action(&Trigger::Wheel(NONE), ShellMode::Stacking),
        Some(Action::ZoomAtCursor),
        "an untouched row must keep its default"
    );
    assert_eq!(
        loaded.table.action(
            &Trigger::Click {
                button: Button::Left,
                mods: Modifiers { alt: true, ..NONE }
            },
            ShellMode::Stacking
        ),
        Some(Action::PickSourceUnderPointer),
        "the absent row must keep its default"
    );
    match loaded.provenance {
        input_config::Provenance::File { overridden, .. } => assert_eq!(overridden, 1),
        other => panic!("expected Provenance::File, got {other:?}"),
    }
}

#[test]
fn partial_out_of_order_single_row_config_leaves_other_rows_at_default() {
    // A config file that is not a full in-order transcript of the
    // defaults must not shift or delete unrelated rows. A one-row file
    // naming a trigger that is *not* the table's first row is exactly the
    // case an `enumerate()`-indexed merge would get wrong -- it would
    // clobber `bindings[0]` (the wheel row) regardless of which trigger
    // the lone row actually named.
    let dir = tempfile::tempdir().unwrap();
    let toml = "[input]\n\n[[input.bindings]]\ntrigger = \"shift+wheel\"\nstacking = \"pan\"\neditor = \"brush-size\"\n";
    fs::write(dir.path().join("settings.toml"), toml).unwrap();

    let loaded = input_config::load(dir.path());
    assert!(
        loaded.problems.is_empty(),
        "unexpected problems: {:?}",
        loaded
            .problems
            .iter()
            .map(|e| e.to_string())
            .collect::<Vec<_>>()
    );

    let defaults = InputTable::default();

    // The touched row: `stacking` changed, `editor` unchanged.
    assert_eq!(
        loaded.table.action(
            &Trigger::Wheel(Modifiers {
                shift: true,
                ..NONE
            }),
            ShellMode::Stacking
        ),
        Some(Action::Pan),
        "the overridden row must take effect"
    );
    assert_eq!(
        loaded.table.action(
            &Trigger::Wheel(Modifiers {
                shift: true,
                ..NONE
            }),
            ShellMode::Editor
        ),
        Some(Action::BrushSize)
    );

    // Every other default trigger, including `wheel` itself, must resolve
    // exactly as the defaults do: the file's one custom row names
    // `shift+wheel`, leaving plain `wheel` still bound to its default action.
    for binding in defaults.bindings.iter() {
        if binding.trigger
            == (Trigger::Wheel(Modifiers {
                shift: true,
                ..NONE
            }))
        {
            continue;
        }
        assert_eq!(
            loaded.table.action(&binding.trigger, ShellMode::Stacking),
            binding.stacking,
            "trigger {:?} (stacking) must be untouched",
            binding.trigger
        );
        assert_eq!(
            loaded.table.action(&binding.trigger, ShellMode::Editor),
            binding.editor,
            "trigger {:?} (editor) must be untouched",
            binding.trigger
        );
    }

    match loaded.provenance {
        input_config::Provenance::File { overridden, .. } => assert_eq!(overridden, 1),
        other => panic!("expected Provenance::File, got {other:?}"),
    }
}

#[test]
fn missing_config_is_not_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let loaded = input_config::load(dir.path());
    assert!(loaded.problems.is_empty());
    assert_eq!(loaded.table, InputTable::default());
    assert_eq!(loaded.provenance, input_config::Provenance::Defaults);
}

#[test]
fn first_run_writes_the_defaults() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("settings.toml");
    // An `[recent]` table already in the file must survive the write.
    fs::write(
        &target,
        "[recent]\n[[recent.entries]]\nname = \"a\"\nfolder = \"/a\"\nopened_at = 1\n",
    )
    .unwrap();

    let written = input_config::write_defaults(dir.path()).unwrap();
    assert_eq!(written, target);
    assert!(written.exists());
    let contents = fs::read_to_string(&written).unwrap();
    assert!(contents.contains("[input]"));
    assert!(!contents.contains("version"), "{contents}");
    assert!(contents.contains("trigger = \"wheel\""));
    assert!(
        contents.contains("# FocusForge input map."),
        "the header comment block must be written: {contents}"
    );
    assert!(
        contents.contains("[recent]") && contents.contains("name = \"a\""),
        "an existing [recent] table must survive: {contents}"
    );
}

#[test]
fn written_defaults_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    input_config::write_defaults(dir.path()).unwrap();

    let contents = fs::read_to_string(dir.path().join("settings.toml")).unwrap();
    let (header, rows) = contents
        .split_once("[[input.bindings]]")
        .expect("the file holds binding rows after its header");
    for spelling in [
        "brush-mode-normal",
        "brush-mode-lighten",
        "brush-mode-darken",
        "brush-mode-detail",
    ] {
        assert!(header.contains(spelling), "header names {spelling}");
        assert!(
            rows.contains(&format!("editor = \"{spelling}\"")),
            "a row binds {spelling}"
        );
    }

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
    assert_eq!(loaded.table, InputTable::default());
    match loaded.provenance {
        input_config::Provenance::File { path, overridden } => {
            assert_eq!(overridden, 0);
            assert_eq!(path, dir.path().join("settings.toml"));
        }
        other => panic!("expected Provenance::File, got {other:?}"),
    }
}

#[cfg(unix)]
#[test]
fn unwritable_config_dir_is_not_fatal() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let sub = dir.path().join("focusforge");
    fs::create_dir_all(&sub).unwrap();
    fs::set_permissions(&sub, fs::Permissions::from_mode(0o500)).unwrap();

    let result = input_config::write_defaults(&sub);
    assert!(
        result.is_err(),
        "an unwritable config dir must not silently succeed"
    );

    // Restore so the tempdir's own drop-cleanup can remove it.
    fs::set_permissions(&sub, fs::Permissions::from_mode(0o700)).unwrap();

    // Not fatal: loading from the same directory still yields the
    // defaults, never a panic.
    let loaded = input_config::load(&sub);
    assert_eq!(loaded.table, InputTable::default());
}

/// Writes `toml` (the bare top-level shape: `[[bindings]]` rows) as
/// `settings.toml`'s `[input]` table, loads it, and asserts the load fell
/// back to the defaults with exactly one problem -- the common shape every
/// case below shares. Returns that problem alongside the path it was written
/// to, so a caller can still check a path- or spelling-specific field.
fn expect_one_problem(toml: &str) -> (PathBuf, input_config::ConfigError) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("settings.toml");
    let body = format!(
        "[input]\n{}",
        toml.replace("[[bindings]]", "[[input.bindings]]")
    );
    fs::write(&path, body).unwrap();
    let loaded = input_config::load(dir.path());
    assert_eq!(loaded.table, InputTable::default());
    assert_eq!(
        loaded.problems.len(),
        1,
        "expected exactly one problem: {:?}",
        loaded
            .problems
            .iter()
            .map(|e| e.to_string())
            .collect::<Vec<_>>()
    );
    let mut problems = loaded.problems;
    (path, problems.remove(0))
}

#[test]
fn bad_config_is_refused_by_name() {
    // Malformed TOML syntax.
    {
        let (path, problem) = expect_one_problem("[[bindings]\n");
        assert!(matches!(problem, input_config::ConfigError::Parse { .. }));
        assert!(problem.to_string().contains(&path.display().to_string()));
    }

    // Unknown action name.
    {
        let (path, problem) =
            expect_one_problem("[[bindings]]\ntrigger = \"wheel\"\nstacking = \"levitate\"\n");
        match problem {
            input_config::ConfigError::UnknownAction {
                spelling, path: p, ..
            } => {
                assert_eq!(spelling, "levitate");
                assert_eq!(p, path);
            }
            other => panic!("expected UnknownAction, got {other}"),
        }
    }

    // Unknown trigger spelling.
    {
        let (_, problem) =
            expect_one_problem("[[bindings]]\ntrigger = \"banana-drag\"\nstacking = \"pan\"\n");
        match problem {
            input_config::ConfigError::UnknownTrigger { spelling, .. } => {
                assert_eq!(spelling, "banana-drag");
            }
            other => panic!("expected UnknownTrigger, got {other}"),
        }
    }

    // A trigger that parses but names none of the table's nine default
    // triggers -- the table's rows are display-indexed, so a trigger it has
    // no row for cannot be shown.
    {
        let (_, problem) =
            expect_one_problem("[[bindings]]\ntrigger = \"right-click\"\nstacking = \"pan\"\n");
        match problem {
            input_config::ConfigError::UnknownTrigger { spelling, .. } => {
                assert_eq!(spelling, "right-click");
            }
            other => panic!("expected UnknownTrigger, got {other}"),
        }
    }

    // An `alt+wheel` row is a trigger the table has no row for: it refuses
    // the whole table, the valid `shift+wheel` row before it included.
    {
        let (_, problem) = expect_one_problem(
            "[[bindings]]\ntrigger = \"shift+wheel\"\nstacking = \"pan\"\n\n\
             [[bindings]]\ntrigger = \"alt+wheel\"\nstacking = \"pan\"\n",
        );
        match problem {
            input_config::ConfigError::UnknownTrigger { spelling, line, .. } => {
                assert_eq!(spelling, "alt+wheel");
                assert_eq!(line, 7, "the line of the trigger key in the whole file");
            }
            other => panic!("expected UnknownTrigger, got {other}"),
        }
    }

    // Duplicate trigger within one mode.
    {
        let (_, problem) = expect_one_problem(
            "[[bindings]]\ntrigger = \"wheel\"\nstacking = \"zoom-at-cursor\"\n\n\
             [[bindings]]\ntrigger = \"wheel\"\nstacking = \"pan\"\n",
        );
        assert!(matches!(
            problem,
            input_config::ConfigError::DuplicateTrigger { .. }
        ));
    }
}

// ---------------------------------------------------------------------
// The dispatch point.
// ---------------------------------------------------------------------

#[test]
fn drag_emits_start_update_end() {
    let mut controller = AppController::new();
    let (events, cb) = sink();
    controller.set_sink(cb);

    controller.pointer(PointerKind::Down, Button::Middle, 10.0, 10.0, NONE);
    controller.pointer_moved(15.0, 12.0);
    controller.pointer_moved(20.0, 8.0);
    controller.pointer(PointerKind::Up, Button::Middle, 20.0, 8.0, NONE);

    let got = events.lock().unwrap().clone();
    assert_eq!(got.len(), 4);
    assert!(matches!(
        &got[0],
        ShellEvent::Input(ActionEvent::Start { action: Action::Pan, x, y })
            if (*x - 10.0).abs() < 1e-6 && (*y - 10.0).abs() < 1e-6
    ));
    assert!(matches!(
        &got[1],
        ShellEvent::Input(ActionEvent::Update { action: Action::Pan, dx, dy })
            if (*dx - 5.0).abs() < 1e-6 && (*dy - 2.0).abs() < 1e-6
    ));
    assert!(matches!(
        &got[2],
        ShellEvent::Input(ActionEvent::Update { action: Action::Pan, dx, dy })
            if (*dx - 5.0).abs() < 1e-6 && (*dy + 4.0).abs() < 1e-6
    ));
    assert!(matches!(
        &got[3],
        ShellEvent::Input(ActionEvent::End {
            action: Action::Pan
        })
    ));
}

#[test]
fn drag_survives_the_leading_move_kind_pointer_event() {
    // Drives the exact sequence of Slint-shaped callback invocations the
    // real window's `pointer-event`/`moved` handlers produce: `pointer-event`
    // fires with `PointerEventKind::Move` on the *first* mouse movement of a
    // drag, before `moved` (`i-slint-core` 1.19.1's `TouchArea`
    // implementation). Folding that `Move` into `PointerKind::Up` would end
    // the drag after zero `ActionUpdate`s. `drag_emits_start_update_end`
    // above never catches this: it drives `pointer_moved` directly and
    // never interleaves the `pointer-event(Move)` callback at all.
    let mut controller = AppController::new();
    let (events, cb) = sink();
    controller.set_sink(cb);

    controller.pointer(PointerKind::Down, Button::Middle, 10.0, 10.0, NONE);
    // The real window's leading `pointer-event(Move)` -- must be a no-op.
    controller.pointer(PointerKind::Move, Button::Middle, 12.0, 11.0, NONE);
    controller.pointer_moved(15.0, 12.0);
    controller.pointer_moved(20.0, 8.0);
    controller.pointer(PointerKind::Up, Button::Middle, 20.0, 8.0, NONE);

    let got = events.lock().unwrap().clone();
    assert_eq!(
        got.len(),
        4,
        "the interleaved Move must emit nothing: {got:?}"
    );
    assert!(matches!(
        &got[0],
        ShellEvent::Input(ActionEvent::Start { action: Action::Pan, x, y })
            if (*x - 10.0).abs() < 1e-6 && (*y - 10.0).abs() < 1e-6
    ));
    assert!(matches!(
        &got[1],
        ShellEvent::Input(ActionEvent::Update { action: Action::Pan, dx, dy })
            if (*dx - 5.0).abs() < 1e-6 && (*dy - 2.0).abs() < 1e-6
    ));
    assert!(matches!(
        &got[2],
        ShellEvent::Input(ActionEvent::Update { action: Action::Pan, dx, dy })
            if (*dx - 5.0).abs() < 1e-6 && (*dy + 4.0).abs() < 1e-6
    ));
    assert!(matches!(
        &got[3],
        ShellEvent::Input(ActionEvent::End {
            action: Action::Pan
        })
    ));
}

#[test]
fn cancelled_grab_ends_the_drag() {
    let mut controller = AppController::new();
    let (events, cb) = sink();
    controller.set_sink(cb);

    controller.pointer(PointerKind::Down, Button::Middle, 0.0, 0.0, NONE);
    // A cancelled grab is forwarded as `PointerKind::Up` -- it must not
    // leave the drag live.
    controller.pointer(PointerKind::Up, Button::Middle, 0.0, 0.0, NONE);
    controller.pointer_moved(50.0, 50.0);

    let got = events.lock().unwrap().clone();
    assert_eq!(got.len(), 2, "the moved-after-cancel must emit nothing");
    assert!(matches!(
        &got[1],
        ShellEvent::Input(ActionEvent::End {
            action: Action::Pan
        })
    ));
}

#[test]
fn space_drag_is_a_table_row() {
    let mut controller = AppController::new();
    let (events, cb) = sink();
    controller.set_sink(cb);

    controller.key(true, " ", NONE);
    assert!(controller.space_held());

    let space = Modifiers {
        space: true,
        ..NONE
    };
    controller.pointer(PointerKind::Down, Button::Left, 0.0, 0.0, space);
    controller.pointer(PointerKind::Up, Button::Left, 0.0, 0.0, space);
    let got = events.lock().unwrap().clone();
    assert!(matches!(
        &got[0],
        ShellEvent::Input(ActionEvent::Start {
            action: Action::Pan,
            ..
        })
    ));

    // Releasing space stops it resolving.
    controller.key(false, " ", NONE);
    assert!(!controller.space_held());
    events.lock().unwrap().clear();
    controller.pointer(PointerKind::Down, Button::Left, 0.0, 0.0, NONE);
    assert!(
        events.lock().unwrap().is_empty(),
        "a plain left-drag must not resolve"
    );
}

#[test]
fn focus_loss_clears_space_held() {
    let mut controller = AppController::new();
    controller.key(true, " ", NONE);
    assert!(controller.space_held());
    controller.clear_input_modifiers();
    assert!(!controller.space_held());
}

#[test]
fn horizontal_wheel_resolves_as_shift_wheel() {
    let mut controller = AppController::new();
    let (events, cb) = sink();
    controller.set_sink(cb);

    controller.wheel(12.0, 3.0, 0.0, 0.0, NONE); // delta_x dominant, unmodified
    {
        let got = events.lock().unwrap();
        assert_eq!(got.len(), 1);
        assert!(matches!(
            &got[0],
            ShellEvent::Input(ActionEvent::Fired { action: Action::PanHorizontal, steps })
                if (*steps - 12.0).abs() < 1e-6
        ));
    }
    events.lock().unwrap().clear();

    controller.wheel(
        0.0,
        12.0,
        0.0,
        0.0,
        Modifiers {
            shift: true,
            ..NONE
        },
    );
    {
        let got = events.lock().unwrap();
        assert_eq!(got.len(), 1);
        assert!(matches!(
            &got[0],
            ShellEvent::Input(ActionEvent::Fired { action: Action::PanHorizontal, steps })
                if (*steps - 12.0).abs() < 1e-6
        ));
    }
    events.lock().unwrap().clear();

    // delta_y-dominant is unaffected.
    controller.wheel(1.0, 10.0, 0.0, 0.0, NONE);
    let got = events.lock().unwrap();
    assert!(matches!(
        &got[0],
        ShellEvent::Input(ActionEvent::Fired {
            action: Action::ZoomAtCursor,
            ..
        })
    ));
}

#[test]
fn key_rows_resolve_with_their_modifiers() {
    let mut editor = AppController::new_with_mode_for_test(ShellMode::Editor);
    let (events, cb) = sink();
    editor.set_sink(cb);

    editor.key(true, "z", NONE);
    assert!(
        events.lock().unwrap().is_empty(),
        "plain z must not be a table row"
    );

    editor.key(true, "z", Modifiers { ctrl: true, ..NONE });
    {
        let got = events.lock().unwrap();
        assert!(matches!(
            &got[0],
            ShellEvent::Input(ActionEvent::Fired {
                action: Action::Undo,
                ..
            })
        ));
    }
    events.lock().unwrap().clear();

    editor.key(
        true,
        "z",
        Modifiers {
            ctrl: true,
            shift: true,
            ..NONE
        },
    );
    let got = events.lock().unwrap();
    assert!(matches!(
        &got[0],
        ShellEvent::Input(ActionEvent::Fired {
            action: Action::Redo,
            ..
        })
    ));
    drop(got);

    // Stacking mode: an explicit `—` for both -- neither resolves.
    let mut stacking = AppController::new();
    let (events2, cb2) = sink();
    stacking.set_sink(cb2);
    stacking.key(true, "z", Modifiers { ctrl: true, ..NONE });
    stacking.key(
        true,
        "z",
        Modifiers {
            ctrl: true,
            shift: true,
            ..NONE
        },
    );
    assert!(events2.lock().unwrap().is_empty());
}

#[test]
fn undo_and_redo_are_blocked_under_the_settings_modal() {
    let mut editor = AppController::new_with_mode_for_test(ShellMode::Editor);
    let (events, cb) = sink();
    editor.set_sink(cb);

    editor.open_settings();
    editor.key(true, "z", Modifiers { ctrl: true, ..NONE });
    editor.key(
        true,
        "z",
        Modifiers {
            ctrl: true,
            shift: true,
            ..NONE
        },
    );
    assert!(
        events.lock().unwrap().is_empty(),
        "the default undo/redo chords must raise no event under Settings"
    );

    // A custom binding of undo is blocked too, whatever key it is bound to.
    let mut table = InputTable::default();
    table.bindings.push(Binding {
        trigger: Trigger::Key {
            key: 'y',
            mods: Modifiers { ctrl: true, ..NONE },
        },
        stacking: None,
        editor: Some(Action::Undo),
    });
    editor.install_input_table(table);
    editor.key(true, "y", Modifiers { ctrl: true, ..NONE });
    assert!(events.lock().unwrap().is_empty());

    editor.close_settings();
    editor.key(true, "z", Modifiers { ctrl: true, ..NONE });
    {
        let got = events.lock().unwrap();
        assert!(matches!(
            &got[0],
            ShellEvent::Input(ActionEvent::Fired {
                action: Action::Undo,
                ..
            })
        ));
    }
    events.lock().unwrap().clear();

    editor.key(
        true,
        "z",
        Modifiers {
            ctrl: true,
            shift: true,
            ..NONE
        },
    );
    let got = events.lock().unwrap();
    assert!(matches!(
        &got[0],
        ShellEvent::Input(ActionEvent::Fired {
            action: Action::Redo,
            ..
        })
    ));
}

/// The mode `controller` would paint its next stroke with.
fn brush_mode(controller: &AppController) -> BrushMode {
    controller.brush_toolbar_view().mode
}

fn press_key(controller: &mut AppController, text: &str, mods: Modifiers) {
    controller.key(true, text, mods);
}

#[test]
fn mode_keys_select_each_brush_mode() {
    let mut editor = fused_editor("mode_keys_each");
    let (events, cb) = sink();
    editor.set_sink(cb);

    for (text, mode) in [
        ("3", BrushMode::Darken),
        ("1", BrushMode::Normal),
        ("4", BrushMode::Detail),
        ("2", BrushMode::Lighten),
    ] {
        press_key(&mut editor, text, NONE);
        assert_eq!(brush_mode(&editor), mode, "key {text}");
    }
    assert_eq!(
        fired(&events),
        vec![
            Action::BrushModeDarken,
            Action::BrushModeNormal,
            Action::BrushModeDetail,
            Action::BrushModeLighten,
        ]
    );

    press_key(&mut editor, "3", NONE);
    assert_eq!(editor.brush_toolbar_view().mode, BrushMode::Darken);

    // Shift+1 reports `!` and Ctrl+1 is a different trigger: neither selects.
    let before = brush_mode(&editor);
    press_key(
        &mut editor,
        "!",
        Modifiers {
            shift: true,
            ..NONE
        },
    );
    press_key(&mut editor, "1", Modifiers { ctrl: true, ..NONE });
    assert_eq!(brush_mode(&editor), before);
    assert_eq!(fired(&events), vec![Action::BrushModeDarken]);
}

#[test]
fn mode_actions_rebind_from_the_settings_file() {
    let dir = tempfile::tempdir().unwrap();
    let toml = format!(
        "[input]\n{}",
        row_toml("1", None, Some(Action::BrushModeDetail))
    );
    fs::write(dir.path().join("settings.toml"), toml).unwrap();
    let loaded = input_config::load(dir.path());
    assert!(loaded.problems.is_empty(), "{:?}", loaded.problems);

    let mut editor = fused_editor("mode_rebind");
    editor.install_input_source(&loaded.provenance, &loaded.problems);
    editor.install_input_table(loaded.table);
    press_key(&mut editor, "1", NONE);
    assert_eq!(brush_mode(&editor), BrushMode::Detail);
    press_key(&mut editor, "2", NONE);
    assert_eq!(
        brush_mode(&editor),
        BrushMode::Lighten,
        "other rows keep their defaults"
    );

    let rows = all_rows(&editor.input_groups());
    let row = rows
        .iter()
        .find(|row| row.input == "1")
        .unwrap_or_else(|| panic!("a row for key 1: {rows:?}"));
    assert_eq!(row.editor, "Brush: Detail");
    let (line, refusals) = editor.input_source();
    assert_eq!(line, "1 shortcut changed.");
    assert!(refusals.is_empty());

    // A mode nobody defined is refused by name and line; the table stays whole.
    let (path, problem) =
        expect_one_problem("[[bindings]]\ntrigger = \"1\"\neditor = \"brush-mode-soft\"\n");
    match problem {
        input_config::ConfigError::UnknownAction {
            spelling,
            line,
            path: p,
        } => {
            assert_eq!(spelling, "brush-mode-soft");
            assert_eq!(line, 4, "the line of the editor value in the whole file");
            assert_eq!(p, path);
        }
        other => panic!("expected UnknownAction, got {other}"),
    }
    let mut refused = fused_editor("mode_refused");
    press_key(&mut refused, "2", NONE);
    assert_eq!(brush_mode(&refused), BrushMode::Lighten);
}

#[test]
fn mode_keys_respect_mode_and_modal_blocking() {
    let mut stacking = AppController::new();
    let (events, cb) = sink();
    stacking.set_sink(cb);
    let before = brush_mode(&stacking);
    for text in ["1", "2", "3", "4"] {
        press_key(&mut stacking, text, NONE);
    }
    assert!(events.lock().unwrap().is_empty(), "stacking mode: no event");
    assert_eq!(brush_mode(&stacking), before);

    let mut editor = fused_editor("mode_modal");
    let (events, cb) = sink();
    editor.set_sink(cb);
    editor.open_settings();
    press_key(&mut editor, "3", NONE);
    assert!(
        events.lock().unwrap().is_empty(),
        "settings modal: no event"
    );
    assert_eq!(brush_mode(&editor), BrushMode::Normal);

    editor.close_settings();
    press_key(&mut editor, "3", NONE);
    assert_eq!(fired(&events), vec![Action::BrushModeDarken]);
    assert_eq!(brush_mode(&editor), BrushMode::Darken);
}

/// Drains `events` into the actions fired and whether the editor repainted.
fn fired_and_repainted(events: &Mutex<Vec<ShellEvent>>) -> (Vec<Action>, bool) {
    let repainted = events
        .lock()
        .unwrap()
        .iter()
        .any(|event| matches!(event, ShellEvent::EditorChanged));
    (fired(events), repainted)
}

#[test]
fn overlay_keys_toggle_and_cycle_when_available() {
    let (toggle, cycle) = (Action::ToggleOverlay, Action::CycleOverlayMode);
    let shift = Modifiers {
        shift: true,
        ..NONE
    };
    let mut controller = common::fused_tab("overlay_keys", 1);
    controller.set_overlay_opacity_fraction(0.4);
    let (events, cb) = sink();
    controller.set_sink(cb);

    for mode in [ShellMode::Editor, ShellMode::Stacking] {
        controller.set_mode(mode);
        assert_eq!(controller.mode(), mode);
        assert!(controller.overlay_available(), "{mode:?}");

        for on in [false, true] {
            controller.set_overlay_on(on);
            events.lock().unwrap().clear();
            for expected in [OverlayMode::FocusPeaking, OverlayMode::Depth] {
                press_key(&mut controller, "O", shift);
                assert_eq!(fired_and_repainted(&events), (vec![cycle], true));
                assert_eq!(controller.overlay_mode(), expected, "{mode:?}, on {on}");
                assert_eq!(controller.overlay_view().on, on, "{mode:?}");
                assert_eq!(controller.overlay_view().opacity, 0.4, "{mode:?}");
            }
            for expected in [!on, on] {
                press_key(&mut controller, "o", NONE);
                assert_eq!(fired_and_repainted(&events), (vec![toggle], true));
                assert_eq!(controller.overlay_view().on, expected, "{mode:?}");
                assert_eq!(controller.overlay_mode(), OverlayMode::Depth);
            }
        }

        for mods in [
            Modifiers { ctrl: true, ..NONE },
            Modifiers { alt: true, ..NONE },
        ] {
            press_key(&mut controller, "o", mods);
            assert_eq!(fired_and_repainted(&events), (vec![], false), "{mods:?}");
        }
    }
}

#[test]
fn overlay_keys_are_inert_while_unavailable() {
    let (toggle, cycle) = (Action::ToggleOverlay, Action::CycleOverlayMode);
    let shift = Modifiers {
        shift: true,
        ..NONE
    };
    let mut controller = AppController::new();
    common::open_mantis64_tab(&mut controller, "overlay_keys_inert", 3);
    assert!(!controller.overlay_available(), "no fuse yet");
    let (events, cb) = sink();
    controller.set_sink(cb);
    let on = controller.overlay_view().on;

    press_key(&mut controller, "o", NONE);
    assert_eq!(fired_and_repainted(&events), (vec![toggle], false));
    press_key(&mut controller, "O", shift);
    assert_eq!(fired_and_repainted(&events), (vec![cycle], false));
    assert_eq!(controller.overlay_view().on, on);
    assert_eq!(controller.overlay_mode(), OverlayMode::Depth);

    assert!(controller.start_fuse());
    common::settle_all(&mut controller);
    assert!(controller.overlay_available());
    press_key(&mut controller, "o", NONE);
    press_key(&mut controller, "O", shift);
    assert_eq!(controller.overlay_view().on, !on);
    assert_eq!(controller.overlay_mode(), OverlayMode::FocusPeaking);
}

#[test]
fn escape_closes_the_overlay_mode_list() {
    let mut controller = common::fused_tab("overlay_list_escape", 1);
    controller.set_overlay_mode(OverlayMode::FocusPeaking);
    controller.set_overlay_on(true);
    controller.set_overlay_opacity_fraction(0.4);
    controller.toggle_overlay_mode_menu();
    assert!(controller.overlay_view().menu_open);
    let (events, cb) = sink();
    controller.set_sink(cb);

    assert_eq!(controller.chrome_key("\u{1b}", NONE), ChromeKey::Consumed);
    assert_eq!(fired_and_repainted(&events), (vec![], true));
    let view = controller.overlay_view();
    assert!(!view.menu_open);
    assert!(view.on);
    assert_eq!(view.opacity, 0.4);
    assert_eq!(controller.overlay_mode(), OverlayMode::FocusPeaking);

    assert_eq!(controller.chrome_key("\u{1b}", NONE), ChromeKey::None);
    assert!(!controller.overlay_view().menu_open, "Esc never opens it");
}

#[test]
fn preview_key_toggles_only_in_editor_mode() {
    let mut editor = fused_editor("preview_key");
    let (events, cb) = sink();
    editor.set_sink(cb);
    assert!(!editor.brush_preview(), "the switch starts off");

    press_key(&mut editor, "p", NONE);
    assert_eq!(fired(&events), vec![Action::ToggleBrushPreview]);
    assert!(editor.brush_preview());
    assert!(editor.brush_toolbar_view().preview);
    press_key(&mut editor, "p", NONE);
    assert_eq!(fired(&events), vec![Action::ToggleBrushPreview]);
    assert!(!editor.brush_preview(), "one flip per press");

    editor.key(false, "p", NONE);
    assert!(
        events.lock().unwrap().is_empty(),
        "a release is not a press"
    );
    assert!(!editor.brush_preview());

    for mods in [
        Modifiers { ctrl: true, ..NONE },
        Modifiers {
            shift: true,
            ..NONE
        },
        Modifiers { alt: true, ..NONE },
        Modifiers {
            space: true,
            ..NONE
        },
    ] {
        assert_eq!(
            InputTable::default().action(&Trigger::Key { key: 'p', mods }, ShellMode::Editor),
            None,
            "{mods:?}"
        );
        press_key(&mut editor, "p", mods);
        assert!(events.lock().unwrap().is_empty(), "{mods:?}: no event");
        assert!(!editor.brush_preview(), "{mods:?}");
    }

    editor.open_settings();
    press_key(&mut editor, "p", NONE);
    assert!(
        events.lock().unwrap().is_empty(),
        "settings modal: no event"
    );
    assert!(!editor.brush_preview());
    editor.close_settings();

    editor.toggle_projects_overlay();
    events.lock().unwrap().clear();
    press_key(&mut editor, "p", NONE);
    assert!(fired(&events).is_empty(), "projects overlay: no action");
    assert!(!editor.brush_preview());
    editor.toggle_projects_overlay();

    let mut stacking = AppController::new();
    let (events, cb) = sink();
    stacking.set_sink(cb);
    press_key(&mut stacking, "p", NONE);
    assert!(events.lock().unwrap().is_empty(), "stacking mode: no event");
    assert!(!stacking.brush_preview());

    press_key(&mut editor, "p", NONE);
    assert!(editor.brush_preview(), "unblocked again, the key works");
}

const CTRL: Modifiers = Modifiers {
    ctrl: true,
    ..Modifiers::NONE
};

#[test]
fn open_function_search_key_only_in_editor_mode() {
    let mut plain = fused_editor("search_key_default");
    press_key(&mut plain, "k", CTRL);
    assert!(
        !plain.function_search_open(),
        "no search at the default capacity"
    );

    let mut editor = common::searchable_editor_controller("search_key");
    let (events, cb) = sink();
    editor.set_sink(cb);
    press_key(&mut editor, "k", CTRL);
    assert!(editor.function_search_open());
    assert_eq!(fired(&events), vec![Action::OpenFunctionSearch]);
    assert_eq!(editor.function_search_query(), "");
    assert!(
        editor
            .function_search_groups()
            .iter()
            .flat_map(|g| &g.rows)
            .all(|r| !r.highlighted),
        "no row is marked on open"
    );

    // While open, no table action fires: not the shortcut again, not a mode
    // key, not undo.
    editor.function_search_edited("pi");
    let mode = brush_mode(&editor);
    for (text, mods) in [("k", CTRL), ("2", NONE), ("z", CTRL), ("p", NONE)] {
        press_key(&mut editor, text, mods);
    }
    assert!(
        fired(&events).is_empty(),
        "no action fires under the search"
    );
    assert!(editor.function_search_open());
    assert_eq!(editor.function_search_query(), "pi");
    assert_eq!(brush_mode(&editor), mode);
    assert!(!editor.brush_preview());
    editor.close_function_search();

    for (text, mods) in [
        (
            "k",
            Modifiers {
                shift: true,
                ..CTRL
            },
        ),
        ("k", Modifiers { alt: true, ..NONE }),
        ("k", NONE),
    ] {
        press_key(&mut editor, text, mods);
        assert!(!editor.function_search_open(), "{text} {mods:?}");
    }
    assert!(fired(&events).is_empty());

    editor.open_settings();
    press_key(&mut editor, "k", CTRL);
    assert!(!editor.function_search_open(), "settings modal");
    editor.close_settings();

    editor.toggle_projects_overlay();
    press_key(&mut editor, "k", CTRL);
    assert!(!editor.function_search_open(), "projects overlay");
    editor.toggle_projects_overlay();

    editor.toggle_calculator();
    press_key(&mut editor, "k", CTRL);
    assert!(!editor.function_search_open() && editor.calculator_open());
    editor.close_calculator();

    if let Some(worker) = editor.toggle_analytics() {
        worker.join().expect("count worker");
    }
    press_key(&mut editor, "k", CTRL);
    assert!(!editor.function_search_open() && editor.analytics_open());
    editor.close_analytics();

    assert!(editor.set_mode(ShellMode::Stacking));
    press_key(&mut editor, "k", CTRL);
    assert!(!editor.function_search_open(), "stacking mode");
    assert!(editor.set_mode(ShellMode::Editor));

    press_key(&mut editor, "k", CTRL);
    assert!(
        editor.function_search_open(),
        "unblocked again, the key works"
    );
}

/// Every display row of `groups`, in display order.
fn all_rows(groups: &[InputGroupView]) -> Vec<InputRowView> {
    groups.iter().flat_map(|g| g.rows.iter().cloned()).collect()
}

fn headings(groups: &[InputGroupView]) -> Vec<&'static str> {
    groups.iter().map(|g| g.heading).collect()
}

#[test]
fn input_map_row_follows_search_availability() {
    let mut c = AppController::new();
    let groups = c.input_groups();
    assert_eq!(all_rows(&groups).len(), 16 + 5);
    assert!(!headings(&groups).contains(&"SEARCH"));
    assert!(
        all_rows(&groups)
            .iter()
            .all(|row| row.editor != "Search tools")
    );
    assert_eq!(DEFAULT_BINDINGS[14].trigger.to_string(), "ctrl+k");
    assert_eq!(DEFAULT_BINDINGS[14].stacking, None);
    assert_eq!(
        DEFAULT_BINDINGS[14].editor,
        Some(Action::OpenFunctionSearch)
    );

    c.set_function_bar_capacity(1);
    let groups = c.input_groups();
    assert_eq!(all_rows(&groups).len(), 17 + 5);
    assert_eq!(
        headings(&groups),
        [
            "PROJECT", "VIEW", "FRAMES", "BRUSH", "HISTORY", "SEARCH", "MOTION", "WINDOW"
        ]
    );
    let search = &groups[5];
    assert_eq!(
        search.rows,
        [InputRowView {
            input: "Ctrl + K".into(),
            stacking: "—".into(),
            editor: "Search tools".into(),
        }]
    );

    c.set_function_bar_capacity(focusforge_gui::function_bar::PIN_LIMIT);
    let groups = c.input_groups();
    assert_eq!(all_rows(&groups).len(), 16 + 5);
    assert!(!headings(&groups).contains(&"SEARCH"));
    assert_eq!(
        DEFAULT_BINDINGS[14].editor,
        Some(Action::OpenFunctionSearch),
        "the binding stays in the table"
    );
}

/// A search-enabled editor controller over the `[input]` table `toml` loads
/// to, with what the loader made of it.
fn searchable_with_config(name: &str, toml: &str) -> (AppController, input_config::Loaded) {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("settings.toml"), toml).unwrap();
    let loaded = input_config::load(dir.path());
    let mut c = common::searchable_editor_controller(name);
    c.install_input_table(loaded.table.clone());
    (c, loaded)
}

#[test]
fn open_function_search_rebind_moves_the_hint() {
    let on_p = "[input]\n\n[[input.bindings]]\ntrigger = \"p\"\neditor = \"open-function-search\"\n\n[[input.bindings]]\ntrigger = \"ctrl+k\"\n";
    let (mut c, loaded) = searchable_with_config("rebind_p", on_p);
    assert!(loaded.problems.is_empty(), "{:?}", loaded.problems);
    assert_eq!(c.function_search_key_caps(), ["P"]);
    press_key(&mut c, "k", CTRL);
    assert!(!c.function_search_open(), "the cleared row does nothing");
    press_key(&mut c, "p", NONE);
    assert!(c.function_search_open(), "p opens the search");

    // Two rows naming the action: the first editor-column row in table order.
    let both = "[input]\n\n[[input.bindings]]\ntrigger = \"p\"\neditor = \"open-function-search\"\n\n[[input.bindings]]\ntrigger = \"ctrl+k\"\neditor = \"open-function-search\"\n";
    let (c, loaded) = searchable_with_config("rebind_both", both);
    assert!(loaded.problems.is_empty(), "{:?}", loaded.problems);
    assert_eq!(c.function_search_key_caps(), ["P"]);

    let neither = "[input]\n\n[[input.bindings]]\ntrigger = \"ctrl+k\"\n";
    let (mut c, _) = searchable_with_config("rebind_none", neither);
    assert!(c.function_search_key_caps().is_empty());
    press_key(&mut c, "k", CTRL);
    assert!(!c.function_search_open());

    for (name, toml, needle) in [
        (
            "rebind_unknown_trigger",
            "[input]\n\n[[input.bindings]]\ntrigger = \"ctrl+j\"\neditor = \"open-function-search\"\n",
            "ctrl+j",
        ),
        (
            "rebind_misspelled",
            "[input]\n\n[[input.bindings]]\ntrigger = \"p\"\neditor = \"open-function-serach\"\n",
            "open-function-serach",
        ),
    ] {
        let (c, loaded) = searchable_with_config(name, toml);
        assert!(
            loaded
                .problems
                .iter()
                .any(|p| p.to_string().contains(needle)),
            "{name}: {:?}",
            loaded.problems
        );
        assert_eq!(loaded.table, InputTable::default(), "{name}: defaults stay");
        assert_eq!(c.function_search_key_caps(), ["Ctrl", "K"], "{name}");
    }

    let without = "[input]\n\n[[input.bindings]]\ntrigger = \"shift+wheel\"\nstacking = \"pan\"\neditor = \"brush-size\"\n";
    let (mut c, loaded) = searchable_with_config("rebind_absent", without);
    assert!(loaded.problems.is_empty());
    assert_eq!(c.function_search_key_caps(), ["Ctrl", "K"]);
    press_key(&mut c, "k", CTRL);
    assert!(
        c.function_search_open(),
        "a file without the row keeps ctrl+k"
    );
}

fn editor_changes(events: &Mutex<Vec<ShellEvent>>) -> usize {
    events
        .lock()
        .unwrap()
        .iter()
        .filter(|e| matches!(e, ShellEvent::EditorChanged))
        .count()
}

/// Every key, wheel and pointer trigger that selects or changes a function:
/// the mode keys, the preview key, the size and softness wheels, Alt+click
/// and the start of a left drag.
fn function_triggers(c: &mut AppController) {
    let shift = Modifiers {
        shift: true,
        ..NONE
    };
    let alt = Modifiers { alt: true, ..NONE };
    let mut table = InputTable::default();
    table.bindings.push(Binding {
        trigger: Trigger::Wheel(alt),
        stacking: Some(Action::BrushSoftness),
        editor: Some(Action::BrushSoftness),
    });
    c.install_input_table(table);
    for key in ["1", "2", "3", "4", "p"] {
        press_key(c, key, NONE);
    }
    c.wheel(0.0, 60.0, 0.0, 0.0, shift);
    c.wheel(0.0, 60.0, 0.0, 0.0, alt);
    c.pointer(PointerKind::Down, Button::Left, 5.0, 5.0, alt);
    c.pointer(PointerKind::Up, Button::Left, 5.0, 5.0, alt);
    c.pointer(PointerKind::Down, Button::Left, 5.0, 5.0, NONE);
    c.pointer(PointerKind::Move, Button::Left, 9.0, 7.0, NONE);
    c.pointer(PointerKind::Up, Button::Left, 9.0, 7.0, NONE);
}

#[test]
fn muted_function_refuses_its_triggers() {
    let ctrl = Modifiers { ctrl: true, ..NONE };
    let dir = tempfile::tempdir().unwrap();
    let settings = dir.path().join("settings.toml");

    let mut muted = AppController::new_with_mode_for_test(ShellMode::Editor);
    muted.install_recent(vec![], dir.path().to_path_buf());
    assert!(!muted.editor_enabled());
    let before = muted.brush_toolbar_view();
    let events = common::record_events(&mut muted);
    function_triggers(&mut muted);
    assert_eq!(muted.brush_toolbar_view(), before, "nothing moved");
    assert_eq!(editor_changes(&events), 0, "no EditorChanged");
    assert!(!settings.exists(), "no settings.toml write");

    // The triggers that belong to no function still dispatch.
    events.lock().unwrap().clear();
    muted.wheel(0.0, 60.0, 0.0, 0.0, NONE);
    muted.wheel(0.0, 60.0, 0.0, 0.0, ctrl);
    press_key(&mut muted, "z", ctrl);
    press_key(
        &mut muted,
        "z",
        Modifiers {
            shift: true,
            ..ctrl
        },
    );
    muted.pointer(PointerKind::Down, Button::Middle, 5.0, 5.0, NONE);
    muted.pointer(PointerKind::Move, Button::Middle, 9.0, 7.0, NONE);
    muted.pointer(PointerKind::Up, Button::Middle, 9.0, 7.0, NONE);
    let fired = fired(&events);
    for action in [
        Action::ZoomAtCursor,
        Action::StepSourceFrame,
        Action::Undo,
        Action::Redo,
        Action::Pan,
    ] {
        assert!(fired.contains(&action), "{action} still dispatches");
    }

    // A tab that lost its finished stack while the pipette was armed: its
    // drag start and Alt+click reach the handlers and are refused there.
    let alt = Modifiers { alt: true, ..NONE };
    let mut armed = fused_editor("muted_armed");
    armed.set_pane_geometry(
        PaneRect {
            x: 0.0,
            y: 0.0,
            width: 256.0,
            height: 320.0,
            scale_factor: 1.0,
        },
        PaneRect {
            x: 264.0,
            y: 0.0,
            width: 256.0,
            height: 320.0,
            scale_factor: 1.0,
        },
    );
    armed.select_function(FunctionId::Pipette);
    assert!(armed.start_fuse());
    armed.set_mode_for_test(ShellMode::Editor);
    assert!(!armed.editor_enabled());
    assert!(
        armed.edit_session().is_some(),
        "the old session still draws"
    );
    let events = common::record_events(&mut armed);
    for frame in 0..3 {
        armed.select_frame(frame);
        let source = armed.brush_source();
        armed.pointer(PointerKind::Down, Button::Left, 400.0, 160.0, alt);
        armed.pointer(PointerKind::Up, Button::Left, 400.0, 160.0, alt);
        assert_eq!(
            armed.brush_source(),
            source,
            "frame {frame}: Alt+click picked"
        );
    }
    armed.pointer(PointerKind::Down, Button::Left, 400.0, 160.0, NONE);
    armed.pointer(PointerKind::Up, Button::Left, 400.0, 160.0, NONE);
    assert!(
        armed.brush_toolbar_view().picking,
        "the drag start took no pick, so the pipette is still armed"
    );
    assert_eq!(editor_changes(&events), 0, "no EditorChanged");

    let mut fused = fused_editor("muted_contrast");
    fused.install_recent(vec![], dir.path().to_path_buf());
    let before = fused.brush_toolbar_view();
    let events = common::record_events(&mut fused);
    function_triggers(&mut fused);
    let after = fused.brush_toolbar_view();
    assert_ne!(after, before, "the same triggers move state on a fused tab");
    assert_ne!(after.soft, before.soft);
    assert!(editor_changes(&events) > 0);
    assert!(settings.exists(), "and save the settings");
}

#[test]
fn alt_is_only_the_pipette() {
    let alt = Modifiers { alt: true, ..NONE };
    let alt_wheel = Trigger::Wheel(alt);
    let alt_click = Trigger::Click {
        button: Button::Left,
        mods: alt,
    };

    let table = InputTable::default();
    for mode in [ShellMode::Stacking, ShellMode::Editor] {
        assert_eq!(table.action(&alt_wheel, mode), None, "{mode:?}");
        assert_eq!(
            table.action(&alt_click, mode),
            Some(Action::PickSourceUnderPointer),
            "{mode:?}"
        );
    }
    assert!(DEFAULT_BINDINGS.iter().all(|b| b.trigger != alt_wheel));

    let rows = all_rows(&table.display_groups(false));
    assert_eq!(rows.len(), 16 + 5);
    assert!(
        rows.iter()
            .all(|row| !row.input.to_lowercase().contains("alt + wheel")
                && !row.input.to_lowercase().contains("alt+wheel")),
        "no row names Alt + Wheel: {rows:?}"
    );
    assert!("overlay-opacity".parse::<Action>().is_err());

    for mode in [ShellMode::Stacking, ShellMode::Editor] {
        let mut controller = match mode {
            ShellMode::Stacking => AppController::new(),
            ShellMode::Editor => AppController::new_with_mode_for_test(mode),
        };
        let (events, cb) = sink();
        controller.set_sink(cb);
        controller.wheel(0.0, 60.0, 0.0, 0.0, alt);
        assert!(
            events.lock().unwrap().is_empty(),
            "{mode:?}: Alt + Wheel raises no event"
        );
        controller.pointer(PointerKind::Down, Button::Left, 0.0, 0.0, alt);
        controller.pointer(PointerKind::Up, Button::Left, 0.0, 0.0, alt);
        assert_eq!(
            fired(&events),
            vec![Action::PickSourceUnderPointer],
            "{mode:?}: Alt + click is the pipette"
        );
    }
}

/// The brush's `(size, soft)` as the editor toolbar reads them.
fn brush(controller: &AppController) -> (f32, f32) {
    let view = controller.brush_toolbar_view();
    (view.size, view.soft)
}

/// The action every `ShellEvent::Input` in `events` carried, draining it.
fn fired(events: &Mutex<Vec<ShellEvent>>) -> Vec<Action> {
    events
        .lock()
        .unwrap()
        .drain(..)
        .filter_map(|event| match event {
            ShellEvent::Input(input) => Some(input.action()),
            _ => None,
        })
        .collect()
}

#[test]
fn edit_mode_overrides_are_table_driven() {
    let ctrl = Modifiers { ctrl: true, ..NONE };
    let shift = Modifiers {
        shift: true,
        ..NONE
    };
    // The editor's `Shift + Wheel` default is the brush size, and no default
    // wheel moves Soft.
    let mut editor = AppController::new_with_mode_for_test(ShellMode::Editor);
    let (events, cb) = sink();
    editor.set_sink(cb);
    let (_, soft) = brush(&editor);
    editor.wheel(0.0, 60.0, 0.0, 0.0, shift);
    editor.wheel(0.0, 60.0, 0.0, 0.0, ctrl);
    assert_eq!(brush(&editor).1, soft, "size and source leave Soft");
    assert_eq!(
        fired(&events),
        vec![Action::BrushSize, Action::StepSourceFrame]
    );

    let mut view = AppController::new();
    let (events, cb) = sink();
    view.set_sink(cb);
    let before = brush(&view);
    view.wheel(0.0, 60.0, 0.0, 0.0, shift);
    view.wheel(0.0, 60.0, 0.0, 0.0, ctrl);
    assert_eq!(brush(&view), before, "no view-mode wheel touches the brush");
    assert_eq!(
        fired(&events),
        vec![Action::PanHorizontal, Action::StepSourceFrame]
    );

    // A user file that rebinds `shift+wheel` in the editor column changes
    // what the wheel does there, and nothing else: `brush-softness` stays
    // reachable by rebinding, one detent moving Soft by 5.
    let dir = tempfile::tempdir().unwrap();
    let toml = format!(
        "[input]\n{}",
        row_toml(
            &Trigger::Wheel(shift).to_string(),
            Some(Action::PanHorizontal),
            Some(Action::BrushSoftness),
        )
    );
    fs::write(dir.path().join("settings.toml"), toml).unwrap();
    let loaded = input_config::load(dir.path());
    assert!(loaded.problems.is_empty());
    let mut rebound = fused_editor("soft_wheel");
    let (events, cb) = sink();
    rebound.set_sink(cb);
    rebound.install_input_table(loaded.table);
    let (size, soft) = brush(&rebound);
    rebound.wheel(0.0, 60.0, 0.0, 0.0, shift);
    assert_eq!(
        brush(&rebound),
        (size, soft + 5.0),
        "one detent moves Soft by 5"
    );
    rebound.wheel(0.0, 30.0, 0.0, 0.0, shift);
    assert_eq!(brush(&rebound).1, soft + 5.0, "half a detent does nothing");
    rebound.wheel(0.0, 30.0, 0.0, 0.0, shift);
    assert_eq!(
        brush(&rebound).1,
        soft + 10.0,
        "the second half completes it"
    );
    assert_eq!(fired(&events), vec![Action::BrushSoftness; 3]);
}

#[test]
fn paint_drag_is_a_hidden_table_row() {
    let left_drag = Trigger::Drag {
        button: Button::Left,
        mods: NONE,
    };
    let table = InputTable::default();
    assert_eq!(
        table.action(&left_drag, ShellMode::Editor),
        Some(Action::Paint)
    );
    assert_eq!(table.action(&left_drag, ShellMode::Stacking), None);

    let rows = all_rows(&table.display_groups(false));
    assert_eq!(
        rows.len(),
        16 + 5,
        "sixteen rebindable rows and five fixed ones"
    );
    assert!(
        rows.iter().all(
            |row| !format!("{} {} {}", row.input, row.stacking, row.editor)
                .to_lowercase()
                .contains("paint")
        ),
        "the paint drag is not shown: {rows:?}"
    );

    let mut view = AppController::new();
    let (events, cb) = sink();
    view.set_sink(cb);
    view.pointer(PointerKind::Down, Button::Left, 5.0, 5.0, NONE);
    view.pointer_moved(9.0, 7.0);
    view.pointer(PointerKind::Up, Button::Left, 9.0, 7.0, NONE);
    assert!(
        events.lock().unwrap().is_empty(),
        "a view-mode left drag does nothing"
    );

    let mut editor = AppController::new_with_mode_for_test(ShellMode::Editor);
    let (events, cb) = sink();
    editor.set_sink(cb);
    editor.pointer(PointerKind::Down, Button::Left, 5.0, 5.0, NONE);
    editor.pointer_moved(9.0, 7.0);
    editor.pointer(PointerKind::Up, Button::Left, 9.0, 7.0, NONE);
    let got = events.lock().unwrap().clone();
    assert!(
        matches!(
            got.as_slice(),
            [
                ShellEvent::Input(ActionEvent::Start {
                    action: Action::Paint,
                    ..
                }),
                ShellEvent::Input(ActionEvent::Update {
                    action: Action::Paint,
                    ..
                }),
                ShellEvent::Input(ActionEvent::End {
                    action: Action::Paint
                }),
            ]
        ),
        "{got:?}"
    );
}

// ---------------------------------------------------------------------
// One table, one dispatch point.
// ---------------------------------------------------------------------

/// Files whose own widget owns a raw gesture callback rather than routing
/// through the canvas's rebindable zoom/pan/drag gesture table: the canvas
/// and detached window, the window drag regions (tab strip and window bar,
/// each forwarding the button and press kind), every scrollable panel and
/// drag-based control (the slider and the scrollbar), each forwarding its
/// callback body in one line to
/// `AppController` and interpreting nothing in `.slint`, plus every modal
/// scrim, the Projects overlay's background, the calculator, Analytics and
/// function search overlays' backgrounds and the covers that swallow input
/// over a fading or folding element, whose `scroll-event` swallows the wheel
/// with a bare `accept` and forwards nothing.
const RAW_GESTURE_CALLBACK_EXCEPTIONS: &[&str] = &[
    "canvas.slint",
    "comparison_window.slint",
    "tab_strip.slint",
    "ff_window_bar.slint",
    "ff_slider.slint",
    "ff_scrollbar.slint",
    "settings_panel.slint",
    "images_panel.slint",
    "checkpoint_panel.slint",
    "ff_image_row.slint",
    "gallery.slint",
    "ff_manifest_list.slint",
    "ff_modal_panel.slint",
    "ff_appear.slint",
    "ff_unfold.slint",
    "projects_overlay.slint",
    "calculator_overlay.slint",
    "rig_overlay.slint",
    "analytics_overlay.slint",
    "function_search.slint",
];

#[test]
fn no_handler_outside_the_dispatch_point() {
    let mut violations = Vec::new();
    for path in common::find_slint_files(&common::ui_dir()) {
        let is_exempt = path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|name| RAW_GESTURE_CALLBACK_EXCEPTIONS.contains(&name));
        if is_exempt {
            continue;
        }
        let contents = fs::read_to_string(&path).unwrap();
        for needle in ["scroll-event(", "pointer-event(", "moved =>"] {
            if contents.contains(needle) {
                violations.push(format!("{}: {needle}", path.display()));
            }
        }
    }
    assert!(violations.is_empty(), "{violations:?}");

    for path in common::find_rust_files(&common::src_dir()) {
        if path.file_name().and_then(|n| n.to_str()) == Some("controller.rs") {
            continue;
        }
        let contents = fs::read_to_string(&path).unwrap();
        let code = common::strip_line_comments(&contents);
        assert!(
            !code.contains(".action("),
            "{}: maps a gesture to an Action outside the dispatch point",
            path.display()
        );
    }
}

/// The names `code` declares as components, exported or not.
fn declared_components(code: &str) -> Vec<&str> {
    code.lines()
        .map(str::trim_start)
        .map(|line| line.strip_prefix("export ").unwrap_or(line))
        .filter_map(|line| line.strip_prefix("component "))
        .filter_map(|rest| rest.split_whitespace().next())
        .collect()
}

/// Whether `code` writes a number straight before `px` or `%`.
fn has_unit_literal(code: &str) -> bool {
    let bytes = code.as_bytes();
    (1..bytes.len()).any(|i| {
        bytes[i - 1].is_ascii_digit() && (bytes[i] == b'%' || bytes[i..].starts_with(b"px"))
    })
}

/// The Input map tab is layout over shared components: one component, no
/// styling or size of its own, the table row declared once under
/// `components/`. Neither the tab nor the row can edit a binding.
#[test]
fn input_map_tab_uses_only_shared_settings_components() {
    let ui = common::ui_dir();
    let read = |path: &PathBuf| common::strip_line_comments(&fs::read_to_string(path).unwrap());
    let row_path = ui.join("components/ff_input_table_row.slint");
    let tab = read(&ui.join("shell/settings_modal/input_map_tab.slint"));
    let row = read(&row_path);

    assert_eq!(declared_components(&tab), ["FFInputMapTab"]);
    assert_eq!(
        tab.matches("struct ").count(),
        0,
        "the tab declares no struct"
    );
    for import in tab.lines().filter(|line| line.starts_with("import ")) {
        assert!(
            import.contains("\"../../components/")
                || import.contains("\"../../theme.slint\"")
                || import.contains("\"../../geometry.slint\"")
                || import.contains("\"../../shell_state.slint\""),
            "the tab imports only shared components, the theme, the geometry and the shell state: {import}"
        );
    }
    for shared in ["FFSettingsSection {", "FFInputTableRow {"] {
        assert!(tab.contains(shared), "the tab does not draw {shared}");
    }
    // The scrolling frame fills the tab and places the scrollbar at its
    // right edge; those lines are the only literal sizing the tab writes.
    let frame = [
        "width: 100%;",
        "height: 100%;",
        "x: parent.width - self.width - Theme.space-2;",
    ];
    let tab: String = tab
        .lines()
        .filter(|line| !frame.contains(&line.trim()))
        .collect::<Vec<_>>()
        .join("\n");
    for needle in [
        "font-size",
        "font-weight",
        "color",
        "background",
        "border-",
        "width",
    ] {
        assert!(!tab.contains(needle), "the tab sets {needle}");
    }
    assert!(!has_unit_literal(&tab), "the tab writes a px or % literal");

    let declaring: Vec<PathBuf> = common::find_slint_files(&ui)
        .into_iter()
        .filter(|path| declared_components(&read(path)).contains(&"FFInputTableRow"))
        .collect();
    assert_eq!(declaring, [row_path]);

    for (file, code) in [
        ("input_map_tab.slint", &tab),
        ("ff_input_table_row.slint", &row),
    ] {
        for needle in ["TouchArea", "FocusScope", "TextInput", "LineEdit"] {
            assert!(!code.contains(needle), "{file} is not read-only: {needle}");
        }
    }
    for needle in ["callback", "=>"] {
        assert!(
            !row.contains(needle),
            "ff_input_table_row.slint is not read-only: {needle}"
        );
    }
    // The tab's only callbacks forward its scrollbar's pointer and drag.
    for line in tab.lines().map(str::trim) {
        if line.contains("callback") {
            assert!(
                line.starts_with("callback scrollbar-"),
                "input_map_tab.slint declares a callback other than the scrollbar's: {line}"
            );
        }
        if line.replace("<=>", "").contains("=>") {
            assert!(
                (line.starts_with("pointer(") || line.starts_with("dragged("))
                    && line.contains("Shell.input-map-scrollbar-"),
                "input_map_tab.slint handles something other than the scrollbar: {line}"
            );
        }
    }
}

#[test]
fn canvas_ground_receives_forward_focus() {
    // Without `forward-focus`, nothing in the shell ever takes keyboard
    // focus, so `key-pressed`/`key-released` never fire and every key-chord
    // row (`ctrl+z`, `ctrl+shift+z`, `space+left-drag`) is dead code in the
    // real window. `forward-focus` is the compiler-recognised `Window`
    // property for setting initial focus (`i-slint-compiler` 1.19.1's
    // `forward-focus` builtin), not a second handler -- this is a
    // structural check, not a behavioural one: the actual delivery of a
    // real keystroke can only be confirmed by a human in front of the
    // running window.
    let path = common::ui_dir().join("app.slint");
    let contents = fs::read_to_string(&path).unwrap();
    let code = common::strip_line_comments(&contents);
    assert!(
        code.contains("forward-focus: canvas-ground;"),
        "AppWindow must forward initial focus to canvas-ground"
    );
}

#[test]
fn input_modules_are_slint_free() {
    for file in [
        "input_map.rs",
        "input_config.rs",
        "settings.rs",
        "function_registry.rs",
        "editor_settings.rs",
    ] {
        let path = common::src_dir().join(file);
        let contents = fs::read_to_string(&path).unwrap();
        let code = common::strip_line_comments(&contents);

        assert!(
            !code.contains("use slint"),
            "{}: imports slint",
            path.display()
        );

        let tokens: Vec<&str> = code
            .split(|c: char| !c.is_alphanumeric() && c != '_')
            .filter(|t| !t.is_empty())
            .collect();
        for needle in ["Shared", "Model", "Image", "Brush", "Color", "Weak"] {
            // The registry's own function and the shortcut labels name the
            // brush; `use slint` above still keeps the Slint type out.
            if matches!(file, "function_registry.rs" | "input_map.rs") && needle == "Brush" {
                continue;
            }
            assert!(
                !tokens.contains(&needle),
                "{}: names Slint type {needle:?}",
                path.display()
            );
        }
    }
}

/// A row joins the group of the action it carries, by its stacking column
/// first, else its editor column, else OTHER (last); the trigger's place in
/// the table does not decide.
#[test]
fn display_rows_group_by_action() {
    let place = |table: &InputTable, input: &str| -> (&'static str, usize) {
        let groups = table.display_groups(false);
        for g in &groups {
            if let Some(i) = g.rows.iter().position(|r| r.input == input) {
                return (g.heading, i);
            }
        }
        panic!("no row {input}: {groups:?}");
    };
    let shipped = InputTable::default();
    assert_eq!(place(&shipped, "Wheel"), ("VIEW", 0));
    assert_eq!(place(&shipped, "Shift + Wheel"), ("VIEW", 1));
    assert_eq!(place(&shipped, "O"), ("VIEW", 3), "after the pan drags");
    assert_eq!(place(&shipped, "Shift + O"), ("VIEW", 4));
    assert_eq!(place(&shipped, "Ctrl + Wheel"), ("FRAMES", 0));
    assert_eq!(
        place(&shipped, "Ctrl + Z / Ctrl + Shift + Z"),
        ("HISTORY", 0)
    );
    assert!(!headings(&shipped.display_groups(false)).contains(&"OTHER"));

    let mut rebound = InputTable::default();
    rebound.bindings[0].stacking = Some(Action::Undo);
    assert_eq!(place(&rebound, "Wheel"), ("HISTORY", 0), "stacking decides");
    assert_eq!(
        place(&rebound, "Ctrl + Z / Ctrl + Shift + Z"),
        ("HISTORY", 1),
        "rows keep table order inside a group"
    );

    let mut editor_only = InputTable::default();
    editor_only.bindings[2].stacking = None;
    assert_eq!(
        place(&editor_only, "Shift + Wheel"),
        ("BRUSH", 0),
        "with no stacking action the editor action decides"
    );

    let mut unbound = InputTable::default();
    unbound.bindings[1].stacking = None;
    unbound.bindings[1].editor = None;
    let groups = unbound.display_groups(false);
    let last = groups.last().expect("groups");
    assert_eq!(last.heading, "OTHER");
    assert_eq!(
        last.rows,
        [InputRowView {
            input: "Ctrl + Wheel".into(),
            stacking: "—".into(),
            editor: "—".into(),
        }]
    );
}

/// The five shortcuts no `[input]` table can rebind lead and close the list
/// with the same action in both columns, and never enter the table.
#[test]
fn fixed_shortcuts_listed_not_rebindable() {
    let fixed = |input: &str, action: &str| InputRowView {
        input: input.into(),
        stacking: action.into(),
        editor: action.into(),
    };
    let table = InputTable::default();
    let groups = table.display_groups(false);
    let first = groups.first().expect("groups");
    assert_eq!(first.heading, "PROJECT");
    assert_eq!(
        first.rows,
        [
            fixed("Ctrl + N", "New project"),
            fixed("Ctrl + O", "Open project"),
            fixed("Ctrl + S", "Save project"),
            fixed("Ctrl + W", "Close project"),
        ]
    );
    let last = groups.last().expect("groups");
    assert_eq!(last.heading, "WINDOW");
    assert_eq!(last.rows, [fixed("Esc", "Close panel")]);

    for b in &table.bindings {
        let trigger = b.trigger.to_string();
        assert!(
            !["ctrl+n", "ctrl+o", "ctrl+s", "ctrl+w"].contains(&trigger.as_str()),
            "{trigger} is in the rebindable table"
        );
    }

    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("settings.toml"),
        "[input]\n[[input.bindings]]\ntrigger = \"ctrl+n\"\nstacking = \"undo\"\n",
    )
    .unwrap();
    let loaded = input_config::load(dir.path());
    assert!(
        matches!(
            loaded.problems.as_slice(),
            [input_config::ConfigError::UnknownTrigger { .. }]
        ),
        "{:?}",
        loaded.problems
    );
    assert_eq!(
        loaded.table,
        InputTable::default(),
        "the built-in table stays"
    );
}
