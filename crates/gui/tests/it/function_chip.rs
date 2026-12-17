// SPDX-License-Identifier: GPL-3.0-only

//! The editor function chip and flyout view models and the guard that keeps a
//! muted function's settings and selection untouched, driven through the
//! plain-Rust API with no window.

use crate::common;
use focusforge_core::params::{ParamDesc, ParamKind, ParamValue, ParamValues};
use focusforge_core::project::BrushMode;
use focusforge_gui::function_bar::{ChipModel, chip_model, flyout_model};
use focusforge_gui::function_registry::{
    Availability, EditorFunction, EditorState, FUNCTIONS, FunctionId,
};
use focusforge_gui::input_map::{
    Action, Binding, Button, InputTable, Modifiers, Trigger, key_caps,
};
use focusforge_gui::settings_panel::{RowKind, control_kind, slider_fraction};
use focusforge_gui::texts::{TextKey, english};
use focusforge_gui::{AppController, ChromeKey, LabelMark, ShellEvent, ShellMode};

use common::{
    fused_tab, install_english_function_names, record_events, scratch_controller,
    searchable_editor_controller,
};

const NEEDS_STACK: TextKey = TextKey::FunctionNeedsStack;
const BRUSH: TextKey = TextKey::FunctionBrush;
const PIPETTE: TextKey = TextKey::FunctionPipette;

fn entry(id: FunctionId) -> &'static EditorFunction {
    FUNCTIONS.iter().find(|f| f.id == id).expect("registered")
}

fn defaults(f: &EditorFunction) -> ParamValues {
    f.settings()
        .into_iter()
        .map(|d| (d.id, d.default))
        .collect()
}

fn availability(f: &EditorFunction, can_edit: bool) -> Availability {
    f.availability(&EditorState { can_edit })
}

fn with(mut values: ParamValues, id: &str, value: ParamValue) -> ParamValues {
    values.insert(id.to_string(), value);
    values
}

fn float(min: f64, max: f64, step: f64, logarithmic: bool) -> ParamKind {
    ParamKind::Float {
        min,
        max,
        step,
        logarithmic,
    }
}

fn desc(id: &str, kind: ParamKind, default: ParamValue) -> ParamDesc {
    ParamDesc {
        id: id.to_string(),
        label: id.to_uppercase(),
        help: String::new(),
        kind,
        default,
        advanced: false,
        auto: None,
        host_default: None,
        enabled_by: None,
        stack_max: None,
    }
}

fn chip(f: &EditorFunction, values: &ParamValues) -> focusforge_gui::function_bar::ChipModel {
    chip_model(f, availability(f, true), values, FunctionId::Brush, false)
}

#[test]
fn chip_model_shows_label_face_and_the_current_mode() {
    let brush = entry(FunctionId::Brush);
    let pipette = entry(FunctionId::Pipette);
    for f in &FUNCTIONS {
        assert_eq!(chip(f, &defaults(f)).label, f.label, "{}", f.id);
    }

    let b = chip(brush, &defaults(brush));
    assert_eq!((b.icon, b.dot_diameter.is_some()), (None, true));
    let p = chip(pipette, &defaults(pipette));
    assert_eq!((p.icon, p.dot_diameter), (Some("pipette"), None));
    assert_eq!(p.value_text, None, "the pipette has no value text");

    for (id, label) in [
        ("normal", "Normal"),
        ("lighten", "Lighten"),
        ("darken", "Darken"),
        ("detail", "Detail"),
    ] {
        let values = with(defaults(brush), "mode", ParamValue::Enum(id.to_string()));
        assert_eq!(chip(brush, &values).value_text.as_deref(), Some(label));
    }
}

#[test]
fn chip_model_is_active_for_the_selected_tool_only() {
    for selected in FunctionId::ALL {
        for f in &FUNCTIONS {
            let m = chip_model(f, availability(f, true), &defaults(f), selected, false);
            assert_eq!(m.active, f.id == selected, "{} with {selected}", f.id);
            assert!(!m.muted && !m.open);
        }
    }
    let brush = entry(FunctionId::Brush);
    let open = chip_model(
        brush,
        availability(brush, true),
        &defaults(brush),
        FunctionId::Brush,
        true,
    );
    assert!(open.open, "the open flag is carried");
}

#[test]
fn size_dot_grows_strictly_over_the_declared_range() {
    let brush = entry(FunctionId::Brush);
    let dot = |size: f64| {
        let values = with(defaults(brush), "size", ParamValue::Float(size));
        chip(brush, &values)
            .dot_diameter
            .expect("Brush draws a dot")
    };
    let sizes = [1.0, 2.0, 8.0, 64.0, 512.0, 4096.0, 16384.0];
    let dots: Vec<f32> = sizes.iter().map(|s| dot(*s)).collect();
    assert!(dots.windows(2).all(|w| w[0] < w[1]), "{dots:?}");
    assert!((dots[0] - 2.0).abs() < 1e-4, "{dots:?}");
    assert!((dots[6] - 14.0).abs() < 1e-4, "{dots:?}");
    assert!((dot(0.5) - 2.0).abs() < 1e-4, "below the range");
    assert!((dot(20000.0) - 14.0).abs() < 1e-4, "above the range");
}

#[test]
fn flyout_model_rows_follow_the_descriptors() {
    let brush = entry(FunctionId::Brush);
    let table = InputTable::default();
    let sets = [
        brush.settings(),
        vec![
            desc(
                "count",
                ParamKind::Int { min: 0, max: 10 },
                ParamValue::Int(5),
            ),
            desc("flag", ParamKind::Bool, ParamValue::Bool(true)),
            desc("gain", float(0.0, 4.0, 0.25, false), ParamValue::Float(1.0)),
        ],
    ];
    for set in sets {
        let values: ParamValues = set
            .iter()
            .map(|d| (d.id.clone(), d.default.clone()))
            .collect();
        let m = flyout_model(brush, availability(brush, true), &table, &set, &values);
        let ids: Vec<_> = m.rows.iter().map(|r| r.id.as_str()).collect();
        let want: Vec<_> = set.iter().map(|d| d.id.as_str()).collect();
        assert_eq!(ids, want, "one row per parameter in declaration order");
        for (row, d) in m.rows.iter().zip(&set) {
            let want = match control_kind(&d.kind) {
                RowKind::LogFloat => "log-float",
                RowKind::LinearFloat => "linear-float",
                RowKind::Int => "int",
                RowKind::Bool => "bool",
                RowKind::Enum => "enum",
                other => panic!("{}: {other:?} is no control", d.id),
            };
            assert_eq!(row.kind, want, "{}", d.id);
            let v = values[&d.id].as_f64().unwrap_or_default();
            if matches!(row.kind, "log-float" | "linear-float" | "int") {
                let want = slider_fraction(v, &d.kind);
                assert!((row.fraction - want).abs() < 1e-6, "{}", d.id);
            }
        }
    }

    let set = vec![
        desc("flag", ParamKind::Bool, ParamValue::Bool(true)),
        desc(
            "count",
            ParamKind::Int { min: 0, max: 10 },
            ParamValue::Int(5),
        ),
    ];
    let values = defaults_of(&set);
    let m = flyout_model(brush, availability(brush, true), &table, &set, &values);
    let ids: Vec<_> = m.rows.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(ids, ["flag", "count"], "a reordered set keeps its order");
    assert!(m.rows[0].on, "a switch row carries its state");
    assert_eq!(m.rows[1].value_text, "5");
    assert_eq!(m.rows[1].fraction, 0.5);
}

fn defaults_of(set: &[ParamDesc]) -> ParamValues {
    set.iter()
        .map(|d| (d.id.clone(), d.default.clone()))
        .collect()
}

#[test]
fn flyout_model_reads_values_at_the_step_with_the_unit() {
    let brush = entry(FunctionId::Brush);
    let table = InputTable::default();
    let model = |values: &ParamValues| {
        flyout_model(
            brush,
            availability(brush, true),
            &table,
            &brush.settings(),
            values,
        )
    };
    let texts = |values: &ParamValues| -> Vec<String> {
        model(values)
            .rows
            .iter()
            .map(|r| r.value_text.clone())
            .collect()
    };
    assert_eq!(
        texts(&defaults(brush)),
        ["64px", "30%", "100%", "Normal", ""],
        "size, softness, opacity, mode label, preview"
    );
    let drifted = with(defaults(brush), "size", ParamValue::Float(63.99999));
    assert_eq!(
        texts(&drifted)[0],
        "64px",
        "a log value reads at the step's decimals"
    );

    let m = model(&defaults(brush));
    let mode = &m.rows[3];
    assert_eq!(mode.kind, "enum");
    assert_eq!(mode.choices, ["Normal", "Lighten", "Darken", "Detail"]);
    assert_eq!(mode.selected, "normal", "the selected variant's id");
    assert!(!m.rows[4].on, "preview starts off");
}

#[test]
fn flyout_model_header_carries_the_label_and_the_bound_key() {
    let brush = entry(FunctionId::Brush);
    let pipette = entry(FunctionId::Pipette);
    let table = InputTable::default();
    let model = |f: &EditorFunction, table: &InputTable| {
        flyout_model(f, availability(f, true), table, &f.settings(), &defaults(f))
    };

    let p = model(pipette, &table);
    assert_eq!(p.title, PIPETTE);
    assert_eq!(p.key_caps, common::drawn_caps(&["Alt", "Click"]));
    assert!(p.rows.is_empty(), "an empty set has no rows");
    assert_eq!(p.how_to, Some(TextKey::FunctionPipetteHowTo));
    let b = model(brush, &table);
    assert_eq!((b.title, b.key_caps.len(), b.how_to), (BRUSH, 0, None));

    let mut rebound = InputTable::default();
    let alt_click = rebound
        .bindings
        .iter_mut()
        .find(|b| b.editor == Some(Action::PickSourceUnderPointer))
        .expect("the default table binds the pipette");
    alt_click.editor = None;
    assert!(
        model(pipette, &rebound).key_caps.is_empty(),
        "unbound: no caps"
    );
    rebound
        .bindings
        .iter_mut()
        .find(|b| {
            b.trigger
                == Trigger::Key {
                    key: 'p',
                    mods: Modifiers::NONE,
                }
        })
        .expect("the default table has the P row")
        .editor = Some(Action::PickSourceUnderPointer);
    assert_eq!(model(pipette, &rebound).key_caps, ["P"]);
}

#[test]
fn flyout_model_key_caps_spell_each_trigger() {
    let mods = |ctrl, shift, alt, space| Modifiers {
        ctrl,
        shift,
        alt,
        space,
    };
    let none = Modifiers::NONE;
    let cases = [
        (
            Trigger::Key {
                key: 'p',
                mods: none,
            },
            vec!["P"],
        ),
        (
            Trigger::Key {
                key: '1',
                mods: none,
            },
            vec!["1"],
        ),
        (
            Trigger::Wheel(mods(false, true, false, false)),
            vec!["Shift", "Wheel"],
        ),
        (
            Trigger::Click {
                button: Button::Left,
                mods: mods(false, false, true, false),
            },
            vec!["Alt", "Click"],
        ),
        (
            Trigger::Drag {
                button: Button::Middle,
                mods: mods(true, true, true, true),
            },
            vec!["Ctrl", "Shift", "Alt", "Space", "Middle Drag"],
        ),
        (
            Trigger::Click {
                button: Button::Right,
                mods: none,
            },
            vec!["Right Click"],
        ),
        (
            Trigger::Drag {
                button: Button::Left,
                mods: none,
            },
            vec!["Drag"],
        ),
    ];
    for (trigger, want) in cases {
        assert_eq!(key_caps(&trigger), common::drawn_caps(&want), "{trigger}");
    }
}

#[test]
fn flyout_model_brush_size_fraction_equals_the_toolbars() {
    let mut c = fused_tab("flyout_model_size", 1);
    assert!(c.editor_enabled());
    c.toggle_function_flyout(FunctionId::Brush);
    for fraction in [0.0, 0.37, 1.0] {
        c.flyout_fraction_changed("size", fraction);
        let flyout = c.function_flyout(FunctionId::Brush);
        let toolbar = c.brush_toolbar_view().size_fraction;
        assert!(
            (flyout.rows[0].fraction - toolbar).abs() < 1e-4,
            "{fraction}: flyout {} toolbar {toolbar}",
            flyout.rows[0].fraction
        );
        assert!(!flyout.locked && flyout.notice.is_none());
    }
    c.flyout_fraction_changed("size", 0.5);
    let ceiling = c.brush_toolbar_view().size_ceiling;
    let readout = c.function_flyout(FunctionId::Brush).rows[0]
        .value_text
        .clone();
    assert_eq!(
        readout,
        format!("{}px", c.brush_toolbar_view().size.round()),
        "the readout is the size at ceiling {ceiling}"
    );
}

#[test]
fn muted_chip_and_flyout_state_what_is_needed() {
    let table = InputTable::default();
    for f in &FUNCTIONS {
        let unavailable = availability(f, false);
        let m = chip_model(f, unavailable, &defaults(f), f.id, false);
        assert!(m.muted && !m.active, "{}: muted and never active", f.id);

        let flyout = flyout_model(f, unavailable, &table, &f.settings(), &defaults(f));
        assert_eq!(flyout.notice, Some(NEEDS_STACK), "{}", f.id);
        assert!(
            flyout.locked && flyout.rows.iter().all(|r| r.locked),
            "{}",
            f.id
        );

        let ok = flyout_model(
            f,
            availability(f, true),
            &table,
            &f.settings(),
            &defaults(f),
        );
        assert!(ok.notice.is_none() && !ok.locked, "{}", f.id);
        assert!(ok.rows.iter().all(|r| !r.locked), "{}", f.id);
    }

    let c = scratch_controller("muted_chip");
    assert!(c.function_chip(FunctionId::Brush, false).muted);
    let flyout = c.function_flyout(FunctionId::Brush);
    assert!(flyout.locked && flyout.notice.is_some());
}

/// Every guarded entry, called as the window's callbacks and keys call them.
fn exercise(c: &mut AppController) {
    let shift = Modifiers {
        shift: true,
        ..Modifiers::NONE
    };
    c.flyout_fraction_changed("size", 0.9);
    c.flyout_fraction_changed("softness", 0.9);
    c.flyout_fraction_changed("opacity", 0.2);
    c.set_brush_mode(BrushMode::Detail);
    c.toggle_brush_preview();
    c.select_function(FunctionId::Pipette);
    c.select_function(FunctionId::Brush);
    c.select_function(FunctionId::Pipette);
    c.wheel(0.0, 60.0, 0.0, 0.0, shift);
    for key in ["1", "2", "3", "4", "p"] {
        c.key(true, key, Modifiers::NONE);
    }
}

fn exercise_softness_wheel(c: &mut AppController) {
    let alt = Modifiers {
        alt: true,
        ..Modifiers::NONE
    };
    let mut table = InputTable::default();
    table.bindings.push(Binding {
        trigger: Trigger::Wheel(alt),
        stacking: Some(Action::BrushSoftness),
        editor: Some(Action::BrushSoftness),
    });
    c.install_input_table(table);
    c.wheel(0.0, 60.0, 0.0, 0.0, alt);
}

fn editor_changes(events: &std::sync::Mutex<Vec<ShellEvent>>) -> usize {
    events
        .lock()
        .unwrap()
        .iter()
        .filter(|e| matches!(e, ShellEvent::EditorChanged))
        .count()
}

#[test]
fn muted_function_refuses_every_guarded_entry() {
    let dir = tempfile::tempdir().unwrap();
    let settings = dir.path().join("settings.toml");

    let mut muted = scratch_controller("muted_refuses");
    muted.install_recent(vec![], dir.path().to_path_buf());
    assert!(!muted.editor_enabled());
    muted.toggle_function_flyout(FunctionId::Brush);
    let before = muted.brush_toolbar_view();
    let events = record_events(&mut muted);
    exercise(&mut muted);
    exercise_softness_wheel(&mut muted);
    assert_eq!(muted.brush_toolbar_view(), before, "nothing moved");
    assert_eq!(editor_changes(&events), 0, "no EditorChanged");
    assert!(!settings.exists(), "no settings.toml write");

    let mut fused = fused_tab("muted_contrast", 1);
    fused.install_recent(vec![], dir.path().to_path_buf());
    assert!(fused.set_mode(ShellMode::Editor));
    fused.toggle_function_flyout(FunctionId::Brush);
    let before = fused.brush_toolbar_view();
    let events = record_events(&mut fused);
    exercise(&mut fused);
    exercise_softness_wheel(&mut fused);
    let after = fused.brush_toolbar_view();
    assert_ne!(after, before, "the same calls move state on a fused tab");
    assert_ne!(after.soft, before.soft);
    assert!(editor_changes(&events) > 0);
    assert!(settings.exists(), "and save the settings");
}

#[test]
fn muted_function_refuses_select_but_selects_when_available() {
    let mut muted = scratch_controller("muted_select");
    muted.select_function(FunctionId::Pipette);
    assert!(!muted.brush_toolbar_view().picking);

    let mut fused = fused_tab("muted_select_fused", 1);
    fused.select_function(FunctionId::Pipette);
    assert!(fused.brush_toolbar_view().picking, "Pipette arms it");
    assert!(fused.function_chip(FunctionId::Pipette, false).active);
    fused.select_function(FunctionId::Brush);
    assert!(!fused.brush_toolbar_view().picking, "Brush disarms it");
    assert!(fused.function_chip(FunctionId::Brush, false).active);
}

#[test]
fn function_chips_list_the_registry_and_mark_the_open_flyout() {
    let mut c = fused_tab("chips_list", 1);
    assert!(c.set_mode(ShellMode::Editor));
    let ids = |c: &AppController| c.function_chips().iter().map(|m| m.id).collect::<Vec<_>>();
    assert_eq!(ids(&c), FunctionId::ALL.to_vec());
    assert!(c.function_chips().iter().all(|m| !m.open));

    c.toggle_function_flyout(FunctionId::Pipette);
    let open: Vec<bool> = c.function_chips().iter().map(|m| m.open).collect();
    assert_eq!(open, vec![false, true]);
    // A size dot takes the colour of the selected source frame, the colour
    // the pane label's dot carries; a chip drawn with a glyph has none.
    let Some(LabelMark::Swatch(source)) = c.frame_pane_label_mark() else {
        panic!("a fused tab shows a frame label with a colour dot");
    };
    let brush = c.function_chip(FunctionId::Brush, false);
    assert!(brush.dot_diameter.is_some(), "the Brush chip draws a dot");
    assert_eq!(
        c.function_chips()[0],
        ChipModel {
            dot_color: Some(source),
            ..brush
        }
    );
    assert!(
        c.function_chips()
            .iter()
            .all(|m| m.dot_color.is_some() == m.dot_diameter.is_some()),
        "only a chip with a dot carries a dot colour"
    );
    c.toggle_function_flyout(FunctionId::Pipette);
    assert!(c.function_chips().iter().all(|m| !m.open));
}

/// The function whose flyout is open.
fn open_function(c: &AppController) -> Option<FunctionId> {
    c.function_chips().iter().find(|m| m.open).map(|m| m.id)
}

#[test]
fn clicking_the_selected_chip_toggles_its_flyout() {
    for id in FunctionId::ALL {
        let other = FunctionId::ALL.into_iter().find(|f| *f != id).unwrap();
        let mut c = fused_tab(&format!("selected_chip_{id:?}"), 1);
        assert!(c.set_mode(ShellMode::Editor));
        c.select_function(FunctionId::Pipette);
        if id == FunctionId::Brush {
            c.select_function(id);
        }
        assert_eq!(open_function(&c), None, "{id:?}: selecting opens nothing");
        let selected = c.brush_toolbar_view();

        c.select_function(id);
        assert_eq!(open_function(&c), Some(id), "{id:?}: opens");
        c.select_function(id);
        assert_eq!(open_function(&c), None, "{id:?}: closes");

        c.toggle_function_flyout(other);
        c.select_function(id);
        assert_eq!(
            open_function(&c),
            Some(id),
            "{id:?}: switches from {other:?}"
        );

        assert_eq!(
            c.brush_toolbar_view(),
            selected,
            "{id:?}: tool, mode, picking"
        );
        assert!(c.function_chip(id, false).active, "{id:?} stays the tool");
    }
}

#[test]
fn clicking_an_unselected_chip_only_selects_it() {
    for start in [None, Some(FunctionId::Brush), Some(FunctionId::Pipette)] {
        let mut c = fused_tab("unselected_chip", 1);
        assert!(c.set_mode(ShellMode::Editor));
        if let Some(open) = start {
            c.toggle_function_flyout(open);
        }
        c.select_function(FunctionId::Pipette);
        assert!(c.brush_toolbar_view().picking, "{start:?}: Pipette arms it");
        assert_eq!(open_function(&c), start, "{start:?}: flyout as it was");
        c.select_function(FunctionId::Brush);
        assert!(
            !c.brush_toolbar_view().picking,
            "{start:?}: Brush disarms it"
        );
        assert!(c.function_chip(FunctionId::Brush, false).active);
        assert_eq!(open_function(&c), start, "{start:?}: flyout as it was");
        c.select_function(FunctionId::Pipette);
        assert!(
            c.brush_toolbar_view().picking,
            "{start:?}: Pipette arms again"
        );
        assert_eq!(open_function(&c), start, "{start:?}: flyout as it was");
    }
}

#[test]
fn muted_chip_body_click_does_nothing() {
    for open in [None, Some(FunctionId::Brush)] {
        let mut c = scratch_controller("muted_chip_body");
        if let Some(id) = open {
            c.toggle_function_flyout(id);
        }
        let before = c.brush_toolbar_view();
        for id in FunctionId::ALL {
            c.select_function(id);
            assert_eq!(c.brush_toolbar_view(), before, "{id:?}, flyout {open:?}");
            assert_eq!(open_function(&c), open, "{id:?}, flyout {open:?}");
        }
    }
    let mut c = scratch_controller("muted_chip_reason");
    c.toggle_function_flyout(FunctionId::Pipette);
    assert_eq!(open_function(&c), Some(FunctionId::Pipette));
    assert!(c.function_flyout(FunctionId::Pipette).locked);
}

// tier: mantis-64; layer: GUI view
#[test]
fn choice_selection_reports_the_variant_id_in_the_flyout() {
    use focusforge_gui::{ParamTexts, Shell};
    use i_slint_backend_testing::{AccessibleRole, ElementHandle};
    use slint::platform::{PointerEventButton, WindowEvent};
    use slint::{ComponentHandle as _, Model as _};

    let mut c = fused_tab("choice_by_id_flyout", 1);
    assert!(c.set_mode(ShellMode::Editor));
    c.toggle_function_flyout(FunctionId::Brush);
    let rig = common::headless(c);
    focusforge_gui::window_language::apply(Some("qps"));
    let shell = rig.app.global::<Shell>();
    shell.set_show_empty_state(false);
    shell.set_mode("editor".into());
    let push = || {
        focusforge_gui::bridge::push_editor_toolbar(&rig.app, &rig.controller.lock().unwrap());
        // The flyout unfolds over a motion, clipped until it settles; its
        // timers take the controller, so the lock is released first.
        i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_secs(1));
    };
    push();

    let texts = rig.app.global::<ParamTexts>();
    let setting = |id: &str, english: &str| {
        let worded = texts.invoke_label("function/brush".into(), id.into(), english.into());
        assert_ne!(worded, english);
        worded
    };
    let choice = |id: &str, english: &str| {
        let worded = texts.invoke_choice(
            "function/brush".into(),
            "mode".into(),
            id.into(),
            english.into(),
        );
        assert_ne!(worded, english);
        worded
    };
    let (normal, darken) = (choice("normal", "Normal"), choice("darken", "Darken"));
    let row = |id: &str| {
        let rows = shell.get_flyout_rows();
        rows.iter().find(|r| r.id == id).expect("a brush setting")
    };
    let chip = || shell.get_function_chips().row_data(0).unwrap().value_text;
    assert_eq!(row("size").label, setting("size", "Size"));
    assert_eq!(row("mode").value_text, normal);
    assert_eq!(chip(), normal);

    let segment = |label: &str| {
        ElementHandle::find_by_accessible_label(&rig.app, label)
            .find(|e| e.accessible_role() == Some(AccessibleRole::Button))
            .unwrap_or_else(|| panic!("no segment {label:?}"))
    };
    assert_eq!(segment(&normal).accessible_checked(), Some(true));
    let position = common::element_center(&segment(&darken));
    let button = PointerEventButton::Left;
    for event in [
        WindowEvent::PointerMoved { position },
        WindowEvent::PointerPressed { position, button },
        WindowEvent::PointerReleased { position, button },
    ] {
        rig.app.window().dispatch_event(event);
    }

    let mode = rig.controller.lock().unwrap().brush_toolbar_view().mode;
    assert_eq!(mode, BrushMode::Darken);
    push();
    assert_eq!(segment(&darken).accessible_checked(), Some(true));
    assert_eq!(chip(), darken);
}

#[test]
fn brush_chip_shows_mode_and_size_dot() {
    let mut c = fused_tab("chip_mode_dot", 1);
    assert!(c.set_mode(ShellMode::Editor));
    let value = |c: &AppController| c.function_chips()[0].value_text.clone();
    for (key, mode, text) in [
        ("3", BrushMode::Darken, "Darken"),
        ("2", BrushMode::Lighten, "Lighten"),
        ("4", BrushMode::Detail, "Detail"),
        ("1", BrushMode::Normal, "Normal"),
    ] {
        c.key(true, key, Modifiers::NONE);
        assert_eq!(c.brush_toolbar_view().mode, mode);
        assert_eq!(value(&c).as_deref(), Some(text), "key {key}");
    }
    c.toggle_function_flyout(FunctionId::Brush);
    for (variant, text) in [
        ("detail", "Detail"),
        ("darken", "Darken"),
        ("lighten", "Lighten"),
        ("normal", "Normal"),
    ] {
        c.flyout_choice_selected("mode", variant);
        assert_eq!(value(&c).as_deref(), Some(text), "flyout {text}");
    }

    let ceiling = c.brush_toolbar_view().size_ceiling as f32;
    let mut last = 0.0f32;
    for size in (0..=14)
        .map(|i| 2f32.powf(i as f32 * 0.75))
        .chain([ceiling * 4.0])
    {
        c.flyout_fraction_changed("size", size.ln() / ceiling.ln());
        let dot = c.function_chips()[0]
            .dot_diameter
            .expect("Brush draws a dot");
        assert!((2.0..=14.0).contains(&dot), "dot {dot} at size {size}");
        assert!(dot >= last, "the dot never shrinks: {dot} after {last}");
        last = dot;
    }
    c.flyout_fraction_changed("size", 1.0);
    assert_eq!(
        c.function_chips()[0].dot_diameter,
        Some(last),
        "past the ceiling the dot stops growing"
    );
}

fn search_ids(c: &AppController) -> Vec<FunctionId> {
    c.function_search_groups()
        .into_iter()
        .flat_map(|g| g.rows)
        .map(|r| r.id)
        .collect()
}

fn chip_labels(c: &AppController) -> Vec<(TextKey, bool)> {
    c.function_chips()
        .iter()
        .map(|m| (m.label, m.temporary))
        .collect()
}

#[test]
fn function_bar_capacity_gates_the_search() {
    let mut c = fused_tab("capacity_gate", 1);
    assert!(c.set_mode(ShellMode::Editor));
    let all = [(BRUSH, false), (PIPETTE, false)];
    assert!(
        !c.function_search_available(),
        "two functions fit three pins"
    );
    c.open_function_search();
    assert!(!c.function_search_open());
    assert_eq!(chip_labels(&c), all);
    for pins in [&[FunctionId::BRUSH][..], &[]] {
        c.set_pinned_functions(pins);
        assert_eq!(chip_labels(&c), all, "saved pins do not hide a chip");
    }

    c.set_function_bar_capacity(2);
    assert!(!c.function_search_available(), "as many as fit");
    c.open_function_search();
    assert!(!c.function_search_open());

    c.set_function_bar_capacity(1);
    assert!(c.function_search_available());
    assert!(
        chip_labels(&c).is_empty(),
        "the chips follow the pins again"
    );
    c.open_function_search();
    assert!(c.function_search_open());
    c.set_pinned_functions(&[FunctionId::BRUSH]);
    assert_eq!(chip_labels(&c), [(BRUSH, false)]);
}

#[test]
fn pins_toggle_follows_the_bar() {
    let mut c = searchable_editor_controller("pins_toggle");
    let events = record_events(&mut c);
    c.open_function_search();
    let toggle = |c: &mut AppController, id| {
        let before = editor_changes(&events);
        c.toggle_function_pin(id);
        assert!(editor_changes(&events) > before, "{id} toggled silently");
        assert!(c.function_search_open(), "the search stays open");
    };

    toggle(&mut c, FunctionId::Pipette);
    assert_eq!(chip_labels(&c), [(BRUSH, false)]);
    let rows: Vec<_> = c
        .function_search_groups()
        .into_iter()
        .flat_map(|g| g.rows)
        .map(|r| (r.pinned, r.pin_enabled))
        .collect();
    assert_eq!(rows, [(true, true), (false, true)]);
    assert_eq!(english(&c.function_search_footer()), "1 of 3 pinned");
    toggle(&mut c, FunctionId::Pipette);
    assert_eq!(chip_labels(&c), [(BRUSH, false), (PIPETTE, false)]);
    assert_eq!(english(&c.function_search_footer()), "2 of 3 pinned");

    // Brush is the tool in use: unpinning it leaves a temporary chip.
    toggle(&mut c, FunctionId::BRUSH);
    assert_eq!(chip_labels(&c), [(PIPETTE, false), (BRUSH, true)]);
    toggle(&mut c, FunctionId::BRUSH);
    assert_eq!(chip_labels(&c), [(BRUSH, false), (PIPETTE, false)]);

    // An unpinned function that is not in use leaves at once and keeps a
    // temporary chip that is already there.
    toggle(&mut c, FunctionId::BRUSH);
    toggle(&mut c, FunctionId::Pipette);
    assert_eq!(chip_labels(&c), [(BRUSH, true)]);
    toggle(&mut c, FunctionId::Pipette);
    assert_eq!(chip_labels(&c), [(PIPETTE, false), (BRUSH, true)]);

    // The pipette in use replaces another temporary chip.
    c.select_function(FunctionId::Pipette);
    toggle(&mut c, FunctionId::Pipette);
    assert_eq!(chip_labels(&c), [(PIPETTE, true)]);
}

#[test]
fn pins_accept_muted_function() {
    let mut c = scratch_controller("pins_muted");
    c.set_function_bar_capacity(1);
    let pipette = |c: &AppController| {
        c.function_search_groups()
            .into_iter()
            .flat_map(|g| g.rows)
            .find(|r| r.id == FunctionId::Pipette)
            .map(|r| (r.muted, r.pinned, r.pin_enabled))
    };
    assert_eq!(pipette(&c), Some((true, true, true)));
    c.toggle_function_pin(FunctionId::Pipette);
    assert_eq!(chip_labels(&c), [(BRUSH, false)]);
    assert_eq!(pipette(&c), Some((true, false, true)));
    c.toggle_function_pin(FunctionId::Pipette);
    assert_eq!(chip_labels(&c), [(BRUSH, false), (PIPETTE, false)]);
    assert_eq!(pipette(&c), Some((true, true, true)));
}

#[test]
fn function_search_lists_every_registered_function_and_nothing_else() {
    let mut c = searchable_editor_controller("search_lists");
    install_english_function_names(&mut c);
    assert!(!c.function_search_open());
    c.open_function_search();
    assert!(c.function_search_open());

    let groups = c.function_search_groups();
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0].label, TextKey::FunctionHeadingRetouch);
    let rows = &groups[0].rows;
    let ids: Vec<_> = rows.iter().map(|r| r.id).collect();
    assert_eq!(ids, FunctionId::ALL);
    assert_eq!(rows[0].label, BRUSH);
    assert!(rows[0].dot_diameter.is_some() && rows[0].icon.is_none());
    assert!(rows[0].key_caps.is_empty());
    assert_eq!(rows[1].label, PIPETTE);
    assert_eq!(rows[1].icon, Some("pipette"));
    assert_eq!(rows[1].key_caps, common::drawn_caps(&["Alt", "Click"]));
    assert!(rows.iter().all(|r| !r.muted && r.reason.is_none()));

    for query in ["preview", "fuse"] {
        c.function_search_edited(query);
        assert!(c.function_search_groups().is_empty(), "query {query:?}");
    }
    c.function_search_edited("PI");
    assert_eq!(search_ids(&c), [FunctionId::Pipette]);
    c.function_search_edited("");
    assert_eq!(search_ids(&c), FunctionId::ALL);
}

#[test]
fn function_search_opening_resets_the_query_and_stays_closed_outside_the_editor() {
    let mut c = fused_tab("search_reset", 1);
    install_english_function_names(&mut c);
    c.set_function_bar_capacity(1);
    assert!(c.set_mode(ShellMode::Stacking));
    c.open_function_search();
    assert!(!c.function_search_open(), "stacking mode has no search");

    assert!(c.set_mode(ShellMode::Editor));
    c.open_function_search();
    c.function_search_edited("pi");
    assert_eq!(search_ids(&c), [FunctionId::Pipette]);
    c.close_function_search();
    assert!(!c.function_search_open());
    c.open_function_search();
    assert_eq!(search_ids(&c), FunctionId::ALL, "a fresh query");
}

#[test]
fn function_search_muted_row_shows_its_reason() {
    let muted = scratch_controller("search_muted");
    let rows: Vec<_> = muted
        .function_search_groups()
        .into_iter()
        .flat_map(|g| g.rows)
        .collect();
    assert_eq!(rows.len(), FunctionId::ALL.len());
    assert!(
        rows.iter()
            .all(|r| r.muted && r.reason == Some(NEEDS_STACK))
    );

    let fused = searchable_editor_controller("search_unmuted");
    assert!(
        fused
            .function_search_groups()
            .iter()
            .flat_map(|g| &g.rows)
            .all(|r| !r.muted && r.reason.is_none())
    );
}

#[test]
fn function_search_choosing_opens_function_with_flyout() {
    let mut c = searchable_editor_controller("search_choose");
    assert_eq!(
        chip_labels(&c),
        [(BRUSH, false), (PIPETTE, false)],
        "every function is pinned until pins are set"
    );

    c.set_pinned_functions(&[FunctionId::BRUSH]);
    assert_eq!(chip_labels(&c), [(BRUSH, false)]);
    let before = c.brush_toolbar_view();

    c.open_function_search();
    c.function_search_chosen(FunctionId::Pipette);
    assert!(!c.function_search_open());
    assert_eq!(chip_labels(&c), [(BRUSH, false), (PIPETTE, true)]);
    let chips = c.function_chips();
    assert!(chips[1].open && !chips[0].open);
    assert_eq!(c.open_flyout().expect("Pipette's flyout").title, PIPETTE);
    assert_eq!(c.brush_toolbar_view(), before, "choosing selects nothing");
    assert!(chips[0].active && !chips[1].active);

    c.set_pinned_functions(&[]);
    assert_eq!(chip_labels(&c), [(PIPETTE, true)]);
    c.open_function_search();
    c.function_search_chosen(FunctionId::BRUSH);
    assert_eq!(chip_labels(&c), [(BRUSH, true)]);
    c.open_function_search();
    c.function_search_chosen(FunctionId::Pipette);
    assert_eq!(
        chip_labels(&c),
        [(PIPETTE, true)],
        "one temporary chip, the latest"
    );

    c.set_pinned_functions(&[FunctionId::BRUSH]);
    c.open_function_search();
    c.function_search_chosen(FunctionId::BRUSH);
    assert_eq!(
        chip_labels(&c),
        [(BRUSH, false), (PIPETTE, true)],
        "a pinned choice keeps the temporary chip"
    );
    assert!(c.function_chips()[0].open && !c.function_chips()[1].open);

    c.set_pinned_functions(&FunctionId::ALL);
    assert_eq!(
        chip_labels(&c),
        [(BRUSH, false), (PIPETTE, false)],
        "pinning the temporary function makes it a pinned chip"
    );
}

#[test]
fn function_search_muted_choice_opens_without_selecting() {
    let mut c = scratch_controller("search_muted_choice");
    let chips_before: Vec<_> = c.function_chips().iter().map(|m| m.active).collect();
    let before = c.brush_toolbar_view();
    c.function_search_chosen(FunctionId::Pipette);
    let flyout = c.open_flyout().expect("the muted flyout opens");
    assert_eq!(flyout.notice, Some(NEEDS_STACK));
    assert!(flyout.locked);
    assert_eq!(c.brush_toolbar_view(), before);
    let chips_after: Vec<_> = c.function_chips().iter().map(|m| m.active).collect();
    assert_eq!(chips_after, chips_before);
}

#[test]
fn function_search_temporary_chip_is_not_saved() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = searchable_editor_controller("search_not_saved");
    c.install_recent(vec![], dir.path().to_path_buf());
    c.set_pinned_functions(&[FunctionId::BRUSH]);
    c.open_function_search();
    c.function_search_chosen(FunctionId::Pipette);
    c.set_brush_mode(BrushMode::Detail);

    let text = std::fs::read_to_string(dir.path().join("settings.toml")).expect("saved");
    assert!(!text.contains("pipette"), "{text}");
    let saved = focusforge_gui::editor_settings::load(dir.path());
    assert!(saved.functions.contains_key("brush"));
    assert!(!saved.functions.contains_key("pipette"));

    let mut fresh = searchable_editor_controller("search_not_saved_fresh");
    fresh.install_recent(vec![], dir.path().to_path_buf());
    assert_eq!(chip_labels(&fresh), [(BRUSH, false), (PIPETTE, false)]);
}

#[test]
fn function_search_closes_when_leaving_the_editor_or_opening_an_overlay() {
    let mut c = searchable_editor_controller("search_closes");
    c.open_function_search();
    assert!(c.set_mode(ShellMode::Stacking));
    assert!(!c.function_search_open());

    assert!(c.set_mode(ShellMode::Editor));
    c.open_function_search();
    c.toggle_calculator();
    assert!(c.calculator_open() && !c.function_search_open());

    c.close_calculator();
    c.open_function_search();
    if let Some(worker) = c.toggle_analytics() {
        worker.join().expect("count worker");
    }
    assert!(c.analytics_open() && !c.function_search_open());

    c.close_analytics();
    c.open_function_search();
    c.toggle_projects_overlay();
    assert!(c.projects_overlay_open() && !c.function_search_open());
}

#[test]
fn function_search_opening_closes_the_flyout_the_calculator_and_analytics() {
    let mut c = searchable_editor_controller("search_opens_alone");
    c.toggle_function_flyout(FunctionId::BRUSH);
    c.toggle_calculator();
    c.open_function_search();
    assert!(c.function_search_open());
    assert!(c.open_flyout().is_none() && !c.calculator_open());

    c.close_function_search();
    if let Some(worker) = c.toggle_analytics() {
        worker.join().expect("count worker");
    }
    assert!(c.analytics_open());
    c.open_function_search();
    assert!(c.function_search_open() && !c.analytics_open());
}

#[test]
fn function_search_every_change_emits_an_editor_event() {
    let mut c = searchable_editor_controller("search_events");
    let events = record_events(&mut c);
    c.open_function_search();
    c.function_search_edited("p");
    c.function_search_chosen(FunctionId::Pipette);
    c.set_pinned_functions(&[FunctionId::BRUSH]);
    assert!(editor_changes(&events) >= 4);
    let before = editor_changes(&events);
    c.close_function_search();
    assert_eq!(editor_changes(&events), before, "closing a closed search");
}

/// The ids of the rows marked as the keyboard selection.
fn highlighted(c: &AppController) -> Vec<FunctionId> {
    c.function_search_groups()
        .into_iter()
        .flat_map(|g| g.rows)
        .filter(|r| r.highlighted)
        .map(|r| r.id)
        .collect()
}

type Choice = (Vec<(TextKey, bool)>, Option<TextKey>, bool, bool);

/// What a chosen function leaves behind: the chips, the open flyout, whether
/// the search is still open and whether the pipette is armed.
fn after_choice(c: &AppController) -> Choice {
    (
        chip_labels(c),
        c.open_flyout().map(|f| f.title),
        c.function_search_open(),
        c.brush_toolbar_view().picking,
    )
}

/// The recorded events without background workers' completion wakes. A worker
/// the setup started can send its wake after recording begins; the search
/// sends none of these.
fn without_worker_wakes(events: &std::sync::Mutex<Vec<ShellEvent>>) -> Vec<ShellEvent> {
    let mut events = events.lock().unwrap().clone();
    events.retain(|event| {
        !matches!(
            event,
            ShellEvent::CheckpointRenderReady
                | ShellEvent::EditSessionReady
                | ShellEvent::OriginReadersReady
                | ShellEvent::SourcePreviewsReady
                | ShellEvent::ThumbnailsReady
        )
    });
    events
}

/// A searchable editor controller with `pins`, the search open and `query`
/// typed.
fn searching(name: &str, pins: &[FunctionId], query: &str) -> AppController {
    let mut c = searchable_editor_controller(name);
    install_english_function_names(&mut c);
    c.set_pinned_functions(pins);
    c.open_function_search();
    c.function_search_edited(query);
    c
}

#[test]
fn function_search_highlight_and_enter() {
    for pins in [&[FunctionId::BRUSH][..], &[]] {
        for query in ["", "pi", "b", "xyz"] {
            let case = format!("pins {pins:?}, query {query:?}");
            let mut c = searching("search_highlight", pins, query);
            let ids = search_ids(&c);
            assert!(
                highlighted(&c).is_empty(),
                "{case}: no mark before an arrow"
            );

            let events = record_events(&mut c);
            if ids.is_empty() {
                c.function_search_move_highlight(1);
                c.function_search_accept();
                assert_eq!(without_worker_wakes(&events), [], "{case}: nothing to move");
                assert!(c.function_search_open() && c.open_flyout().is_none());
                continue;
            }

            for (i, id) in ids.iter().enumerate() {
                c.function_search_move_highlight(1);
                assert_eq!(highlighted(&c), [*id], "{case}: Down {i}");
            }
            c.function_search_move_highlight(1);
            assert_eq!(
                highlighted(&c),
                [ids[ids.len() - 1]],
                "{case}: no wrap down"
            );
            for id in ids.iter().rev().skip(1) {
                c.function_search_move_highlight(-1);
                assert_eq!(highlighted(&c), [*id], "{case}: Up");
            }
            c.function_search_move_highlight(-1);
            assert_eq!(highlighted(&c), [ids[0]], "{case}: no wrap up");

            // Enter opens the marked row as a click on it does.
            for (target, id) in ids.iter().enumerate() {
                let mut by_key = searching("search_enter_key", pins, query);
                for _ in 0..=target {
                    by_key.function_search_move_highlight(1);
                }
                by_key.function_search_accept();
                let mut by_click = searching("search_enter_click", pins, query);
                by_click.function_search_chosen(*id);
                assert_eq!(
                    after_choice(&by_key),
                    after_choice(&by_click),
                    "{case}: {id}"
                );
                assert!(!by_key.function_search_open());
            }

            // Editing the query clears the mark; Enter then opens the first match.
            c.function_search_move_highlight(1);
            c.function_search_edited(query);
            assert!(highlighted(&c).is_empty(), "{case}: typing clears the mark");
            c.function_search_accept();
            let mut first = searching("search_enter_first", pins, query);
            first.function_search_chosen(ids[0]);
            assert_eq!(
                after_choice(&c),
                after_choice(&first),
                "{case}: first match"
            );
        }
    }

    let mut closed = searchable_editor_controller("search_highlight_closed");
    let events = record_events(&mut closed);
    closed.function_search_move_highlight(1);
    closed.function_search_accept();
    assert_eq!(without_worker_wakes(&events), [], "closed search");
    assert!(closed.open_flyout().is_none());

    let mut unavailable = fused_tab("search_highlight_unavailable", 1);
    assert!(unavailable.set_mode(ShellMode::Editor));
    unavailable.function_search_move_highlight(1);
    unavailable.function_search_accept();
    assert!(unavailable.open_flyout().is_none() && !unavailable.function_search_open());

    // A muted function opens with its reason and is not selected.
    let mut muted = AppController::new_with_mode_for_test(ShellMode::Editor);
    muted.set_function_bar_capacity(1);
    muted.open_function_search();
    assert!(muted.function_search_open());
    let before = muted.brush_toolbar_view();
    muted.function_search_move_highlight(1);
    muted.function_search_move_highlight(1);
    muted.function_search_accept();
    let flyout = muted.open_flyout().expect("the muted flyout opens");
    assert_eq!(flyout.title, PIPETTE);
    assert_eq!(flyout.notice, Some(NEEDS_STACK));
    assert_eq!(muted.brush_toolbar_view(), before, "nothing selected");
    assert!(!muted.function_search_open());
}

#[test]
fn function_search_escape_closes_search_then_flyout() {
    let esc = "\u{1b}";
    let none = Modifiers::NONE;

    let mut c = searchable_editor_controller("search_escape");
    assert_eq!(c.chrome_key(esc, none), ChromeKey::None, "nothing open");

    c.open_function_search();
    let events = record_events(&mut c);
    assert_eq!(c.chrome_key(esc, none), ChromeKey::Consumed);
    assert!(!c.function_search_open());
    assert_eq!(editor_changes(&events), 1, "one close, as a click outside");
    assert_eq!(c.chrome_key(esc, none), ChromeKey::None);

    c.toggle_function_flyout(FunctionId::BRUSH);
    assert!(c.open_flyout().is_some());
    assert_eq!(c.chrome_key(esc, none), ChromeKey::Consumed);
    assert!(c.open_flyout().is_none());

    // Opening the search closes the flyout and choosing closes the search, so
    // one Escape ends whichever is open.
    c.open_function_search();
    c.function_search_chosen(FunctionId::Pipette);
    assert!(c.open_flyout().is_some() && !c.function_search_open());
    c.open_function_search();
    assert!(c.open_flyout().is_none() && c.function_search_open());
    assert_eq!(c.chrome_key(esc, none), ChromeKey::Consumed);
    assert!(!c.function_search_open());
    assert_eq!(c.chrome_key(esc, none), ChromeKey::None);

    c.toggle_calculator();
    assert_eq!(c.chrome_key(esc, none), ChromeKey::Consumed);
    assert!(!c.calculator_open());
    if let Some(worker) = c.toggle_analytics() {
        worker.join().expect("count worker");
    }
    assert_eq!(c.chrome_key(esc, none), ChromeKey::Consumed);
    assert!(!c.analytics_open());
    c.toggle_projects_overlay();
    assert_eq!(c.chrome_key(esc, none), ChromeKey::Consumed);
    assert!(!c.projects_overlay_open());
}

// tier: synthetic; layer: GUI view
#[test]
fn joined_labels_keep_their_value_in_every_language() {
    use focusforge_gui::{FunctionChipView, Shell};
    use i_slint_backend_testing::ElementHandle;
    use slint::ComponentHandle as _;

    let rig = common::headless(scratch_controller("joined_labels"));
    let shell = rig.app.global::<Shell>();
    shell.set_show_empty_state(false);
    shell.set_mode("editor".into());
    let labels = ["Smudge", "Clone"];
    let views: Vec<_> = labels
        .iter()
        .map(|label| FunctionChipView {
            id: label.to_lowercase().into(),
            label: (*label).into(),
            ..Default::default()
        })
        .collect();
    shell.set_function_chips(std::rc::Rc::new(slint::VecModel::from(views)).into());

    let assert_chevrons = |words: &str| {
        for label in labels {
            let name = format!("{label} {words}");
            let found = ElementHandle::find_by_accessible_label(&rig.app, &name).count();
            assert_eq!(found, 1, "one chevron named {name:?}");
        }
    };
    assert_chevrons("settings");

    focusforge_gui::window_language::apply(Some("qps"));
    assert_chevrons("šéţţíñĝš ~~~");
    focusforge_gui::window_language::apply(Some("en"));
    assert_chevrons("settings");
}
