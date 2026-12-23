// SPDX-License-Identifier: GPL-3.0-only

//! Headless geometry: `i_slint_backend_testing::init_no_event_loop()`
//! simulates a windowing system without one and renders no pixels, exactly
//! as `tests/theme.rs` already relies on. Every rect is read back and
//! measured, never assumed.

use crate::common;
use focusforge_gui::Shell;
use std::fs;
use std::path::PathBuf;

use common::{label, type_into};
use focusforge_gui::texts::{Text, TextKey, english, render};
use focusforge_gui::viewport::PaneRect;
use focusforge_gui::{AppController, AppWindow, StorageFolder};
use i_slint_backend_testing::{AccessibleRole, ElementHandle, ElementQuery};
use slint::ComponentHandle;

/// A headless `AppWindow`, sized explicitly -- `TestingWindow::size()`
/// otherwise reports 800 x 600 until set (`i-slint-backend-testing`
/// 1.19.1's `TestingWindow`).
fn app_at(width: u32, height: u32) -> AppWindow {
    common::init_window_backend();
    let app = AppWindow::new().unwrap();
    app.window()
        .set_size(slint::PhysicalSize::new(width, height));
    app
}

/// `(x, y, width, height)` of the element `id` matches, in logical pixels.
/// `id` is `"<Component>::<local-id>"`, mapping `_` to `-` (`i-slint-
/// backend-testing` 1.19.1's `ElementQuery::match_id`).
fn rect(app: &AppWindow, id: &str) -> (f32, f32, f32, f32) {
    let handle = ElementQuery::from_root(app)
        .match_id(id)
        .find_first()
        .unwrap_or_else(|| panic!("no element matched id {id:?}"));
    let pos = handle.absolute_position();
    let size = handle.size();
    (pos.x, pos.y, size.width, size.height)
}

const EPS: f32 = 0.5;

// tier: synthetic; layer: GUI view
#[test]
fn open_choice_button_counts_projects() {
    let app = app_at(1440, 900);
    let shell = app.global::<Shell>();
    shell.set_question_open(true);
    for (count, label) in [
        (1, "Open as 1 project"),
        (2, "Open as 2 projects"),
        (3, "Open as 3 projects"),
    ] {
        shell.set_question_project_count(count);
        let button = ElementQuery::from_root(&app)
            .match_descendants()
            .match_accessible_role(AccessibleRole::Button)
            .match_accessible_label(label)
            .find_first();
        assert!(button.is_some(), "{count}: no button reads {label:?}");
    }
}

// tier: synthetic; layer: GUI view
#[test]
fn default_key_caps_follow_the_window_language() {
    use slint::Model as _;

    let app = app_at(1440, 900);
    let caps = || -> Vec<String> {
        let caps = app.global::<Shell>().get_function_search_key_caps();
        caps.iter().map(Into::into).collect()
    };
    assert_eq!(caps(), ["Ctrl", "K"]);

    focusforge_gui::window_language::apply(Some("qps"));
    let translated = caps();
    focusforge_gui::window_language::apply(Some("en"));
    assert_eq!(translated.len(), 2);
    for (cap, english) in translated.iter().zip(["Ctrl", "K"]) {
        assert_ne!(cap, english);
    }
}

// tier: synthetic; layer: GUI view
#[test]
fn shortcuts_tab_follows_the_window_language() {
    use focusforge_gui::input_map::{Action, DEFAULT_BINDINGS, Modifiers};
    use slint::Model as _;

    let dir = tempfile::tempdir().unwrap();
    let mut controller = AppController::new_with_mode_for_test(focusforge_gui::ShellMode::Editor);
    controller.install_recent(vec![], dir.path().to_path_buf());
    let undo = DEFAULT_BINDINGS
        .iter()
        .position(|b| b.editor == Some(Action::Undo))
        .expect("an Undo row");
    let ctrl = Modifiers {
        ctrl: true,
        ..Modifiers::NONE
    };
    assert!(controller.start_listening(undo));
    assert!(controller.shortcut_key("k", ctrl));
    assert!(controller.apply_shortcut());

    let app = input_map_window(1440, 900, &controller);
    let drawn = || -> [String; 3] {
        let areas = app.global::<Shell>().get_shortcut_areas();
        let general = areas.row_data(0).expect("a block");
        let message = areas
            .iter()
            .flat_map(|area| area.rows.iter().collect::<Vec<_>>())
            .find(|row| row.binding == undo as i32)
            .expect("Undo's row")
            .message;
        [
            general.heading.into(),
            general.rows.row_data(0).expect("a row").label.into(),
            message.into(),
        ]
    };
    let english = drawn();
    assert_eq!(
        english,
        [
            "General",
            "New project",
            &format!(
                "{} is used by Search tools.",
                common::drawn_chord(&["Ctrl", "K"])
            )
        ]
    );

    focusforge_gui::window_language::apply(Some("qps"));
    focusforge_gui::bridge::push_input_map_view(&app, &controller);
    let pseudo = drawn();
    let word = |key| render(&app, &Text::new(key));
    let (ctrl_cap, holder) = (
        common::drawn_ctrl_cap(word(TextKey::CapCtrl)),
        word(TextKey::ActionOpenFunctionSearch),
    );
    focusforge_gui::window_language::apply(Some("en"));
    for (pseudo, english) in pseudo.iter().zip(&english) {
        assert_ne!(pseudo, english);
    }
    let message = &pseudo[2];
    for part in [ctrl_cap.as_str(), holder.as_str(), "K"] {
        assert!(message.contains(part), "{part:?} in {message:?}");
    }
}

fn assert_rect(app: &AppWindow, id: &str, expected: (f32, f32, f32, f32)) {
    let got = rect(app, id);
    assert!(
        (got.0 - expected.0).abs() < EPS
            && (got.1 - expected.1).abs() < EPS
            && (got.2 - expected.2).abs() < EPS
            && (got.3 - expected.3).abs() < EPS,
        "{id}: got {got:?}, expected {expected:?}"
    );
}

#[test]
fn shell_bands_match_the_spec() {
    let app = app_at(1440, 900);
    // The toolbar row only renders with a project open; these bands assume
    // one is.
    app.global::<Shell>().set_show_empty_state(false);

    assert_rect(&app, "AppWindow::tab-strip", (0.0, 0.0, 1440.0, 36.0));
    assert_rect(&app, "AppWindow::icon-bar", (0.0, 36.0, 45.0, 864.0));
    assert_rect(&app, "AppWindow::toolbar", (45.0, 36.0, 1094.0, 45.0));
    assert_rect(
        &app,
        "AppWindow::canvas-ground",
        (45.0, 81.0, 1094.0, 775.0),
    );
    assert_rect(&app, "FFCanvas::pane-left", (57.0, 93.0, 530.0, 751.0));
    assert_rect(&app, "FFCanvas::pane-right", (597.0, 93.0, 530.0, 751.0));
    assert_rect(&app, "AppWindow::dock", (1139.0, 36.0, 301.0, 820.0));
    assert_rect(&app, "AppWindow::bottom-bar", (45.0, 856.0, 1395.0, 44.0));
}

#[test]
fn shell_bands_hold_at_the_minimum() {
    let app = app_at(1200, 760);
    app.global::<Shell>().set_show_empty_state(false);

    assert_rect(&app, "AppWindow::tab-strip", (0.0, 0.0, 1200.0, 36.0));
    assert_rect(&app, "AppWindow::icon-bar", (0.0, 36.0, 45.0, 724.0));
    assert_rect(&app, "AppWindow::toolbar", (45.0, 36.0, 854.0, 45.0));
    assert_rect(&app, "AppWindow::canvas-ground", (45.0, 81.0, 854.0, 635.0));
    assert_rect(&app, "FFCanvas::pane-left", (57.0, 93.0, 410.0, 611.0));
    assert_rect(&app, "FFCanvas::pane-right", (477.0, 93.0, 410.0, 611.0));
    assert_rect(&app, "AppWindow::dock", (899.0, 36.0, 301.0, 680.0));
    assert_rect(&app, "AppWindow::bottom-bar", (45.0, 716.0, 1155.0, 44.0));

    for id in [
        "AppWindow::tab-strip",
        "AppWindow::toolbar",
        "AppWindow::canvas-ground",
        "AppWindow::dock",
        "AppWindow::bottom-bar",
        "FFCanvas::pane-left",
        "FFCanvas::pane-right",
    ] {
        let (_, _, w, h) = rect(&app, id);
        assert!(w > 0.0 && h > 0.0, "{id}: non-positive size {w}x{h}");
    }
}

/// The panes are 10 px apart and no element is drawn in the strip between them.
#[test]
fn no_divider_sits_between_the_panes() {
    let app = app_at(1440, 900);
    app.global::<Shell>().set_show_empty_state(false);

    let (left_x, _, left_w, _) = rect(&app, "FFCanvas::pane-left");
    let (right_x, ..) = rect(&app, "FFCanvas::pane-right");
    let (strip_start, strip_end) = (left_x + left_w, right_x);
    assert_eq!(strip_end - strip_start, 10.0, "the gap between the panes");

    let inside: Vec<_> = ElementQuery::from_root(&app)
        .match_descendants()
        .find_all()
        .into_iter()
        .filter(|el| {
            let (pos, size) = (el.absolute_position(), el.size());
            size.width > 0.0
                && size.height > 0.0
                && pos.x >= strip_start - EPS
                && pos.x + size.width <= strip_end + EPS
        })
        .map(|el| (el.type_name(), el.id(), el.absolute_position(), el.size()))
        .collect();
    assert!(
        inside.is_empty(),
        "elements inside the pane gap: {inside:?}"
    );
}

#[test]
fn window_minimum_size_is_enforced() {
    // The WM-level refusal itself needs a window manager, which no headless
    // backend has -- that half needs a real window. This test pins the
    // binding a headless backend *can* see: the root's own
    // `min-width`/`min-height` read `ShellGeometry`'s 1200/760.
    let app_slint = fs::read_to_string(common::ui_dir().join("app.slint")).unwrap();
    assert!(app_slint.contains("min-width: ShellGeometry.min-width"));
    assert!(app_slint.contains("min-height: ShellGeometry.min-height"));

    let geometry_slint = fs::read_to_string(common::ui_dir().join("geometry.slint")).unwrap();
    assert!(geometry_slint.contains("min-width: 1200px"));
    assert!(geometry_slint.contains("min-height: 760px"));
}

#[test]
fn checkpoint_panel_shows_its_empty_state() {
    let app = app_at(1440, 900);
    app.global::<Shell>().set_project_loaded(true);

    let panel = ElementQuery::from_root(&app)
        .match_id("FFDock::checkpoint-panel")
        .find_first();
    let panel = panel.expect("no element matched id \"FFDock::checkpoint-panel\"");
    let tabs = ElementQuery::from_root(&app)
        .match_id("FFDock::dock-tabs")
        .find_first();
    let tabs = tabs.expect("no element matched id \"FFDock::dock-tabs\"");

    assert!(
        panel.absolute_position().y > tabs.absolute_position().y,
        "checkpoint-panel must sit below dock-tabs"
    );

    let export = ElementQuery::from_root(&app)
        .match_id("FFCheckpointPanel::checkpoint-export")
        .find_first()
        .expect("no element matched id \"FFCheckpointPanel::checkpoint-export\"");
    assert_eq!(export.accessible_enabled(), Some(false));
}

#[test]
fn checkpoint_panel_touches_no_storage() {
    // Rows come only from an open project's history; with no tab there are
    // none. A tab with a project shows its rows (`tests/checkpoint_panel.rs`).
    let controller = focusforge_gui::AppController::new();
    assert!(controller.checkpoints_panel().entries.is_empty());
    assert!(!controller.export_enabled());

    // The canvas legitimately touches storage (a project's TIFFs),
    // `input_config.rs` is a config file, `settings_panel.rs` is the one
    // module allowed to name the schema/registry crate, and `diagnostics.rs`
    // is the one module allowed to name the timing/measurement API --
    // every other file reaches it through `crate::diagnostics`, never
    // `focusforge_core` directly. `checkpoints.rs` reads the history the
    // panel lists, beside `job.rs`, which reads its planes, and `brush.rs`,
    // which builds the stored stroke's path in core's own point type.
    // `performance_settings.rs` parses its cap strings with core's size
    // syntax and hands `main` core's allocator arena cap. `calculator.rs`
    // plans through core's step calculator, and `live_stack.rs` validates
    // its capture settings against their parameter schemas, as `rig.rs`
    // checks the Frame timeout it passes to the connection test.
    // `sheet_specimens.rs` reads fixture frames for the theme sheet and is not
    // compiled without that feature. `storage_start.rs` copies and clears
    // settings, log and crash report files at start.
    // Excluded by name: this test's own subject is the checkpoint
    // panel, not the whole crate. Source preview reductions also read frames.
    let canvas_files = [
        "checkpoints.rs",
        "brush.rs",
        "canvas.rs",
        "gpu_canvas.rs",
        "entry.rs",
        "input_config.rs",
        "settings_panel.rs",
        "diagnostics.rs",
        "job.rs",
        "images.rs",
        "source_previews.rs",
        "overlay.rs",
        "performance_settings.rs",
        "calculator.rs",
        "live_stack.rs",
        "rig.rs",
        "analytics.rs",
        "recent.rs",
        "settings.rs",
        "sheet_specimens.rs",
        "storage_start.rs",
    ];
    for path in common::find_rust_files(&common::src_dir()) {
        if path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| canvas_files.contains(&n))
        {
            continue;
        }
        let contents = fs::read_to_string(&path).unwrap();
        let production = common::production_rust_source(&contents);
        for needle in ["focusforge_core", "fs::read", "File::open"] {
            assert!(
                !production.contains(needle),
                "{}: contains {needle:?} -- the checkpoint panel must touch no storage",
                path.display()
            );
        }
    }
}

/// The zoom cluster sits at the bottom bar's right end: the zoom pill (zoom
/// out, readout, zoom in) is 28 high, `Fit` is a 28 high pill 14 px after it
/// and ends 12 px from the bar's right edge, at every width from 1200 to 1920.
#[test]
fn zoom_cluster_sits_at_the_bottom_bar_right_end() {
    for width in [1200, 1440, 1920] {
        let app = app_at(width, 900);
        let bar = rect(&app, "AppWindow::bottom-bar");
        let group = rect(&app, "FFZoomCluster::zoom-group");
        let fit = rect(&app, "FFZoomCluster::zoom-fit");
        let case = format!("{width}px wide");

        assert_eq!(group.3, 28.0, "{case}: zoom pill height");
        assert_eq!(fit.3, 28.0, "{case}: Fit pill height");
        assert_eq!(fit.1, bar.1 + (44.0 - 28.0) / 2.0, "{case}: pills centred");
        assert_eq!(group.1, fit.1, "{case}: pills share a row");
        assert_eq!(
            group.0 + group.2 + 14.0,
            fit.0,
            "{case}: Fit follows the zoom pill"
        );
        assert_eq!(
            bar.0 + bar.2 - (fit.0 + fit.2),
            12.0,
            "{case}: Fit's right inset"
        );
        assert_eq!(
            rect(&app, "FFZoomCluster::zoom-out").2,
            24.0,
            "{case}: zoom buttons are 24 px"
        );
    }

    // Neither pane carries a zoom control of its own -- the cluster is the
    // only place in the shell a zoom gesture's *button* form reaches.
    // `FFPane`/`FFCanvas` (`ui/shell/canvas.slint`) declare no `FFZoomCluster`
    // and no standalone zoom `TouchArea`; `FFZoomCluster` itself lives only
    // in `ui/shell/bottom_bar.slint`.
    let canvas_slint =
        fs::read_to_string(common::ui_dir().join("shell").join("canvas.slint")).unwrap();
    let code = common::strip_line_comments(&canvas_slint);
    assert!(
        !code.contains("FFZoomCluster") && !code.contains("zoom-in") && !code.contains("zoom-out"),
        "ui/shell/canvas.slint must declare no zoom control of its own"
    );
}

/// Before a project is open there is no viewport to zoom or fit, so the
/// whole cluster -- not just the readout text -- is greyed and inert:
/// greying the readout alone would leave the buttons looking live.
#[test]
fn zoom_cluster_is_disabled_without_a_project() {
    let app = app_at(1440, 900);

    for id in [
        "FFZoomCluster::zoom-out",
        "FFZoomCluster::zoom-in",
        "FFZoomCluster::zoom-fit",
    ] {
        let handle = ElementQuery::from_root(&app)
            .match_id(id)
            .find_first()
            .unwrap_or_else(|| panic!("no element matched id {id:?}"));
        assert_eq!(
            handle.accessible_enabled(),
            Some(false),
            "{id}: must be disabled while no project is open"
        );
    }
}

/// With no project open `zoom-readout` is bound from an empty Rust string
/// (`AppController::zoom_readout`); the cluster shows an em dash rather
/// than a blank gap so the readout still reads as a real, if inert, part
/// of the control.
#[test]
fn zoom_readout_shows_a_dash_without_a_project() {
    let app = app_at(1440, 900);

    let readout = ElementQuery::from_root(&app)
        .match_id("FFZoomCluster::zoom-readout")
        .find_first()
        .expect("no element matched id \"FFZoomCluster::zoom-readout\"");
    assert_eq!(readout.accessible_label().as_deref(), Some("—"));
}

/// The readout keeps the same room for every value, so the zoom pill does
/// not jump while zooming.
#[test]
fn zoom_pill_keeps_its_width_for_every_readout() {
    let app = app_at(1440, 900);
    let widths = ["2%", "39.1%", "100%", "999%"].map(|readout| {
        app.global::<Shell>().set_zoom_readout(readout.into());
        rect(&app, "FFZoomCluster::zoom-group").2
    });
    assert_eq!(widths, [widths[0]; 4]);
}

/// The maximise glyph must look different maximised than not.
/// `ElementQuery` cannot read an `Image` element's `source` back, so this
/// asserts the same `window-maximized`
/// binding through the accessible label the glyph button carries alongside
/// it -- proving the binding actually depends on the property, not just
/// that both a "Maximize" and a "Restore" string exist somewhere in the
/// source.
#[test]
fn maximize_glyph_reflects_the_maximized_state() {
    let app = app_at(1440, 900);

    let label = || {
        ElementQuery::from_root(&app)
            .match_id("FFTabStrip::window-maximize")
            .find_first()
            .expect("no element matched id \"FFTabStrip::window-maximize\"")
            .accessible_label()
    };

    assert_eq!(
        label().as_deref(),
        Some("Maximize"),
        "not maximized must read \"Maximize\""
    );

    app.set_window_maximized(true);
    assert_eq!(
        label().as_deref(),
        Some("Restore"),
        "maximized must read \"Restore\" -- the label did not follow the property"
    );

    app.set_window_maximized(false);
    assert_eq!(
        label().as_deref(),
        Some("Maximize"),
        "un-maximizing again must flip the label back"
    );
}

/// `FFManifestList`'s own rect, found by type since the panel gives its one
/// instance no local id.
fn manifest_list_rect(app: &AppWindow) -> (f32, f32, f32, f32) {
    let handle = ElementQuery::from_root(app)
        .match_descendants()
        .match_type_name("FFManifestList")
        .find_first()
        .expect("no FFManifestList element found");
    let pos = handle.absolute_position();
    let size = handle.size();
    (pos.x, pos.y, size.width, size.height)
}

fn manifest_row(name: &str) -> focusforge_gui::FFManifestRow {
    focusforge_gui::FFManifestRow {
        name: name.into(),
        value: "1 KB".into(),
        not_redacted: false,
    }
}

/// The footer sits at one position throughout every state the diagnostics
/// panel can show, and the manifest list's own size never grows with its
/// row count -- both load-bearing for "every row present in every state"
/// layout.
#[test]
fn diagnostics_panel_footer_and_list_are_stable_across_states() {
    let app = app_at(1440, 900);
    app.global::<Shell>().set_settings_open(true);
    app.global::<Shell>()
        .set_settings_section("diagnostics".into());

    let one_row = std::rc::Rc::new(slint::VecModel::from(vec![manifest_row("adapter.json")]));
    app.global::<Shell>().set_diagnostics_rows(one_row.into());

    let footer_id = "FFDiagnosticsPanel::footer";
    let idle = rect(&app, footer_id);
    let (_, _, idle_width, idle_height) = manifest_list_rect(&app);

    app.global::<Shell>()
        .set_diagnostics_include_minidumps(true);
    assert_rect(&app, footer_id, idle);

    app.global::<Shell>()
        .set_diagnostics_status("existing-file".into());
    app.global::<Shell>()
        .set_diagnostics_message("Replaces the existing file.".into());
    app.global::<Shell>()
        .set_diagnostics_primary_label("Replace".into());
    assert_rect(&app, footer_id, idle);

    app.global::<Shell>()
        .set_diagnostics_status("writing".into());
    app.global::<Shell>().set_diagnostics_busy(true);
    app.global::<Shell>()
        .set_diagnostics_primary_label("Writing…".into());
    assert_rect(&app, footer_id, idle);

    app.global::<Shell>()
        .set_diagnostics_status("written".into());
    app.global::<Shell>().set_diagnostics_busy(false);
    app.global::<Shell>()
        .set_diagnostics_message("Saved.".into());
    app.global::<Shell>()
        .set_diagnostics_primary_label("Create support file".into());
    assert_rect(&app, footer_id, idle);

    app.global::<Shell>()
        .set_diagnostics_status("failed".into());
    app.global::<Shell>()
        .set_diagnostics_message("Couldn't save the support file.".into());
    app.global::<Shell>()
        .set_diagnostics_primary_label("Create support file".into());
    assert_rect(&app, footer_id, idle);

    let many_rows = std::rc::Rc::new(slint::VecModel::from(
        (0..12)
            .map(|i| manifest_row(&format!("entry-{i}.json")))
            .collect::<Vec<_>>(),
    ));
    app.global::<Shell>().set_diagnostics_rows(many_rows.into());
    let (_, _, width, height) = manifest_list_rect(&app);
    assert!(
        (width - idle_width).abs() < EPS && (height - idle_height).abs() < EPS,
        "the manifest list's own size must not grow with the row count: got {width}x{height}, expected {idle_width}x{idle_height}"
    );
}

/// While no scan has completed, the footer stays at its idle position and
/// only the primary action disables -- the toggle and destination field are
/// bound on `busy` alone and stay live throughout.
#[test]
fn diagnostics_panel_loading() {
    let app = app_at(1440, 900);
    app.global::<Shell>().set_settings_open(true);
    app.global::<Shell>()
        .set_settings_section("diagnostics".into());

    let footer_id = "FFDiagnosticsPanel::footer";
    let idle = rect(&app, footer_id);

    let primary_id = "FFDiagnosticsPanel::bundle-primary";
    let primary = || {
        ElementQuery::from_root(&app)
            .match_id(primary_id)
            .find_first()
            .unwrap_or_else(|| panic!("no element matched id {primary_id:?}"))
    };
    assert_eq!(primary().accessible_enabled(), Some(true));

    app.global::<Shell>().set_diagnostics_loading(true);
    assert_rect(&app, footer_id, idle);
    assert_eq!(primary().accessible_enabled(), Some(false));

    app.global::<Shell>().set_diagnostics_loading(false);
    assert_eq!(primary().accessible_enabled(), Some(true));
}

/// `FFDiagnosticsPanel`'s own rect, found by type since the settings frame
/// gives its one instance no local id.
fn diagnostics_panel_rect(app: &AppWindow) -> (f32, f32, f32, f32) {
    let handle = ElementQuery::from_root(app)
        .match_descendants()
        .match_type_name("FFDiagnosticsPanel")
        .find_first()
        .expect("no FFDiagnosticsPanel element found");
    let pos = handle.absolute_position();
    let size = handle.size();
    (pos.x, pos.y, size.width, size.height)
}

fn is_inside(inner: (f32, f32, f32, f32), outer: (f32, f32, f32, f32)) -> bool {
    inner.0 >= outer.0 - EPS
        && inner.1 >= outer.1 - EPS
        && inner.0 + inner.2 <= outer.0 + outer.2 + EPS
        && inner.1 + inner.3 <= outer.1 + outer.3 + EPS
}

/// A failure message and a destination far longer than their slots stay
/// inside the slot and the panel, and leave the footer and the status slot
/// where the idle panel has them.
#[test]
fn diagnostics_long_failure_message_keeps_the_footer() {
    let message = "disk full ".repeat(20);
    let destination = "/data/".repeat(50);
    assert_eq!(message.chars().count(), 200);
    assert_eq!(destination.chars().count(), 300);

    for (width, height) in [(1440u32, 900u32), (1100, 700)] {
        let app = app_at(width, height);
        app.global::<Shell>().set_settings_open(true);
        app.global::<Shell>()
            .set_settings_section("diagnostics".into());
        let footer = rect(&app, "FFDiagnosticsPanel::footer");
        let slot = rect(&app, "FFDiagnosticsPanel::status-slot");

        app.global::<Shell>()
            .set_diagnostics_destination(destination.as_str().into());
        app.global::<Shell>()
            .set_diagnostics_status("failed".into());
        app.global::<Shell>()
            .set_diagnostics_message(message.as_str().into());

        assert_rect(&app, "FFDiagnosticsPanel::footer", footer);
        assert_rect(&app, "FFDiagnosticsPanel::status-slot", slot);
        let panel = diagnostics_panel_rect(&app);
        let shown = rect(&app, "FFDiagnosticsPanel::message");
        assert!(
            is_inside(shown, slot) && is_inside(shown, panel),
            "message at {width}x{height}: {shown:?} must lie inside the slot {slot:?} and the panel {panel:?}"
        );
        let field = rect(&app, "FFDiagnosticsPanel::dest-field");
        assert!(
            is_inside(field, panel),
            "dest-field at {width}x{height}: {field:?} must lie inside the panel {panel:?}"
        );
    }
}

fn ui_source(relative: &str) -> String {
    common::strip_line_comments(&fs::read_to_string(common::ui_dir().join(relative)).unwrap())
}

/// A row's text can take the accent colour, and the component sheet draws
/// that tone, a wrapped paragraph and the 6 px gap between paragraphs.
#[test]
fn row_text_accent_and_paragraph_gap_are_on_the_sheet() {
    let row_text = ui_source("components/ff_row_text.slint");
    assert!(row_text.contains("in property <bool> accent: false;"));
    assert!(row_text.contains("Theme.accent-default"));

    let geometry = ui_source("geometry.slint");
    assert!(geometry.contains("settings-paragraph-gap: 6px;"));

    let sheet = ui_source("theme_sheet.slint");
    for needle in [
        "accent: true;",
        "wrap: word-wrap;",
        "spacing: ShellGeometry.settings-paragraph-gap;",
    ] {
        assert!(sheet.contains(needle), "the sheet does not draw {needle:?}");
    }
}

/// The Diagnostics tab is layout over shared components: its heading, rows
/// and status lines are the shared section, row and status text, it styles
/// nothing itself, its footer sizes nothing, and its message elides to one
/// line (geometry cannot show elision, so the source must).
#[test]
fn diagnostics_panel_composes_only_shared_components() {
    let panel = ui_source("shell/settings_modal/diagnostics_panel.slint");
    for needle in [
        " Text {",
        "color:",
        "font-",
        "background",
        "border-",
        "height: 20px",
        "height: 22px",
        "Theme.status-",
    ] {
        assert!(!panel.contains(needle), "the panel sets {needle:?}");
    }
    for shared in ["FFSettingsSection {", "FFSettingsRow {", "FFStatusText {"] {
        assert!(panel.contains(shared), "the panel does not draw {shared}");
    }

    let footer = panel
        .split("footer :=")
        .nth(1)
        .expect("the panel has a footer");
    assert!(footer.trim_start().starts_with("HorizontalLayout"));
    assert!(!footer.contains("px"), "the footer sizes nothing itself");

    let message = panel
        .split("message := FFStatusText")
        .nth(1)
        .expect("the panel has a message line")
        .split('}')
        .next()
        .unwrap();
    assert!(
        message.contains("overflow: elide"),
        "the message must elide"
    );
}

/// The action row's status line is the shared status text, so the status
/// colours are written once, in the primitive.
#[test]
fn settings_action_row_draws_its_status_line_through_the_status_text() {
    let row = ui_source("components/ff_settings_action_row.slint");
    assert!(row.contains("FFStatusText {"));
    for needle in [" Text {", "Theme.status-"] {
        assert!(!row.contains(needle), "the action row writes {needle:?}");
    }
}

/// The action row's status line starts where the helper text does and runs to
/// the row's right edge: the content width less the label column.
#[test]
fn settings_action_row_status_line_starts_in_the_helper_column() {
    let app = app_at(1440, 900);
    app.global::<Shell>().set_settings_open(true);
    app.global::<Shell>().set_settings_section("storage".into());
    let helper = rect(&app, "FFSettingsActionRow::helper-text");
    let status = rect(&app, "FFSettingsActionRow::status");
    assert!(
        (status.0 - helper.0).abs() < EPS,
        "status x {} but helper x {}",
        status.0,
        helper.0
    );
    assert!(
        (status.2 - 310.0).abs() < EPS,
        "status width {}, expected 450 - 140",
        status.2
    );
}

/// Tab component each section renders, by slug. Every other tab component is
/// absent while a section is selected.
pub(crate) const SETTINGS_TABS: [(&str, &str); 6] = [
    ("performance", "FFPerformanceTab"),
    ("appearance", "FFAppearanceTab"),
    ("storage", "FFStorageTab"),
    ("input-map", "FFInputMapTab"),
    ("diagnostics", "FFDiagnosticsPanel"),
    ("about", "FFAboutTab"),
];

/// The rail's entries top to bottom. A component's root element is reported
/// once per element merged into its item, so entries are told apart by
/// position.
fn nav_rail_entries(app: &AppWindow) -> Vec<i_slint_backend_testing::ElementHandle> {
    let mut entries: Vec<i_slint_backend_testing::ElementHandle> = Vec::new();
    for handle in ElementQuery::from_root(app)
        .match_descendants()
        .match_type_name("FFNavRailEntry")
        .find_all()
    {
        if entries
            .iter()
            .all(|seen| seen.absolute_position() != handle.absolute_position())
        {
            entries.push(handle);
        }
    }
    entries
}

fn settings_slint_sources() -> Vec<(String, String)> {
    let dir = common::ui_dir().join("shell");
    let mut files = vec![dir.join("settings_modal.slint")];
    files.extend(common::find_slint_files(&dir.join("settings_modal")));
    files
        .into_iter()
        .map(|path| {
            let code = common::strip_line_comments(&fs::read_to_string(&path).unwrap());
            // Matched by `/`-separated suffixes, whatever the platform's separator is.
            (path.display().to_string().replace('\\', "/"), code)
        })
        .collect()
}

/// Opening Settings without choosing a section (the icon bar's Settings button) shows Performance:
/// the window's initial section is the controller's default, and the rail
/// marks that entry selected.
#[test]
fn settings_open_with_performance_selected() {
    let app = app_at(1440, 900);
    assert_eq!(
        app.global::<Shell>().get_settings_section().as_str(),
        focusforge_gui::SettingsSection::default().slug()
    );
    app.global::<Shell>().set_settings_open(true);
    let checked: Vec<Option<bool>> = nav_rail_entries(&app)
        .iter()
        .map(|entry| entry.accessible_checked())
        .collect();
    assert_eq!(
        checked,
        [
            Some(true),
            Some(false),
            Some(false),
            Some(false),
            Some(false),
            Some(false)
        ]
    );
}

/// The rail carries one entry per live section, in `SettingsSection::ALL`
/// order, whichever entry is selected, and activating an entry raises its
/// slug.
#[test]
fn settings_nav_rail_lists_only_live_sections() {
    let app = app_at(1440, 900);
    app.global::<Shell>().set_settings_open(true);
    let selected = std::rc::Rc::new(std::cell::RefCell::new(Vec::<String>::new()));
    app.global::<Shell>().on_settings_section_selected({
        let selected = selected.clone();
        move |slug| selected.borrow_mut().push(slug.to_string())
    });

    let slugs: Vec<&str> = focusforge_gui::SettingsSection::ALL
        .iter()
        .map(|section| section.slug())
        .collect();
    for start in &slugs {
        app.global::<Shell>().set_settings_section((*start).into());
        let entries = nav_rail_entries(&app);
        let labels: Vec<String> = entries
            .iter()
            .map(|entry| entry.accessible_label().unwrap().to_string())
            .collect();
        assert_eq!(
            labels,
            [
                "Performance",
                "Appearance",
                "Storage",
                "Input",
                "Diagnostics",
                "About"
            ],
            "from {start}"
        );
        assert_eq!(labels.len(), slugs.len());

        selected.borrow_mut().clear();
        for entry in &entries {
            entry.invoke_accessible_default_action();
        }
        assert_eq!(*selected.borrow(), slugs, "from {start}");
    }

    for (path, code) in settings_slint_sources() {
        assert!(!code.contains("\"General\""), "{path} names a General tab");
    }
    let entry =
        fs::read_to_string(common::ui_dir().join("components/ff_nav_rail_entry.slint")).unwrap();
    assert!(
        !common::strip_line_comments(&entry).contains("enabled"),
        "a rail entry has no disabled state"
    );
}

/// One mouse click activates an entry and leaves the keyboard focus ring
/// off.
#[test]
fn a_mouse_click_on_a_rail_entry_selects_it_without_a_focus_ring() {
    let app = app_at(1440, 900);
    app.global::<Shell>().set_settings_open(true);
    let selected = std::rc::Rc::new(std::cell::RefCell::new(Vec::<String>::new()));
    app.global::<Shell>().on_settings_section_selected({
        let selected = selected.clone();
        move |slug| selected.borrow_mut().push(slug.to_string())
    });

    nav_rail_entries(&app)[1].mock_single_click(slint::platform::PointerEventButton::Left);

    assert_eq!(*selected.borrow(), ["appearance"]);
    assert!(
        ElementQuery::from_root(&app)
            .match_id("FFNavRailEntry::ring")
            .find_first()
            .is_none(),
        "a mouse click must not draw the keyboard focus ring"
    );
}

/// Tab reaches a rail entry and draws its ring; Return and Space then
/// activate the focused entry, and any other key does not.
#[test]
fn return_and_space_activate_the_focused_rail_entry() {
    use slint::platform::{Key, WindowEvent};

    let app = app_at(1440, 900);
    app.global::<Shell>().set_settings_open(true);
    let selected = std::rc::Rc::new(std::cell::RefCell::new(Vec::<String>::new()));
    app.global::<Shell>().on_settings_section_selected({
        let selected = selected.clone();
        move |slug| selected.borrow_mut().push(slug.to_string())
    });
    let press = |key: slint::SharedString| {
        app.window()
            .dispatch_event(WindowEvent::KeyPressed { text: key.clone() });
        app.window()
            .dispatch_event(WindowEvent::KeyReleased { text: key });
    };
    let ring_shown = || {
        ElementQuery::from_root(&app)
            .match_id("FFNavRailEntry::ring")
            .find_first()
            .is_some()
    };
    let tab_to_ring = || {
        for _ in 0..40 {
            if ring_shown() {
                return;
            }
            press(Key::Tab.into());
        }
        panic!("Tab never reached a rail entry");
    };

    tab_to_ring();
    press("a".into());
    assert!(selected.borrow().is_empty(), "a letter must not activate");
    press(Key::Return.into());
    assert_eq!(*selected.borrow(), ["performance"]);

    press(Key::Tab.into());
    tab_to_ring();
    press(" ".into());
    assert_eq!(*selected.borrow(), ["performance", "appearance"]);
}

/// Exactly the selected section's tab component is instantiated, and each
/// tab is declared in its own file.
#[test]
fn settings_tabs_render_from_their_own_files() {
    let slugs: Vec<&str> = focusforge_gui::SettingsSection::ALL
        .iter()
        .map(|section| section.slug())
        .collect();
    assert_eq!(slugs, SETTINGS_TABS.map(|(slug, _)| slug));

    let app = app_at(1440, 900);
    app.global::<Shell>().set_settings_open(true);
    for (slug, shown) in SETTINGS_TABS {
        app.global::<Shell>().set_settings_section(slug.into());
        for (_, tab) in SETTINGS_TABS {
            let found = ElementQuery::from_root(&app)
                .match_descendants()
                .match_type_name(tab)
                .find_first()
                .is_some();
            assert_eq!(found, tab == shown, "{tab} under {slug}");
        }
    }

    let tabs = common::ui_dir().join("shell").join("settings_modal");
    for (file, component) in [
        ("performance_tab.slint", "FFPerformanceTab"),
        ("appearance_tab.slint", "FFAppearanceTab"),
        ("storage_tab.slint", "FFStorageTab"),
        ("input_map_tab.slint", "FFInputMapTab"),
        ("diagnostics_panel.slint", "FFDiagnosticsPanel"),
        ("about_tab.slint", "FFAboutTab"),
    ] {
        let code = common::strip_line_comments(&fs::read_to_string(tabs.join(file)).unwrap());
        assert!(
            code.contains(&format!("export component {component} ")),
            "{file} must declare {component}"
        );
    }
    let frame = common::strip_line_comments(
        &fs::read_to_string(tabs.parent().unwrap().join("settings_modal.slint")).unwrap(),
    );
    assert_eq!(
        frame.matches("component ").count(),
        1,
        "settings_modal.slint declares only FFSettingsModal"
    );
    assert!(frame.contains("export component FFSettingsModal "));
}

/// The frame is `FFModalPanel`'s panel: 700 x 520 and centred. The rail's
/// ground starts at the panel top and has no header rule across the panel;
/// the entries start 56 px down on a 34 px pitch.
#[test]
fn settings_frame_sits_on_the_modal_panel() {
    let frame = fs::read_to_string(common::ui_dir().join("shell/settings_modal.slint")).unwrap();
    assert!(
        !frame.contains("scroll-event("),
        "the scrim is FFModalPanel's"
    );
    assert!(
        !frame.contains("header-rule"),
        "the title sits in the rail; no rule crosses the panel"
    );

    for (width, height) in [(1440u32, 900u32), (1100, 700)] {
        let app = app_at(width, height);
        app.global::<Shell>().set_settings_open(true);
        let px = (width as f32 - 700.0) / 2.0;
        let py = (height as f32 - 520.0) / 2.0;

        assert_rect(&app, "FFModalPanel::panel", (px, py, 700.0, 520.0));
        assert_rect(&app, "FFSettingsModal::rail", (px, py, 200.0, 520.0));
        for (i, entry) in nav_rail_entries(&app).iter().enumerate() {
            let pos = entry.absolute_position();
            let size = entry.size();
            let got = (pos.x, pos.y, size.width, size.height);
            let expected = (px, py + 56.0 + 34.0 * i as f32, 200.0, 34.0);
            assert!(
                (got.0 - expected.0).abs() < EPS
                    && (got.1 - expected.1).abs() < EPS
                    && (got.2 - expected.2).abs() < EPS
                    && (got.3 - expected.3).abs() < EPS,
                "entry {i} at {width}x{height}: got {got:?}, expected {expected:?}"
            );
        }
    }
}

/// The `{ ... }` body of the first element declared as `id := ` in `code`.
fn element_block<'a>(code: &'a str, id: &str) -> &'a str {
    let start = code
        .find(&format!("{id} := "))
        .unwrap_or_else(|| panic!("no element `{id}` in the source"));
    let open = start + code[start..].find('{').expect("element without a body");
    let mut depth = 0;
    for (i, c) in code[open..].char_indices() {
        match c {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return &code[open..open + i];
                }
            }
            _ => {}
        }
    }
    panic!("unbalanced braces after `{id}`");
}

/// The title's height and inset, the close button's inset and the tabs'
/// content inset are each written once, as geometry tokens, and read from
/// there.
#[test]
fn settings_modal_reads_the_header_and_inset_tokens() {
    let sources = settings_slint_sources();
    let frame = &sources
        .iter()
        .find(|(path, _)| path.ends_with("shell/settings_modal.slint"))
        .expect("the modal frame source")
        .1;
    for literal in ["60px", "59px", "44px"] {
        assert!(
            !frame.contains(literal),
            "settings_modal.slint still writes {literal}"
        );
    }
    for token in [
        "settings-title-height",
        "settings-title-inset-x",
        "settings-rail-title-inset",
        "settings-close-inset",
        "settings-content-top",
    ] {
        assert!(
            frame.contains(&format!("ShellGeometry.{token}")),
            "settings_modal.slint must read ShellGeometry.{token}"
        );
    }

    for (path, code) in &sources {
        assert!(
            !code.contains("Theme.space-4 + Theme.space-1"),
            "{path} still spells a 20 px inset from theme spacing"
        );
        assert!(
            !code.contains("padding-right: Theme.space-6"),
            "{path} still spells the 24 px right inset from theme spacing"
        );
    }
    for (path, code) in sources
        .iter()
        .filter(|(p, _)| p.contains("settings_modal/"))
    {
        let mut sides = vec!["left", "right", "top"];
        if !path.ends_with("diagnostics_panel.slint") {
            sides.push("bottom");
        }
        for side in sides {
            assert!(
                code.contains(&format!("ShellGeometry.settings-content-inset-{side}")),
                "{path} must read the {side} content inset token"
            );
        }
        for line in code
            .lines()
            .filter(|l| l.trim_start().starts_with("padding-"))
        {
            assert!(
                !line.contains(" + ") && !line.contains("px"),
                "{path}: padding sized by an expression or a literal: {line}"
            );
        }
    }

    let list = ui_source("components/ff_manifest_list.slint");
    let value = element_block(&list, "value-text");
    assert!(
        !value.contains("width:") && !value.contains("overflow"),
        "the value text must size to its text: {value}"
    );
    assert!(element_block(&list, "name-text").contains("overflow: elide"));
}

/// Every section's content host sits right of the rail and under the close
/// button's row, and its first section starts at the content inset. Each of the
/// Input tab's blocks keeps the inset column.
#[test]
fn settings_tabs_keep_their_content_inset() {
    for (width, height) in [(1440u32, 900u32), (1100, 700)] {
        let px = (width as f32 - 700.0) / 2.0;
        let py = (height as f32 - 520.0) / 2.0;
        let expected = (px + 225.0, py + 46.0, 450.0);
        for (slug, _) in SETTINGS_TABS {
            let app = input_map_window(width, height, &AppController::new());
            app.global::<Shell>().set_settings_section(slug.into());

            assert_rect(
                &app,
                "FFSettingsModal::content",
                (px + 200.0, py + 30.0, 500.0, 490.0),
            );
            if slug == "input-map" {
                let tab = input_map_tab(&app);
                let groups =
                    by_position(tab.query_descendants().match_type_name("FFSettingsSection"));
                assert!(!groups.is_empty(), "input-map: no group section");
                for group in &groups {
                    let (x, w) = (group.absolute_position().x, group.size().width);
                    assert!(
                        (x - expected.0).abs() < EPS && (w - expected.2).abs() < EPS,
                        "input-map at {width}x{height}: group section at x {x}, width {w}, expected {expected:?}"
                    );
                }
            }
            let first = by_position(
                ElementQuery::from_root(&app)
                    .match_descendants()
                    .match_type_name("FFSettingsSection"),
            )
            .into_iter()
            .next()
            .unwrap_or_else(|| panic!("{slug}: no FFSettingsSection"));
            let (pos, size) = (first.absolute_position(), first.size());
            let got = (pos.x, pos.y, size.width);
            assert!(
                (got.0 - expected.0).abs() < EPS
                    && (got.1 - expected.1).abs() < EPS
                    && (got.2 - expected.2).abs() < EPS,
                "{slug} at {width}x{height}: first section {got:?}, expected {expected:?}"
            );
        }
    }
}

/// The text of every `FFSectionHeading` the window draws.
fn section_heading_labels(app: &AppWindow) -> Vec<String> {
    ElementQuery::from_root(app)
        .match_descendants()
        .match_type_name("FFSectionHeading")
        .find_all()
        .into_iter()
        .flat_map(|heading| {
            heading
                .query_descendants()
                .match_accessible_role(AccessibleRole::Text)
                .find_all()
        })
        .filter_map(|text| text.accessible_label())
        .map(|label| label.to_string())
        .collect()
}

/// Every group title of the six sections reads in sentence case. A title
/// such as "Cache" is one capital then lower case in both spellings of a
/// first-letter check, so the all-upper-case scan is what rejects it.
#[test]
fn settings_group_titles_are_sentence_case() {
    let sections: [(&str, &[&str]); 6] = [
        ("performance", &["Processing", "Memory limits"]),
        ("appearance", &["Image list", "Motion"]),
        ("storage", &["Locations", "Cache"]),
        // The tab draws only the blocks in view; the rest are the
        // controller's, checked below.
        ("input-map", &["Trackpad", "Shortcuts", "General"]),
        ("diagnostics", &["Diagnostics"]),
        ("about", &["FocusForge", "Updates", "Notice"]),
    ];
    let app = input_map_window(1440, 900, &AppController::new());
    for (slug, titles) in sections {
        app.global::<Shell>().set_settings_section(slug.into());
        let shown = section_heading_labels(&app);
        // A count beside a title is digits and has no case.
        for label in shown.iter().filter(|l| l.chars().any(char::is_alphabetic)) {
            assert_ne!(
                label,
                &label.to_uppercase(),
                "{slug}: group title {label:?} is all upper case"
            );
        }
        for title in titles {
            assert!(
                shown.iter().any(|label| label == title),
                "{slug}: no group title {title:?} among {shown:?}"
            );
        }
    }

    let groups: Vec<String> = AppController::new()
        .shortcut_areas()
        .into_iter()
        .map(|area| focusforge_gui::texts::english(&Text::new(area.heading)))
        .collect();
    assert_eq!(groups, ["General", "Stacking", "Editor", "Live"]);
    for group in &groups {
        assert_ne!(
            group,
            &group.to_uppercase(),
            "shortcut group {group:?} is all upper case"
        );
    }
}

/// The first letter is a capital and no word of two or more letters is all
/// capitals unless it is a format or device acronym.
fn assert_sentence_case(text: &str) {
    const ACRONYMS: [&str; 7] = ["TIFF", "PNG", "JPEG", "DNG", "RAW", "GRBL", "CCAPI"];
    let first = text.chars().find(|c| c.is_alphabetic());
    assert!(
        first.is_some_and(char::is_uppercase),
        "{text:?} does not start with a capital"
    );
    for word in text.split(|c: char| !c.is_alphabetic()) {
        let shouting = word.chars().count() >= 2 && word.chars().all(char::is_uppercase);
        assert!(
            !shouting || ACRONYMS.contains(&word),
            "{text:?}: {word:?} is all capitals"
        );
    }
}

/// Every heading the product writes from Rust reads in sentence case: the
/// cancelled and failed card stages, the stacking Settings section headings
/// and the function search group headings the open palette draws.
#[test]
fn drawn_headings_are_sentence_case() {
    use focusforge_gui::job::{FailedOperation, Phase, cancelled_stage, failure_copy};
    use focusforge_gui::settings_panel::RowKind;

    let phases = [
        Phase::Developing,
        Phase::Preparing,
        Phase::Aligning,
        Phase::Fusing,
        Phase::Writing,
    ];
    for phase in phases {
        assert_sentence_case(&english(&cancelled_stage(phase)));
        for operation in [
            FailedOperation::Setup,
            FailedOperation::Alignment,
            FailedOperation::Fusion,
            FailedOperation::Save,
        ] {
            assert_sentence_case(&english(&failure_copy(operation, phase, None, false).stage));
        }
    }
    assert_eq!(
        english(&cancelled_stage(Phase::Writing)),
        "Stopped while finishing"
    );

    let controller = common::searchable_editor_controller("drawn_headings_sentence_case");
    let headings: Vec<String> = controller
        .settings_panel()
        .rows
        .into_iter()
        .filter(|row| row.kind == RowKind::SectionHeading)
        .map(|row| english(&row.words.expect("a heading has words")))
        .collect();
    assert!(!headings.is_empty(), "the Settings tab draws its headings");
    for heading in &headings {
        assert_sentence_case(heading);
    }

    let rig = bar_rig(controller, 1440);
    open_search(&rig);
    let groups: Vec<String> = all(&rig.app, "FFFunctionSearch::palette")
        .iter()
        .flat_map(|palette| {
            palette
                .query_descendants()
                .match_type_name("FFSectionHeading")
                .find_all()
        })
        .flat_map(|heading| {
            heading
                .query_descendants()
                .match_accessible_role(AccessibleRole::Text)
                .find_all()
        })
        .filter_map(|text| text.accessible_label())
        .map(|label| label.to_string())
        // A count beside a title is digits, or empty when it is not shown.
        .filter(|label| label.chars().any(char::is_alphabetic))
        .collect();
    assert!(!groups.is_empty(), "the open palette draws a group heading");
    for group in &groups {
        assert_sentence_case(group);
    }
}

fn manifest_row_with(name: &str, value: &str, not_redacted: bool) -> focusforge_gui::FFManifestRow {
    focusforge_gui::FFManifestRow {
        name: name.into(),
        value: value.into(),
        not_redacted,
    }
}

/// A manifest row's value keeps its whole text and sits at the clip area's
/// right edge; the name takes the rest and never reaches under the value or
/// the scrollbar, however long it is.
#[test]
fn manifest_list_value_is_never_clipped() {
    let long_name = format!(
        "crashes/crash-2026-09-18T09-03-12-{}.dmp",
        "focusforge-gui-pid-48213".repeat(2)
    );
    assert!(long_name.chars().count() >= 70);
    let rows = vec![
        manifest_row_with("adapter.json", "1 KB", false),
        manifest_row_with("crashes/crash-a.dmp", "2.4 MB · private data", true),
        manifest_row_with("crashes/crash-b.dmp", "1023.9 MB · private data", true),
        manifest_row_with(&long_name, "2.4 MB · private data", true),
    ];
    let app = app_at(1440, 900);
    app.global::<Shell>().set_settings_open(true);
    app.global::<Shell>()
        .set_settings_section("diagnostics".into());
    app.global::<Shell>().set_diagnostics_rows(
        std::rc::Rc::new(slint::VecModel::from(vec![manifest_row("one.json")])).into(),
    );
    let one_row_list = manifest_list_rect(&app);

    app.global::<Shell>()
        .set_diagnostics_manifest_content_height(px_for_rows(rows.len()));
    app.global::<Shell>()
        .set_diagnostics_rows(std::rc::Rc::new(slint::VecModel::from(rows)).into());
    assert_eq!(manifest_list_rect(&app), one_row_list);

    let find = |id: &str| by_position(ElementQuery::from_root(&app).match_id(id));
    let names = find("FFManifestList::name-text");
    let values = find("FFManifestList::value-text");
    assert_eq!((names.len(), values.len()), (4, 4));
    let clip = rect(&app, "FFManifestList::clip-area");
    let scrollbar = rect(&app, "FFManifestList::scrollbar");

    let width = |i: usize| values[i].size().width;
    assert!(
        width(0) < 110.0 && 110.0 < width(1) && width(1) < width(2),
        "value widths must follow their text: {} < 110 < {} < {}",
        width(0),
        width(1),
        width(2)
    );
    assert!(
        (width(1) - width(3)).abs() < EPS,
        "the same text, the same width"
    );

    for (i, (name, value)) in names.iter().zip(&values).enumerate() {
        let (n, v) = (name.absolute_position(), value.absolute_position());
        let value_right = v.x + value.size().width;
        assert!(
            (n.x - clip.0).abs() < EPS,
            "row {i}: name starts at {}, clip at {}",
            n.x,
            clip.0
        );
        assert!(
            n.x + name.size().width <= v.x + EPS,
            "row {i}: name ends at {} past the value at {}",
            n.x + name.size().width,
            v.x
        );
        assert!(
            (value_right - (clip.0 + clip.2)).abs() < EPS,
            "row {i}: value ends at {value_right}, clip area at {}",
            clip.0 + clip.2
        );
        assert!(
            scrollbar.0 >= value_right,
            "row {i}: value ends at {value_right}, under the scrollbar at {}",
            scrollbar.0
        );
    }
}

/// Content height of `rows` manifest rows: 18 px each, 8 px apart.
fn px_for_rows(rows: usize) -> f32 {
    18.0 * rows as f32 + 8.0 * rows.saturating_sub(1) as f32
}

/// A window on the Input map section, its rows filled from `controller` the
/// way the running app fills them.
fn input_map_window(width: u32, height: u32, controller: &AppController) -> AppWindow {
    let app = app_at(width, height);
    focusforge_gui::bridge::push_input_map_view(&app, controller);
    app.global::<Shell>().set_settings_open(true);
    app.global::<Shell>()
        .set_settings_section("input-map".into());
    app
}

fn input_map_tab(app: &AppWindow) -> ElementHandle {
    ElementQuery::from_root(app)
        .match_descendants()
        .match_type_name("FFInputMapTab")
        .find_first()
        .expect("no FFInputMapTab element found")
}

/// The elements `query` matches, one per position (a component's root is
/// reported once per element merged into its item), top to bottom.
fn by_position(query: ElementQuery) -> Vec<ElementHandle> {
    let mut found: Vec<ElementHandle> = Vec::new();
    for handle in query.find_all() {
        if found
            .iter()
            .all(|seen| seen.absolute_position() != handle.absolute_position())
        {
            found.push(handle);
        }
    }
    found.sort_by(|a, b| a.absolute_position().y.total_cmp(&b.absolute_position().y));
    found
}

/// One line of the Input map tab as drawn: an area heading or a shortcut row
/// with the text of its key caps in order.
#[derive(Debug, Clone, PartialEq)]
enum MapLine {
    Heading(String),
    Row { label: String, caps: Vec<String> },
}

fn map_row(label: &str, caps: &[&str]) -> MapLine {
    MapLine::Row {
        label: label.into(),
        caps: common::drawn_caps(caps),
    }
}

/// The shortcut rows the tab draws, top to bottom.
fn shortcut_rows(tab: &ElementHandle) -> Vec<ElementHandle> {
    by_position(tab.query_descendants().match_type_name("FFShortcutRow"))
}

/// The lines visible in the tab's viewport, top to bottom, each with its y.
fn input_map_visible(tab: &ElementHandle) -> Vec<(f32, MapLine)> {
    let label = |e: &ElementHandle| e.accessible_label().unwrap().to_string();
    let (top, bottom) = (
        tab.absolute_position().y,
        tab.absolute_position().y + tab.size().height,
    );
    // A row cut by the viewport edge can lose key caps; the walk reads it
    // whole at another scroll step.
    let whole = |row: &&ElementHandle| {
        row.absolute_position().y >= top - EPS
            && row.absolute_position().y + row.size().height <= bottom + EPS
    };
    let mut lines: Vec<(f32, MapLine)> = shortcut_rows(tab)
        .iter()
        .filter(whole)
        .map(|row| {
            let mut caps = by_position(row.query_descendants().match_type_name("FFKeyCap"));
            caps.sort_by(|a, b| a.absolute_position().x.total_cmp(&b.absolute_position().x));
            let caps = caps
                .iter()
                .filter_map(|cap| {
                    cap.query_descendants()
                        .match_accessible_role(AccessibleRole::Text)
                        .find_first()
                })
                .map(|text| label(&text))
                .collect();
            (
                row.absolute_position().y,
                MapLine::Row {
                    label: label(row),
                    caps,
                },
            )
        })
        .collect();
    for heading in by_position(tab.query_descendants().match_type_name("FFSectionHeading")) {
        // A heading cut by the viewport's top edge can have its label wholly
        // clipped; the walk reads it at another scroll step.
        if let Some(text) = heading
            .query_descendants()
            .match_accessible_role(AccessibleRole::Text)
            .find_first()
        {
            lines.push((
                heading.absolute_position().y,
                MapLine::Heading(label(&text)),
            ));
        }
    }
    lines.sort_by(|a, b| a.0.total_cmp(&b.0));
    lines
}

/// Scrolls the Input map tab to the end of its table.
fn scroll_input_map_to_end(app: &AppWindow, tab: &ElementHandle) {
    let (pos, size) = (tab.absolute_position(), tab.size());
    app.window()
        .dispatch_event(slint::platform::WindowEvent::PointerScrolled {
            position: slint::LogicalPosition::new(
                pos.x + size.width / 2.0,
                pos.y + size.height / 2.0,
            ),
            delta_x: 0.0,
            delta_y: -10_000.0,
        });
}

/// Scrolls the tab to its top, calls `visit` there and after every scroll
/// by half its height until the view stops moving. A query skips elements
/// wholly clipped by the viewport, so a table taller than the tab is read
/// this way.
fn walk_input_map(app: &AppWindow, tab: &ElementHandle, mut visit: impl FnMut()) {
    let (pos, size) = (tab.absolute_position(), tab.size());
    let scroll = |delta_y: f32| {
        app.window()
            .dispatch_event(slint::platform::WindowEvent::PointerScrolled {
                position: slint::LogicalPosition::new(
                    pos.x + size.width / 2.0,
                    pos.y + size.height / 2.0,
                ),
                delta_x: 0.0,
                delta_y,
            });
    };
    scroll(10_000.0);
    let mut last = input_map_visible(tab);
    visit();
    loop {
        scroll(-size.height / 2.0);
        let now = input_map_visible(tab);
        if now == last {
            return;
        }
        visit();
        last = now;
    }
}

/// Every line of the tab, top to bottom, read with `walk_input_map`; a line
/// already read is skipped.
fn input_map_lines(app: &AppWindow, tab: &ElementHandle) -> Vec<MapLine> {
    let mut lines: Vec<MapLine> = Vec::new();
    walk_input_map(app, tab, || {
        for (_, line) in input_map_visible(tab) {
            if !lines.contains(&line) {
                lines.push(line);
            }
        }
    });
    lines
}

/// The lines the tab should draw for `controller`: each area's heading over
/// its rows.
fn expected_input_map_lines(app: &AppWindow, controller: &AppController) -> Vec<MapLine> {
    let mut lines = ["Trackpad", "Shortcuts"]
        .map(|heading| MapLine::Heading(heading.to_string()))
        .to_vec();
    for area in controller.shortcut_areas() {
        lines.push(MapLine::Heading(render(app, &Text::new(area.heading))));
        lines.extend(area.rows.into_iter().map(|row| MapLine::Row {
            label: render(app, &Text::new(row.label)),
            caps: row.chords.into_iter().flatten().collect(),
        }));
    }
    lines
}

/// With the section open, the tab shows the controller's area blocks in
/// order, heading over rows, label and key caps for each. Run on the shipped
/// table, on one whose `wheel` row moved block, and with the search
/// available, so a table written into the tab fails.
#[test]
fn input_map_tab_shows_grouped_rows() {
    let shipped = AppController::new();
    let headings: Vec<TextKey> = shipped.shortcut_areas().iter().map(|a| a.heading).collect();
    assert_eq!(
        headings,
        [
            TextKey::ShortcutAreaGeneral,
            TextKey::ShortcutAreaStacking,
            TextKey::ShortcutAreaEditor,
            TextKey::ShortcutAreaLive,
        ]
    );

    let mut changed = AppController::new();
    let mut table = focusforge_gui::input_map::InputTable::default();
    table.bindings[0].stacking = Some(focusforge_gui::input_map::Action::Undo);
    changed.install_input_table(table);
    let areas = changed.shortcut_areas();
    let stacking = areas
        .iter()
        .find(|a| a.heading == TextKey::ShortcutAreaStacking)
        .expect("Stacking");
    assert_eq!(
        stacking.rows[0].label,
        TextKey::ActionUndo,
        "the rebound row moves block"
    );

    let mut searchable = AppController::new();
    searchable.set_function_bar_capacity(1);

    for controller in [&shipped, &changed, &searchable] {
        let app = input_map_window(1440, 900, controller);
        let tab = input_map_tab(&app);
        let lines = input_map_lines(&app, &tab);
        assert!(!lines.contains(&MapLine::Heading("Bindings".into())));
        assert_eq!(lines, expected_input_map_lines(&app, controller));
    }
}

/// A window filled while the bar held every function shows no Search tools
/// row; raising the capacity and pushing the editor state adds it.
#[test]
fn input_map_tab_gains_the_search_row_when_the_search_appears() {
    let rig = bar_rig(AppController::new(), 1440);
    focusforge_gui::bridge::push_input_map_view(&rig.app, &rig.controller.lock().unwrap());
    rig.app.global::<Shell>().set_settings_open(true);
    rig.app
        .global::<Shell>()
        .set_settings_section("input-map".into());
    let lines = || input_map_lines(&rig.app, &input_map_tab(&rig.app));
    let before = lines();
    let search = map_row("Search tools", &["Ctrl", "K"]);
    assert!(!before.contains(&search));

    rig.controller.lock().unwrap().set_function_bar_capacity(1);
    rig.push();
    slint::platform::update_timers_and_animations();
    let after = lines();
    assert_eq!(
        after.len(),
        before.len() + 1,
        "the row follows the bridge push"
    );
    assert_eq!(
        after,
        expected_input_map_lines(&rig.app, &rig.controller.lock().unwrap())
    );
    assert!(after.contains(&search), "{after:?}");
}

/// Pressing and dragging the drawn Input map scrollbar scrolls the table to
/// its end, on the shipped table and on the taller one with the Search group;
/// after a wheel scroll a press on the thumb where it is drawn does not jump,
/// and a section switch and back opens the table at its top again.
#[test]
fn input_map_scrollbar_drag_scrolls_the_table() {
    use slint::LogicalPosition;
    use slint::platform::{PointerEventButton, WindowEvent};

    for search in [false, true] {
        let mut controller = AppController::new();
        if search {
            controller.set_function_bar_capacity(1);
        }
        let rig = bar_rig(controller, 1440);
        let app = &rig.app;
        focusforge_gui::bridge::push_input_map_view(app, &rig.controller.lock().unwrap());
        app.global::<Shell>().set_settings_open(true);
        app.global::<Shell>()
            .set_settings_section("input-map".into());
        let tab = input_map_tab(app);
        let (tab_pos, tab_size) = (tab.absolute_position(), tab.size());
        let wheel = |delta_y: f32| {
            app.window().dispatch_event(WindowEvent::PointerScrolled {
                position: LogicalPosition::new(
                    tab_pos.x + tab_size.width / 2.0,
                    tab_pos.y + tab_size.height / 2.0,
                ),
                delta_x: 0.0,
                delta_y,
            });
        };
        let gesture = |from: LogicalPosition, to: LogicalPosition| {
            let button = PointerEventButton::Left;
            for event in [
                WindowEvent::PointerMoved { position: from },
                WindowEvent::PointerPressed {
                    position: from,
                    button,
                },
                WindowEvent::PointerMoved { position: to },
                WindowEvent::PointerReleased {
                    position: to,
                    button,
                },
            ] {
                app.window().dispatch_event(event);
            }
        };
        let thumb_centre = || {
            let thumb = tab
                .query_descendants()
                .match_id("FFScrollbar::thumb")
                .find_first()
                .expect("the Input map scrollbar draws a thumb");
            let (pos, size) = (thumb.absolute_position(), thumb.size());
            LogicalPosition::new(pos.x + size.width / 2.0, pos.y + size.height / 2.0)
        };
        let visible = |tab: &ElementHandle| -> Vec<MapLine> {
            input_map_visible(tab).into_iter().map(|(_, l)| l).collect()
        };

        // The wheel's own end of the table: content height minus viewport.
        scroll_input_map_to_end(app, &tab);
        let end = -app.global::<Shell>().get_input_map_viewport_y();
        assert!(
            end > 0.0,
            "search {search}: the table is taller than the tab"
        );
        wheel(10_000.0);
        assert_eq!(app.global::<Shell>().get_input_map_viewport_y(), 0.0);

        let bar = tab
            .query_descendants()
            .match_id("FFScrollbar::track-area")
            .find_first()
            .expect("the Input map scrollbar");
        let (bar_pos, bar_size) = (bar.absolute_position(), bar.size());
        let from = thumb_centre();
        gesture(
            from,
            LogicalPosition::new(from.x, bar_pos.y + bar_size.height + 50.0),
        );
        let dragged = -app.global::<Shell>().get_input_map_viewport_y();
        assert!(
            (dragged - end).abs() < 0.01,
            "search {search}: a drag past the track's end stops at {end}, got {dragged}"
        );
        let lines = visible(&tab);
        assert!(
            lines.contains(&MapLine::Heading("Live".into())),
            "{lines:?}"
        );
        assert!(
            lines.contains(&map_row("Stop motion", &["F8"])),
            "{lines:?}"
        );

        wheel(10_000.0);
        wheel(-150.0);
        let scrolled = app.global::<Shell>().get_input_map_viewport_y();
        assert!(scrolled < 0.0, "the wheel scrolled the table");
        let at = thumb_centre();
        gesture(at, at);
        let pressed = app.global::<Shell>().get_input_map_viewport_y();
        assert!(
            (pressed - scrolled).abs() < 0.01,
            "a press on the thumb where the wheel left it must not jump: {scrolled} to {pressed}"
        );

        app.global::<Shell>()
            .invoke_settings_section_selected("about".into());
        app.global::<Shell>()
            .invoke_settings_section_selected("input-map".into());
        slint::platform::update_timers_and_animations();
        assert_eq!(app.global::<Shell>().get_input_map_viewport_y(), 0.0);
        let lines = visible(&input_map_tab(app));
        assert!(
            lines.contains(&MapLine::Heading("General".into())),
            "a section switch and back reads the top again: {lines:?}"
        );
    }
}

/// The status lines at the top of the tab, top to bottom: the provenance
/// line, then one per refusal.
fn input_map_status_lines(tab: &ElementHandle) -> Vec<String> {
    by_position(tab.query_descendants().match_type_name("FFStatusText"))
        .iter()
        .map(|line| line.accessible_label().unwrap_or_default().to_string())
        .collect()
}

/// Installs what `input_config::load` made of `config_dir` on `controller`
/// the way the running app does.
fn install_loaded(controller: &mut AppController, config_dir: &std::path::Path) {
    let loaded = focusforge_gui::input_config::load(config_dir);
    controller.install_input_table(loaded.table);
    controller.install_input_source(&loaded.provenance, &loaded.problems);
}

/// A controller never given a source shows the default line; one given a
/// settings file with a changed binding shows the count.
#[test]
fn input_map_tab_shows_where_the_bindings_come_from() {
    let fresh = AppController::new();
    let app = input_map_window(1440, 900, &fresh);
    assert_eq!(
        input_map_status_lines(&input_map_tab(&app)),
        ["Default shortcuts."]
    );

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("settings.toml");
    fs::write(
        &path,
        "[input]\n[[input.bindings]]\ntrigger = \"shift+wheel\"\nstacking = \"pan\"\n",
    )
    .unwrap();
    let mut controller = AppController::new();
    install_loaded(&mut controller, dir.path());
    let app = input_map_window(1440, 900, &controller);
    assert_eq!(
        input_map_status_lines(&input_map_tab(&app)),
        ["1 shortcut changed."]
    );

    let no_table = tempfile::tempdir().unwrap();
    fs::write(no_table.path().join("settings.toml"), "[recent]\n").unwrap();
    let mut controller = AppController::new();
    install_loaded(&mut controller, no_table.path());
    let app = input_map_window(1440, 900, &controller);
    assert_eq!(
        input_map_status_lines(&input_map_tab(&app)),
        ["Default shortcuts."],
        "a settings file without an [input] table supplies no bindings"
    );

    let unchanged = tempfile::tempdir().unwrap();
    fs::write(unchanged.path().join("settings.toml"), "[input]\n").unwrap();
    let mut controller = AppController::new();
    install_loaded(&mut controller, unchanged.path());
    let app = input_map_window(1440, 900, &controller);
    assert!(input_map_status_lines(&input_map_tab(&app)).is_empty());
}

/// A refused `[input]` table opens on the built-in rows with the built-in
/// line and one failure line per problem, as `load` words it.
#[test]
fn input_map_tab_names_a_refused_table() {
    let cases = [
        (
            "unknown trigger",
            "[input]\n[[input.bindings]]\ntrigger = \"banana-drag\"\nstacking = \"pan\"\n",
        ),
        (
            "duplicate trigger",
            "[input]\n[[input.bindings]]\ntrigger = \"wheel\"\nstacking = \"pan\"\n\
             [[input.bindings]]\ntrigger = \"wheel\"\nstacking = \"zoom-at-cursor\"\n",
        ),
        ("unparsable TOML", "[input\n"),
    ];
    let tab_source =
        fs::read_to_string(common::ui_dir().join("shell/settings_modal/input_map_tab.slint"))
            .unwrap();
    assert!(
        tab_source.contains("tone: \"failure\""),
        "the refusal lines draw in the failure tone"
    );

    for (label, body) in cases {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("settings.toml"), body).unwrap();
        let loaded = focusforge_gui::input_config::load(dir.path());
        assert!(!loaded.problems.is_empty(), "{label}: the table is refused");
        let mut expected = vec!["Default shortcuts.".to_string()];
        expected.extend(loaded.problems.iter().map(ToString::to_string));

        let mut controller = AppController::new();
        install_loaded(&mut controller, dir.path());
        let app = input_map_window(1440, 900, &controller);
        let tab = input_map_tab(&app);
        assert_eq!(input_map_status_lines(&tab), expected, "{label}");

        assert_eq!(
            input_map_lines(&app, &tab),
            expected_input_map_lines(&app, &AppController::new()),
            "{label}: built-in rows, grouped"
        );
    }
}

/// A 1 px rule sits at the foot of every row the tab shows with it scrolled
/// to its end, the last one included.
#[test]
fn input_map_table_draws_a_rule_under_every_row() {
    let controller = AppController::new();
    let app = input_map_window(1440, 900, &controller);
    let tab = input_map_tab(&app);
    scroll_input_map_to_end(&app, &tab);
    let rows = shortcut_rows(&tab);
    let rules = by_position(tab.query_descendants().match_type_name("FFDivider"));
    assert_eq!(rules.len(), rows.len(), "one rule per row");

    for (i, (row, rule)) in rows.iter().zip(&rules).enumerate() {
        let (top, below) = (
            row.absolute_position().y,
            row.absolute_position().y + row.size().height,
        );
        let y = rule.absolute_position().y;
        assert!(
            y >= top && (y + 1.0 - below).abs() < EPS,
            "row {i}: rule at {y} is not at the row's foot {below}"
        );
        assert_eq!(rule.size().height, 1.0, "row {i}: the rule is 1 px tall");
    }
}

/// Every shortcut row stays inside the settings content area horizontally,
/// and above its bottom edge, at every scroll position down to the end.
#[test]
fn input_map_rows_stay_inside_the_content_area() {
    let controller = AppController::new();
    for (width, height) in [(1440u32, 900u32), (1100, 700)] {
        let app = input_map_window(width, height, &controller);
        let (cx, cy, cw, ch) = rect(&app, "FFSettingsModal::content");
        let tab = input_map_tab(&app);
        let mut seen: Vec<String> = Vec::new();
        walk_input_map(&app, &tab, || {
            for row in shortcut_rows(&tab) {
                let label = row.accessible_label().unwrap().to_string();
                let (pos, size) = (row.absolute_position(), row.size());
                assert!(
                    pos.x >= cx - EPS && pos.x + size.width <= cx + cw + EPS,
                    "row {label} at {width}x{height}: {pos:?} {size:?} leaves the content {:?}",
                    (cx, cy, cw, ch)
                );
                if !seen.contains(&label) {
                    seen.push(label);
                }
            }
        });
        // The walk ends scrolled to the end: the last rows sit above the
        // content's bottom edge.
        let rows = shortcut_rows(&tab);
        assert!(!rows.is_empty());
        for row in rows {
            let (pos, size) = (row.absolute_position(), row.size());
            assert!(
                pos.y + size.height <= cy + ch + EPS,
                "at the end, {width}x{height}: row {pos:?} {size:?} leaves the content {:?}",
                (cx, cy, cw, ch)
            );
        }
        let rows: usize = controller
            .shortcut_areas()
            .iter()
            .map(|a| a.rows.len())
            .sum();
        assert_eq!(seen.len(), rows, "every row was reached");
    }
}

/// A failure raised under the Projects overview shows no toast and stays
/// unread, and the toast it leaves closed never blocks a click on the card
/// underneath it.
#[test]
fn a_suppressed_toast_never_blocks_a_card_click() {
    let mut controller = common::controller_with_frames("shell_projects_failure", 3);
    controller.toggle_projects_overlay();
    assert!(controller.start_fuse());
    let refused = controller
        .add_frames(&[common::fixture_frame("mantis-64", 0)])
        .expect_err("a running job refuses an add");
    assert!(
        matches!(refused, focusforge_gui::entry::ImportRefused::JobRunning),
        "{refused:?}"
    );
    common::wait_for_settle(&mut controller, std::time::Duration::from_secs(60));
    let controller: SharedController = std::sync::Arc::new(std::sync::Mutex::new(controller));
    let app = app_at(1440, 900);
    let slot = std::rc::Rc::new(std::cell::RefCell::new(None));
    let _installed = focusforge_gui::bridge::install(
        &app,
        controller.clone(),
        common::empty_canvas(),
        slot.clone(),
    );
    focusforge_gui::bridge::push_toast(&app, &controller, &slot);
    assert!(
        !app.global::<Shell>().get_toast_open(),
        "Projects shows no toast"
    );
    assert_eq!(controller.lock().unwrap().unread_notifications(), 1);

    app.global::<Shell>().set_projects_overlay_open(true);
    let card = focusforge_gui::ProjectCardView {
        kind: "open".into(),
        opened: true,
        current: false,
        unsaved: false,
        fusing: false,
        fusing_fraction: 0.0,
        project_name: "demo".into(),
        meta_text: "".into(),
        headline: "".into(),
        stage: "".into(),
        reason: "".into(),
        badge_text: "".into(),
        badge_unsure: false,
        time_span: "".into(),
        action_label: "".into(),
        has_picture: false,
        picture: slint::Image::default(),
        x: 0.0,
        y: 0.0,
    };
    app.global::<Shell>()
        .set_project_cards(std::rc::Rc::new(slint::VecModel::from(vec![card])).into());
    app.global::<Shell>().set_gallery_content_height(300.0);
    let recorded = std::rc::Rc::new(std::cell::RefCell::new(None));
    app.global::<Shell>().on_projects_card_clicked({
        let recorded = recorded.clone();
        move |i| *recorded.borrow_mut() = Some(i)
    });
    let position = slint::LogicalPosition::new(400.0, 170.0);
    app.window()
        .dispatch_event(slint::platform::WindowEvent::PointerPressed {
            position,
            button: slint::platform::PointerEventButton::Left,
        });
    app.window()
        .dispatch_event(slint::platform::WindowEvent::PointerReleased {
            position,
            button: slint::platform::PointerEventButton::Left,
        });
    assert_eq!(
        *recorded.borrow(),
        Some(0),
        "a point inside the closed toast's rect that is also inside the first \
         card must still reach the card"
    );
}

/// The four-square Projects-overlay button sits at the strip's far left and
/// the tabs start after it -- `ShellGeometry.projects-button-slot` wired to
/// `tabs-region`'s `x`, not merely declared and left unused: the button spans
/// x 0..44 over the strip box band, the first tab starts at x 44.
#[test]
fn tab_strip_reserves_the_projects_button_slot() {
    let app = app_at(1440, 900);

    let (x, _, _, _) = rect(&app, "FFTabStrip::tabs-region");
    assert_eq!(
        x, 44.0,
        "tabs-region must start at ShellGeometry.projects-button-slot (44px), not flush at x=0"
    );
    // The projects button is a 44 x 31 strip box at x 0, on the tabs' top edge.
    assert_rect(&app, "FFTabStrip::projects-button", (0.0, 5.0, 44.0, 31.0));
}

/// The tab strip and the icon bar under it are one column: the bar starts
/// on the strip boxes' bottom edge, the first tab's left frame sits on the
/// bar's 1 px right rule so the line runs unbroken from the tab into the
/// bar, and the projects button is centred on the bell and Settings glyphs.
#[test]
fn tab_strip_lines_up_with_the_icon_bar() {
    for (width, height) in [(1440, 900), (1200, 760)] {
        let app = app_at(width, height);
        let (bar_x, bar_y, bar_w, _) = rect(&app, "AppWindow::icon-bar");
        let (button_x, button_y, button_w, button_h) = rect(&app, "FFTabStrip::projects-button");
        let (tabs_x, ..) = rect(&app, "FFTabStrip::tabs-region");
        let (bell_x, _, bell_w, _) = rect(&app, "FFIconBar::bell");
        let (gear_x, _, gear_w, _) = rect(&app, "FFIconBar::settings");

        assert_eq!(
            bar_y,
            button_y + button_h,
            "the icon bar must start on the strip boxes' bottom edge at {width}x{height}"
        );
        assert_eq!(
            tabs_x,
            bar_x + bar_w - 1.0,
            "the first tab's left frame must sit on the icon bar's right rule at {width}x{height}"
        );
        let button_centre = button_x + button_w / 2.0;
        assert_eq!(
            button_centre,
            bell_x + bell_w / 2.0,
            "bell at {width}x{height}"
        );
        assert_eq!(
            button_centre,
            gear_x + gear_w / 2.0,
            "Settings at {width}x{height}"
        );
    }
}

/// The tab strip's scroll arrows must actually be wired to the
/// controller's flags, not merely lit over a strip with no overflow. Both
/// arrows show exactly while the strip overflows, and each greys out
/// (disabled) at its end of the list.
#[test]
fn scroll_arrows_are_bound_to_the_overflow_flags() {
    let tab_strip_slint =
        fs::read_to_string(common::ui_dir().join("shell").join("tab_strip.slint")).unwrap();
    let code = common::strip_line_comments(&tab_strip_slint);

    for (arrow, flag) in [
        ("left-arrow", "can-scroll-left"),
        ("right-arrow", "can-scroll-right"),
    ] {
        let start = code
            .find(&format!("{arrow} := FFTabStripIconButton {{"))
            .unwrap_or_else(|| panic!("tab_strip.slint must declare {arrow}"));
        let body = &code[start..start + 400.min(code.len() - start)];
        assert!(
            body.contains("visible: root.tabs-overflow;")
                && body.contains(&format!("enabled: root.{flag};")),
            "{arrow} must bind visible to root.tabs-overflow and enabled to root.{flag}: {body}"
        );
    }
}

/// Only the selected tab draws a box: its `active-box` is the tab's 246 x 31
/// at strip y 5, every other tab's has no height, and the strip binds no
/// accent colour. The first tab is unsaved and shows the "Unsaved" pill; the
/// third is running and shows its run mark in the pill's slot instead.
#[test]
fn only_the_active_tab_draws_a_box() {
    let app = app_at(1440, 900);
    let tab = |title: &str, selected: bool, unsaved: bool, run_mark: &str| {
        focusforge_gui::ProjectTabView {
            title: title.into(),
            unsaved,
            selected,
            run_mark_icon: run_mark.into(),
            leading_icon: "".into(),
            badge: "".into(),
            badge_live: false,
        }
    };
    let tabs = vec![
        tab("first", false, true, ""),
        tab("second", true, false, ""),
        tab("third", false, true, "play"),
    ];
    app.global::<Shell>()
        .set_project_tabs(std::rc::Rc::new(slint::VecModel::from(tabs)).into());

    let instances = all(&app, "FFTabStrip::tab-instance");
    assert_eq!(instances.len(), 3);
    let tab_element = |index: usize| {
        instances
            .iter()
            .find(|el| el.accessible_label().as_deref() == Some(&format!("tab-{index}")))
            .unwrap_or_else(|| panic!("no tab {index}"))
    };
    let descendants = |index: usize, id: &str| {
        tab_element(index)
            .query_descendants()
            .match_id(id)
            .find_all()
    };
    let unsaved_pills = |index: usize| {
        tab_element(index)
            .query_descendants()
            .match_predicate(|el| el.accessible_label().as_deref() == Some("Unsaved"))
            .find_all()
            .len()
    };

    for (index, height) in [(0, 0.0), (1, 31.0), (2, 0.0)] {
        let boxes = descendants(index, "FFStripBox::active-box");
        assert_eq!(boxes.len(), 1, "tab {index}");
        let size = boxes[0].size();
        assert_eq!(
            (size.width, size.height),
            (246.0, height),
            "tab {index}: active box"
        );
        assert_eq!(tab_element(index).absolute_position().y, 5.0, "tab {index}");
    }
    // The close glyph is the one image every tab has; the run mark is a second.
    let images = |index: usize| {
        tab_element(index)
            .query_descendants()
            .match_type_name("Image")
            .find_all()
            .len()
    };
    assert_eq!(unsaved_pills(0), 1, "the unsaved tab shows the pill");
    assert_eq!(images(0), images(1), "the unsaved tab has no run mark");
    assert_eq!(unsaved_pills(1), 0);
    assert_eq!(
        unsaved_pills(2),
        0,
        "a running tab shows its run mark, no pill"
    );
    assert_eq!(
        images(2),
        images(0) + 1,
        "a running tab shows its run mark beside the close glyph"
    );
    assert!(
        label_count(&app, "UNSAVED") == 0,
        "the pill is sentence case"
    );

    let strip = fs::read_to_string(common::ui_dir().join("shell").join("tab_strip.slint")).unwrap();
    assert!(
        !common::strip_line_comments(&strip).contains("accent-default"),
        "tab_strip.slint must bind no accent colour"
    );
}

/// How many elements carry `text` as their accessible label.
fn label_count(app: &AppWindow, text: &str) -> usize {
    ElementHandle::find_by_accessible_label(app, text).count()
}

/// The images panel header, the zoom cluster and the tab strip's window
/// controls all draw their glyph buttons from one shared primitive, at the
/// size and padding each call site sets -- not a copy declared locally.
#[test]
fn icon_button_is_a_shared_primitive() {
    let primitive = fs::read_to_string(
        common::ui_dir()
            .join("components")
            .join("ff_icon_button.slint"),
    )
    .unwrap();
    let primitive_code = common::strip_line_comments(&primitive);
    assert_eq!(
        primitive_code.matches("export component").count(),
        1,
        "ff_icon_button.slint must export exactly one component"
    );
    assert!(primitive_code.contains("export component FFIconButton"));
    for shell_import in ["shell/", "\"../shell"] {
        assert!(
            !primitive_code.contains(shell_import),
            "a primitive must import no shell file"
        );
    }

    for (region_path, needle) in [
        (
            common::ui_dir()
                .join("shell")
                .join("dock")
                .join("images_panel.slint"),
            "component FFImagesHeaderButton",
        ),
        (
            common::ui_dir()
                .join("shell")
                .join("bottom_bar")
                .join("zoom_cluster.slint"),
            "component FFZoomIconButton",
        ),
        (
            common::ui_dir().join("shell").join("tab_strip.slint"),
            "component WindowGlyphButton",
        ),
    ] {
        let region_code = common::strip_line_comments(&fs::read_to_string(&region_path).unwrap());
        assert!(
            !region_code.contains(needle),
            "{}: must declare no glyph-button component of its own",
            region_path.display()
        );
    }

    for (width, height) in [(1440, 900), (1200, 760)] {
        let app = app_at(width, height);
        app.global::<Shell>().set_project_loaded(true);
        for (id, size) in [
            ("FFZoomCluster::zoom-out", (24.0, 24.0)),
            ("FFImagesPanel::add-button", (24.0, 24.0)),
            ("FFTabStrip::window-close", (36.0, 31.0)),
        ] {
            let (_, _, w, h) = rect(&app, id);
            assert_eq!(
                (w, h),
                size,
                "{id}: must render {size:?} at window width {width}"
            );
        }
    }
}

/// `FFTab`'s title/unsaved/close row must be anchored to the tab's full
/// bounds -- as a child of a plain `Rectangle` rather than a layout-managed
/// parent, an un-anchored `HorizontalLayout` sizes to its own content's
/// natural height, which is why its `vertical-alignment: center` texts
/// would otherwise read top-aligned instead of centered in the tab's
/// full 30px height.
#[test]
fn tab_content_row_fills_the_tabs_full_bounds() {
    let tab_strip_slint =
        fs::read_to_string(common::ui_dir().join("shell").join("tab_strip.slint")).unwrap();
    let code = common::strip_line_comments(&tab_strip_slint);

    let layout_start = code
        .find("HorizontalLayout {")
        .expect("FFTab must declare its content HorizontalLayout");
    let body = &code[layout_start..layout_start + 300.min(code.len() - layout_start)];

    for needle in ["x: 0px;", "y: 0px;", "width: 100%;", "height: 100%;"] {
        assert!(
            body.contains(needle),
            "FFTab's content HorizontalLayout must anchor to the tab's full bounds \
             ({needle} missing): {body}"
        );
    }
}

/// The tabs, "+" and the visible scroll arrows share one top edge and one
/// height -- measured on the live element tree, not on source text.
#[test]
fn strip_boxes_share_top_edge_and_height() {
    let app = app_at(1440, 900);

    let (_, plus_y, plus_w, plus_h) = rect(&app, "FFTabStrip::plus-button");
    let (_, button_y, _, button_h) = rect(&app, "FFTabStrip::projects-button");
    assert_eq!((plus_y, plus_h), (button_y, button_h));
    assert_eq!((plus_y, plus_w, plus_h), (5.0, 36.0, 31.0));
}

/// The window glyphs share the strip boxes' vertical band, so their glyphs
/// centre on the tab titles' and "+"'s line, and sit 108 / 72 / 36 px from
/// the right edge (36 px boxes at a 36 px pitch) -- right-anchored, so the
/// inset survives a resize.
#[test]
fn window_glyphs_share_the_strip_box_band() {
    for (width, height) in [(1440, 900), (1200, 760)] {
        let app = app_at(width, height);
        let (_, plus_y, _, plus_h) = rect(&app, "FFTabStrip::plus-button");
        let right = width as f32;
        for (i, id) in [
            "FFTabStrip::window-minimize",
            "FFTabStrip::window-maximize",
            "FFTabStrip::window-close",
        ]
        .into_iter()
        .enumerate()
        {
            let (x, y, w, h) = rect(&app, id);
            assert_eq!(
                (y, h),
                (plus_y, plus_h),
                "{id} must share the strip boxes' band"
            );
            assert_eq!(w, 36.0, "{id}");
            assert_eq!(
                x,
                right - 108.0 + i as f32 * 36.0,
                "{id} at window width {width}"
            );
        }
    }
}

/// The drop caption is one short line wherever dropping works, and says so
/// where it does not.
#[test]
fn drop_caption_follows_drop_unavailable() {
    let app = app_at(1440, 900);
    let caption = "FFEmptyState::drop-caption";
    assert_eq!(label(&app, caption), "Drop a folder or stack");
    app.global::<Shell>().set_drop_unavailable(true);
    assert_eq!(
        label(&app, caption),
        "Drag and drop doesn't work here. Use Open."
    );
    app.global::<Shell>().set_drop_unavailable(false);
    assert_eq!(label(&app, caption), "Drop a folder or stack");
}

/// The empty state: the wordmark above one raised 520-wide card, centred
/// on the canvas column, holding the title, the copy,
/// the `Open…` button (168 x 34) and the drop caption, in that
/// order and all inside the card's 32 px inset.
#[test]
fn empty_state_is_a_card_under_the_wordmark() {
    let app = app_at(1440, 900);

    let card = rect(&app, "FFEmptyState::empty-card");
    assert_eq!((card.0, card.2), (332.0, 520.0), "card x/width: {card:?}");
    let wordmark = rect(&app, "FFEmptyState::wordmark");
    assert_eq!(
        (wordmark.0, wordmark.2),
        (448.0, 288.0),
        "wordmark: {wordmark:?}"
    );
    assert!(
        wordmark.1 + wordmark.3 < card.1,
        "the wordmark sits above the card"
    );

    assert_eq!(label(&app, "FFEmptyState::empty-title"), "No project open");
    assert_eq!(
        label(&app, "FFEmptyState::empty-body"),
        "Open the frames of a stack, or drop a folder."
    );
    assert_eq!(label(&app, "FFEmptyState::open"), "Open…");
    assert_eq!(
        label(&app, "FFEmptyState::drop-caption"),
        "Drop a folder or stack"
    );

    let button = rect(&app, "FFEmptyState::open");
    assert_eq!(
        (button.2, button.3),
        (168.0, 28.0),
        "button size: {button:?}"
    );

    let mut previous_bottom = card.1;
    for id in [
        "FFEmptyState::empty-title",
        "FFEmptyState::empty-body",
        "FFEmptyState::open",
        "FFEmptyState::drop-caption",
    ] {
        let (x, y, w, h) = rect(&app, id);
        assert_eq!(x, card.0 + 32.0, "{id}: 32 px left inset");
        assert!(
            x + w <= card.0 + card.2 - 32.0 + EPS,
            "{id}: inside the right inset"
        );
        assert!(y >= previous_bottom, "{id}: below its predecessor");
        previous_bottom = y + h;
    }
    assert!(
        previous_bottom <= card.1 + card.3 - 32.0 + EPS,
        "the caption ends inside the card's bottom inset"
    );
}

/// The empty state offers one `Open…` button, no folder button, and pressing
/// it raises `open-requested` once, at both window sizes.
#[test]
fn empty_state_open_button_raises_the_open_request() {
    for (width, height) in [(1440, 900), (1200, 760)] {
        let app = app_at(width, height);
        assert_eq!(label(&app, "FFEmptyState::open"), "Open…");
        assert!(
            ElementQuery::from_root(&app)
                .match_id("FFEmptyState::open-folder")
                .find_first()
                .is_none(),
            "{width}x{height}: no folder button"
        );
        let card = rect(&app, "FFEmptyState::empty-card");
        let button = rect(&app, "FFEmptyState::open");
        let caption = rect(&app, "FFEmptyState::drop-caption");
        assert_eq!(button.0, card.0 + 32.0, "{width}x{height}: 32 px inset");
        assert!(caption.1 >= button.1 + button.3, "caption below the button");

        let requested = std::rc::Rc::new(std::cell::Cell::new(0));
        app.global::<Shell>().on_open_requested({
            let requested = requested.clone();
            move || requested.set(requested.get() + 1)
        });
        ElementQuery::from_root(&app)
            .match_id("FFEmptyState::open")
            .find_first()
            .expect("the open button")
            .mock_single_click(slint::platform::PointerEventButton::Left);
        assert_eq!(requested.get(), 1, "{width}x{height}: one request");
    }
}

/// A checkpoint history of `rows` same-day rows, as the controller pushes it.
fn set_checkpoint_history(app: &AppWindow, rows: usize) {
    let row_height = common::geometry_px("checkpoint-row-height");
    let views: Vec<_> = (0..rows)
        .map(|i| focusforge_gui::CheckpointEntryView {
            kind: "row".into(),
            algorithm: "Pyramid".into(),
            time_text: "10:00".into(),
            top: row_height * i as f32,
            ..Default::default()
        })
        .collect();
    let shell = app.global::<Shell>();
    shell.set_checkpoint_rows(std::rc::Rc::new(slint::VecModel::from(views)).into());
    shell.set_checkpoint_content_height(row_height * rows as f32);
    shell.set_checkpoint_count(rows as i32);
}

/// A click on the Checkpoints heading asks to fold; folded, the list's fold
/// shrinks to nothing, the pills stay at the dock's bottom, the heading drops
/// by the list's height and reads as collapsed.
#[test]
fn checkpoint_heading_folds_the_list() {
    let app = app_at(1440, 900);
    let shell = app.global::<Shell>();
    shell.set_show_empty_state(false);
    shell.set_project_loaded(true);
    set_checkpoint_history(&app, 2);
    let toggles = std::rc::Rc::new(std::cell::Cell::new(0));
    let count = toggles.clone();
    shell.on_checkpoints_fold_toggled(move || count.set(count.get() + 1));
    let heading = || {
        ElementHandle::find_by_accessible_label(&app, "Checkpoints")
            .find(|e| e.accessible_role() == Some(AccessibleRole::Button))
            .expect("the Checkpoints heading is a button")
    };
    let pill_y = || {
        one(&app, "FFCheckpointPanel::save-checkpoint")
            .absolute_position()
            .y
    };
    let fold = || one(&app, "FFCheckpointPanel::fold").size().height;
    let heading_y = || heading().absolute_position().y;

    let (open_y, open_heading, open_fold) = (pill_y(), heading_y(), fold());
    assert_eq!(
        open_fold,
        2.0 * common::geometry_px("checkpoint-row-height")
    );
    assert_eq!(heading().accessible_expanded(), Some(true));
    heading().mock_single_click(slint::platform::PointerEventButton::Left);
    assert_eq!(toggles.get(), 1, "a click asks to fold");

    shell.set_checkpoints_folded(true);
    common::settle_slide();
    assert_eq!(fold(), 0.0, "folded: no list");
    assert_eq!(pill_y(), open_y, "folded: the pills stay");
    assert_eq!(
        heading_y(),
        open_heading + open_fold,
        "folded: the heading drops"
    );
    assert_eq!(heading().accessible_expanded(), Some(false));

    shell.set_checkpoints_folded(false);
    common::settle_slide();
    assert_eq!(fold(), open_fold, "open again");
    assert_eq!(heading_y(), open_heading);
}

/// The dock without a project: mode switch, tab row, `No project open.`
/// under the tab row, the Checkpoints header at 0 with the empty line, and
/// two disabled pills at `H - 84`.
#[test]
fn dock_without_a_project_says_so() {
    for (width, height) in [(1440u32, 900u32), (1200, 760)] {
        let case = format!("{width}x{height}");
        let app = app_at(width, height);

        assert_eq!(
            label(&app, "FFCheckpointPanel::empty-note"),
            "None yet — fuse a stack"
        );
        let pill_y = height as f32 - 84.0;
        for (id, text) in [
            ("FFCheckpointPanel::save-checkpoint", "Save checkpoint"),
            ("FFCheckpointPanel::checkpoint-export", "Export image"),
        ] {
            assert_eq!(label(&app, id), text, "{case}");
            let handle = one(&app, id);
            assert_eq!(handle.accessible_enabled(), Some(false), "{case}: {id}");
            assert_eq!(handle.absolute_position().y, pill_y, "{case}: {id} y");
            assert_eq!(handle.size().height, common::geometry_px("button-height"));
        }
        assert_eq!(label(&app, "FFDock::no-project-note"), "No project open.");
        let tabs = rect(&app, "FFDock::dock-tabs");
        let note = rect(&app, "FFDock::no-project-note");
        assert!(
            note.1 >= tabs.1 + tabs.3,
            "{case}: the note sits under the tab row"
        );
        let count = ElementHandle::find_by_accessible_label(&app, "0")
            .filter(|e| {
                ElementQuery::from_root(&app)
                    .match_id("FFDock::checkpoint-panel")
                    .find_first()
                    .is_some_and(|panel| {
                        let (p, q) = (panel.absolute_position(), e.absolute_position());
                        q.y >= p.y && q.y < p.y + common::geometry_px("checkpoint-heading-height")
                    })
            })
            .count();
        assert!(count >= 1, "{case}: the Checkpoints header reads 0");
        assert!(
            ElementQuery::from_root(&app)
                .match_id("FFDock::dock-tabs")
                .find_first()
                .is_some(),
            "{case}: the tab row shows without a project"
        );

        app.global::<Shell>().set_project_loaded(true);
        assert!(
            ElementQuery::from_root(&app)
                .match_id("FFDock::no-project-note")
                .find_first()
                .is_none(),
            "{case}: a loaded project hides the note"
        );
    }
}

/// Mode switch, tab row, content, rule, Checkpoints header, list and action
/// row follow each other top to bottom at the token positions, in both modes,
/// at both window sizes, with two and ten checkpoints.
#[test]
fn dock_orders_mode_switch_tabs_content_checkpoints() {
    let g = common::geometry_px;
    for (width, height) in [(1440u32, 900u32), (1200, 760)] {
        for mode in ["stacking", "editor"] {
            for rows in [2usize, 10] {
                let case = format!("{width}x{height} {mode} {rows} checkpoints");
                let app = app_at(width, height);
                app.global::<Shell>().set_show_empty_state(false);
                app.global::<Shell>().set_project_loaded(true);
                app.global::<Shell>().set_mode(mode.into());
                set_checkpoint_history(&app, rows);

                let dock = rect(&app, "FFDock::root");
                assert_eq!(dock.0, width as f32 - g("dock-width"), "{case}: dock x");
                assert_eq!(dock.1, g("strip-height"), "{case}: dock y");
                assert_eq!(
                    dock.3,
                    height as f32 - g("strip-height") - g("bottom-bar-height"),
                    "{case}: dock height"
                );

                // Mode switch: 276 x 34, 13 in from the dock's left edge.
                let switch = rect(&app, "FFDock::mode-switch");
                assert_eq!(
                    switch,
                    (
                        dock.0 + g("dock-divider-width") + g("dock-content-inset"),
                        dock.1 + g("dock-top-inset"),
                        276.0,
                        g("mode-switch-height")
                    ),
                    "{case}: mode switch"
                );
                // Tab row: full width inside the divider, 8 under the switch.
                let tabs = rect(&app, "FFDock::dock-tabs");
                assert_eq!(
                    tabs,
                    (
                        dock.0 + g("dock-divider-width"),
                        switch.1 + switch.3 + 8.0,
                        dock.2 - g("dock-divider-width"),
                        34.0
                    ),
                    "{case}: tab row"
                );
                let content_top = tabs.1 + tabs.3;
                assert_eq!(content_top, 122.0, "{case}: content starts at y 122");
                let content = rect(&app, "FFDock::images-appear");
                assert_eq!(content.1, content_top, "{case}: content top");

                // Checkpoints block, bottom-anchored.
                const LIST_ROWS: usize = 4;
                let list_height = rows.min(LIST_ROWS) as f32 * g("checkpoint-row-height");
                let rule = rect(&app, "FFCheckpointPanel::rule");
                assert_eq!(
                    rule.1,
                    height as f32 - 131.0 - list_height,
                    "{case}: rule y"
                );
                assert_eq!(rule.0, dock.0, "{case}: rule x");
                assert_eq!(rule.2, dock.2, "{case}: rule spans the dock");
                assert_eq!(
                    content.1 + content.3,
                    rule.1,
                    "{case}: content ends at the rule"
                );
                if (width, height) == (1200, 760) && rows == 10 {
                    assert_eq!(content.3, 307.0, "{case}: content keeps 307 px");
                }
                let list = rect(&app, "FFCheckpointPanel::list-wrap");
                assert_eq!(
                    list,
                    (
                        dock.0 + g("dock-divider-width") + g("dock-band-inset"),
                        rule.1 + 1.0 + g("checkpoint-heading-height"),
                        g("checkpoint-list-width"),
                        list_height
                    ),
                    "{case}: list"
                );
                let heading = ElementQuery::from_root(&app)
                    .match_id("FFDock::checkpoint-panel")
                    .find_first()
                    .expect("the checkpoint panel")
                    .query_descendants()
                    .match_type_name("FFSectionHeading")
                    .find_all()
                    .into_iter()
                    .map(|h| h.absolute_position().y)
                    .fold(f32::MAX, f32::min);
                assert!(
                    heading > rule.1 && heading < list.1,
                    "{case}: the header sits between the rule and the list"
                );

                // Action row: two 28 px pills, 8 apart, spanning the switch.
                let save = rect(&app, "FFCheckpointPanel::save-checkpoint");
                let export = rect(&app, "FFCheckpointPanel::checkpoint-export");
                let action_y = height as f32 - 84.0;
                assert_eq!((save.1, save.3), (action_y, 28.0), "{case}: Save row");
                assert_eq!((export.1, export.3), (action_y, 28.0), "{case}: Export row");
                assert_eq!(save.0, switch.0, "{case}: Save starts at the switch");
                assert_eq!(export.0 - (save.0 + save.2), 8.0, "{case}: pills 8 apart");
                assert_eq!(
                    export.0 + export.2,
                    switch.0 + switch.2,
                    "{case}: Export ends at the switch"
                );

                // No overlap, top to bottom.
                assert!(switch.1 + switch.3 <= tabs.1, "{case}: switch above tabs");
                assert!(rule.1 + 1.0 <= list.1, "{case}: rule above the list");
                assert!(list.1 + list.3 <= save.1, "{case}: list above the pills");
                assert!(
                    save.1 + save.3 <= dock.1 + dock.3,
                    "{case}: pills in the dock"
                );
            }
        }
    }
}

/// The Checkpoints block's ground starts at the dock's inner edge, runs from
/// the rule to the panel's bottom across the block's width, and is drawn in
/// the base tone; the sticky day heading covers scrolled rows in the same tone.
/// The element tree exposes rects only, so the two fills are read from the
/// `.slint` source.
#[test]
fn checkpoint_block_sits_on_the_base_ground() {
    let g = common::geometry_px;
    for (width, height) in [(1440u32, 900u32), (1200, 760)] {
        let case = format!("{width}x{height}");
        let app = app_at(width, height);
        app.global::<Shell>().set_show_empty_state(false);
        app.global::<Shell>().set_project_loaded(true);
        set_checkpoint_history(&app, 4);

        let dock = rect(&app, "FFDock::root");
        let rule = rect(&app, "FFCheckpointPanel::rule");
        let panel = rect(&app, "FFDock::checkpoint-panel");
        assert_eq!(
            rect(&app, "FFShelfGround::root"),
            (
                dock.0 + g("dock-divider-width"),
                rule.1,
                dock.2 - g("dock-divider-width"),
                panel.3
            ),
            "{case}: the ground spans the block beside the divider column"
        );
    }

    let ui = common::ui_dir();
    let ground = fs::read_to_string(ui.join("components/ff_shelf_ground.slint")).unwrap();
    assert!(
        ground.contains("background: Theme.surface-base;"),
        "the ground is drawn in surface-base"
    );
    let panel = fs::read_to_string(ui.join("shell/dock/checkpoint_panel.slint")).unwrap();
    let sticky = panel
        .split("sticky-heading := FFSectionHeading {")
        .nth(1)
        .and_then(|rest| rest.split('}').next())
        .expect("the panel declares the sticky heading");
    assert!(
        sticky.contains("on-shelf: true;"),
        "the sticky day heading sits on the shelf"
    );
    let heading = fs::read_to_string(ui.join("components/ff_section_heading.slint")).unwrap();
    assert!(
        heading.contains("root.on-shelf ? Theme.surface-base : Theme.surface-raised"),
        "a heading on the shelf covers rows in the block's tone"
    );
}

/// The tab row reads Images and Settings in stacking and Sources alone in the
/// editor, its first label at the dock's inner edge + 14; a stacking tab
/// switches the content, a Sources click changes nothing; the first two
/// `FFSegmented::segment` matches are the mode switch's, and Editor refuses
/// input while `editor-enabled` is false.
#[test]
fn dock_tabs_per_mode() {
    common::init_window_backend();
    let app = AppWindow::new().unwrap();
    app.window().set_size(slint::PhysicalSize::new(1440, 900));
    let controller = std::sync::Arc::new(std::sync::Mutex::new(AppController::new()));
    let _installed = focusforge_gui::bridge::install(
        &app,
        controller.clone(),
        common::empty_canvas(),
        std::rc::Rc::new(std::cell::RefCell::new(None)),
    );
    let events = common::record_events(&mut controller.lock().unwrap());
    app.global::<Shell>().set_show_empty_state(false);
    app.global::<Shell>().set_project_loaded(true);
    let found = |id: &str| {
        ElementQuery::from_root(&app)
            .match_id(id)
            .find_first()
            .is_some()
    };
    let tab_buttons = || -> Vec<ElementHandle> {
        ElementQuery::from_root(&app)
            .match_id("FFDock::dock-tabs")
            .find_first()
            .expect("the dock tabs are drawn")
            .query_descendants()
            .match_accessible_role(AccessibleRole::Button)
            .find_all()
    };
    let labels = |buttons: &[ElementHandle]| -> Vec<String> {
        buttons
            .iter()
            .map(|b| b.accessible_label().unwrap().to_string())
            .collect()
    };
    let inner_edge = rect(&app, "FFDock::root").0 + common::geometry_px("dock-divider-width");
    let title_inset = common::geometry_px("dock-title-inset");

    // Stacking: Images and Settings, the first label 14 from the inner edge.
    app.global::<Shell>().set_mode("stacking".into());
    let buttons = tab_buttons();
    assert_eq!(labels(&buttons), ["Images", "Settings"]);
    assert_eq!(buttons[0].absolute_position().x, inner_edge + title_inset);
    assert_eq!(buttons[0].accessible_checked(), Some(true));
    assert!(found("FFDock::images-panel") && !found("FFDock::settings-panel"));

    let tab_events = || {
        events
            .lock()
            .unwrap()
            .iter()
            .filter(|e| matches!(e, focusforge_gui::ShellEvent::DockTabSelected(_)))
            .count()
    };
    assert_eq!(tab_events(), 0);
    buttons[1].invoke_accessible_default_action();
    assert_eq!(tab_events(), 1, "the Settings tab reaches the controller");
    app.global::<Shell>().set_dock_tab("settings".into());
    assert!(found("FFDock::settings-panel") && !found("FFDock::images-panel"));
    assert_eq!(tab_buttons()[1].accessible_checked(), Some(true));
    tab_buttons()[0].invoke_accessible_default_action();
    assert_eq!(tab_events(), 2, "the Images tab reaches the controller");
    app.global::<Shell>().set_dock_tab("images".into());
    assert!(found("FFDock::images-panel") && !found("FFDock::settings-panel"));

    // Editor: Sources alone, selected; a click changes no state.
    app.global::<Shell>().set_dock_tab("settings".into());
    app.global::<Shell>().set_mode("editor".into());
    let buttons = tab_buttons();
    assert_eq!(labels(&buttons), ["Sources"]);
    assert_eq!(buttons[0].absolute_position().x, inner_edge + title_inset);
    assert_eq!(buttons[0].accessible_checked(), Some(true));
    buttons[0].invoke_accessible_default_action();
    assert_eq!(tab_events(), 2, "a Sources click raises no tab event");
    assert_eq!(
        app.global::<Shell>().get_dock_tab(),
        "settings",
        "a Sources click leaves the dock tab as it was"
    );
    assert!(
        !found("FFDock::settings-panel"),
        "the editor has no Settings panel"
    );
    assert!(found("FFDock::images-panel"), "the editor shows the legend");
    assert!(
        !found("FFImagesPanel::add-button"),
        "the legend is read-only"
    );

    // The mode switch holds the window's first two segments.
    let segments = all(&app, "FFSegmented::segment");
    assert_eq!(
        segments
            .iter()
            .take(2)
            .map(|s| s.accessible_label().unwrap().to_string())
            .collect::<Vec<_>>(),
        ["Stacking", "Editor"]
    );
    let requested = std::rc::Rc::new(std::cell::RefCell::new(Vec::<String>::new()));
    let log = requested.clone();
    app.global::<Shell>()
        .on_mode_selected(move |mode| log.borrow_mut().push(mode.to_string()));
    app.global::<Shell>().set_editor_enabled(false);
    assert_eq!(segments[1].accessible_enabled(), Some(false));
    segments[1].mock_single_click(slint::platform::PointerEventButton::Left);
    assert!(
        requested.borrow().is_empty(),
        "Editor refuses input while disabled"
    );
    app.global::<Shell>().set_editor_enabled(true);
    assert_eq!(
        all(&app, "FFSegmented::segment")[1].accessible_enabled(),
        Some(true)
    );
    all(&app, "FFSegmented::segment")[1]
        .mock_single_click(slint::platform::PointerEventButton::Left);
    assert_eq!(*requested.borrow(), ["editor"]);
}

/// Asserts the row over `band` has nothing along its band's top and, when
/// selected, one `tint_id` covering the band.
fn assert_row_mark(app: &AppWindow, band: &str, tint_id: &str, selected: bool, case: &str) {
    let band = one(app, band);
    let (at, size) = (band.absolute_position(), band.size());
    let edge = ElementQuery::from_root(app)
        .match_type_name("Rectangle")
        .find_all()
        .iter()
        .any(|r| {
            let (p, s) = (r.absolute_position(), r.size());
            s.height == 2.0 && p.y == at.y && p.x >= at.x && p.x + s.width <= at.x + size.width
        });
    assert!(!edge, "{case}: no edge along the top");
    let tints = all(app, tint_id);
    assert_eq!(tints.len(), usize::from(selected), "{case}: tints");
    if let Some(tint) = tints.first() {
        assert_eq!(
            (tint.absolute_position(), tint.size()),
            (at, size),
            "{case}: the tint covers the band"
        );
    }
}

/// A selected row is filled with one tint and has no edge along its top, in
/// each image presentation and on checkpoint, Analytics and notification
/// rows; an unselected row, hovered or not, draws neither.
// tier: synthetic; layer: GUI view
#[test]
fn selected_rows_are_tinted_without_an_edge() {
    let app = app_at(1440, 900);
    let shell = app.global::<Shell>();
    shell.set_show_empty_state(false);
    shell.set_project_loaded(true);
    shell.set_dock_tab("images".into());

    // Calls `check` with the pointer off the row and then over it.
    let both_ways = |band: &str, check: &dyn Fn(&str)| {
        move_pointer(&app, slint::LogicalPosition::new(0.0, 0.0));
        check("at rest");
        hover(&app, band, 0);
        check("hovered");
        move_pointer(&app, slint::LogicalPosition::new(0.0, 0.0));
    };

    for (presentation, row_height) in [
        ("list", common::geometry_px("image-row-height")),
        ("image-list", common::geometry_px("image-list-row-height")),
        ("large", common::geometry_px("large-preview-row-height")),
    ] {
        shell.set_images_presentation(presentation.into());
        for (kind, height) in [
            ("frame", row_height),
            ("frame", row_height + 8.0),
            ("checkpoint", row_height),
        ] {
            for selected in [false, true] {
                let row = focusforge_gui::ImageRowView {
                    kind: kind.into(),
                    name: "00.tif".into(),
                    method: "Focus map".into(),
                    time_text: "10:00".into(),
                    position_text: "Frame 1".into(),
                    preview_state: "ready".into(),
                    selected,
                    height,
                    ..Default::default()
                };
                shell.set_images_rows(std::rc::Rc::new(slint::VecModel::from(vec![row])).into());
                both_ways("FFImageRow::area", &|pointer| {
                    let case =
                        format!("{presentation} {kind} {height} {pointer}, selected {selected}");
                    assert_row_mark(
                        &app,
                        "FFImageRow::area",
                        "FFImageRow::tint",
                        selected,
                        &case,
                    );
                });
                if presentation == "image-list" && kind == "checkpoint" {
                    assert_layers_glyph_in_colour_column(&app);
                }
            }
        }
    }

    shell.set_images_rows(std::rc::Rc::new(slint::VecModel::from(Vec::new())).into());
    set_checkpoint_history(&app, 1);
    for selected in [false, true] {
        let row = focusforge_gui::CheckpointEntryView {
            kind: "row".into(),
            algorithm: "Pyramid".into(),
            time_text: "10:00".into(),
            selected,
            ..Default::default()
        };
        shell.set_checkpoint_rows(std::rc::Rc::new(slint::VecModel::from(vec![row])).into());
        both_ways("FFCheckpointRow::band", &|pointer| {
            let case = format!("checkpoint row {pointer}, selected {selected}");
            assert_row_mark(
                &app,
                "FFCheckpointRow::band",
                "FFCheckpointRow::tint",
                selected,
                &case,
            );
        });
    }

    shell.set_analytics_rows(
        std::rc::Rc::new(slint::VecModel::from(vec![
            focusforge_gui::AnalyticsRowView {
                name: "00.tif".into(),
                value_state: "final".into(),
                ..Default::default()
            },
        ]))
        .into(),
    );
    shell.set_analytics_state("capture".into());
    shell.set_analytics_open(true);
    common::settle_slide();
    for selected in [false, true] {
        shell.set_analytics_selected_frame(if selected { 0 } else { -1 });
        both_ways("FFAnalyticsRow::area", &|pointer| {
            let case = format!("analytics row {pointer}, selected {selected}");
            assert_row_mark(
                &app,
                "FFAnalyticsRow::area",
                "FFAnalyticsRow::tint",
                selected,
                &case,
            );
        });
    }
    shell.set_analytics_open(false);

    shell.set_notification_center_open(true);
    for (selected, expanded) in [(false, false), (true, false), (false, true)] {
        let row = focusforge_gui::NotificationRowView {
            kind: "info".into(),
            title: "Export finished".into(),
            context: "Export".into(),
            time: "10:00".into(),
            selected,
            expanded,
            ..Default::default()
        };
        shell.set_notification_rows(std::rc::Rc::new(slint::VecModel::from(vec![row])).into());
        common::settle_slide();
        both_ways("FFNotificationRow::card", &|pointer| {
            let case = format!("notification {pointer}, selected {selected}, expanded {expanded}");
            assert_row_mark(
                &app,
                "FFNotificationRow::card",
                "FFNotificationRow::tint",
                selected || expanded,
                &case,
            );
        });
    }
}

/// Asserts the result row's glyph sits centred where a frame row has its
/// colour bar.
fn assert_layers_glyph_in_colour_column(app: &AppWindow) {
    let band = one(app, "FFImageRow::area");
    let (at, height) = (band.absolute_position(), band.size().height);
    let column = at.x
        + common::geometry_px("image-preview-inset")
        + common::geometry_px("image-list-preview-width")
        + common::geometry_px("image-list-gap");
    let width = common::geometry_px("image-list-color-width");
    let centred = band
        .query_descendants()
        .match_type_name("Image")
        .find_all()
        .iter()
        .any(|glyph| {
            let (p, s) = (glyph.absolute_position(), glyph.size());
            (p.x + s.width / 2.0 - (column + width / 2.0)).abs() < EPS
                && (p.y + s.height / 2.0 - (at.y + height / 2.0)).abs() < EPS
        });
    assert!(centred, "the layers glyph in the colour column");
}

/// The bottom bar's status line is empty without a project and while
/// nothing runs, 16 px in from the bar's left edge.
#[test]
fn bottom_bar_status_is_empty_without_a_run() {
    let app = app_at(1440, 900);

    assert_eq!(label(&app, "FFBottomBar::status-text"), "");
    let (x, _, _, _) = rect(&app, "FFBottomBar::status-text");
    assert_eq!(x, 61.0);

    app.global::<Shell>().set_project_loaded(true);
    assert_eq!(label(&app, "FFBottomBar::status-text"), "");
    app.global::<Shell>().set_stage_word("Fusing".into());
    assert_eq!(label(&app, "FFBottomBar::status-text"), "Fusing");
}

/// The toolbar's transport buttons: 28 high at y 44, hugging their labels,
/// 10 px apart, the first 12 px inside the toolbar (x 57) -- the running
/// state's `Pause`/`Cancel` pair.
#[test]
fn transport() {
    let app = app_at(1440, 900);
    app.global::<Shell>().set_show_empty_state(false);
    app.global::<Shell>()
        .set_toolbar_run_state("running".into());

    let pause = rect(&app, "FFToolbar::pause-button");
    let cancel = rect(&app, "FFToolbar::cancel-button");
    assert_eq!(
        (pause.0, pause.1, pause.3),
        (57.0, 44.0, 28.0),
        "Pause: {pause:?}"
    );
    assert_eq!((cancel.1, cancel.3), (44.0, 28.0), "Cancel: {cancel:?}");
    assert_eq!(cancel.0, pause.0 + pause.2 + 10.0, "Cancel follows Pause");
    assert_ne!(pause.2, cancel.2, "each button hugs its own label");
}

/// The line after the capture buttons: glyph and refused-start error, then
/// glyph and greyed reason. A long error elides and leaves the reason its room.
#[test]
fn toolbar_error_line_elides_the_error_and_keeps_the_reason() {
    let app = app_at(1440, 900);
    app.global::<Shell>().set_show_empty_state(false);
    app.global::<Shell>().set_live_stack_selected(true);
    let x_and_width = |id: &str| {
        all(&app, id).first().map(|element| {
            let (x, width) = (element.absolute_position().x, element.size().width);
            (x.round(), width.round())
        })
    };
    let long = "The rail did not answer. ".repeat(20);
    let reason = "Connect a rig first.";

    // (state, error, reason, [x and width of: error glyph, error, reason
    // glyph, reason])
    let cases = [
        (
            "idle",
            long.as_str(),
            reason,
            [
                Some((191.0, 16.0)),
                Some((215.0, 770.0)),
                Some((997.0, 16.0)),
                Some((1021.0, 106.0)),
            ],
        ),
        (
            "idle",
            "Rail busy.",
            reason,
            [
                Some((191.0, 16.0)),
                Some((215.0, 55.0)),
                Some((282.0, 16.0)),
                Some((306.0, 106.0)),
            ],
        ),
        (
            "idle",
            "Rail busy.",
            "",
            [Some((191.0, 16.0)), Some((215.0, 55.0)), None, None],
        ),
        (
            "resumable",
            long.as_str(),
            reason,
            [
                Some((293.0, 16.0)),
                Some((317.0, 668.0)),
                Some((997.0, 16.0)),
                Some((1021.0, 106.0)),
            ],
        ),
    ];
    let got: Vec<_> = cases
        .iter()
        .map(|&(state, error, reason, _)| {
            app.global::<Shell>().set_toolbar_run_state(state.into());
            app.global::<Shell>().set_capture_error(error.into());
            app.global::<Shell>()
                .set_start_capture_reason(reason.into());
            [
                "FFToolbar::capture-error-glyph",
                "FFToolbar::capture-error-text",
                "FFToolbar::greyed-reason-glyph",
                "FFToolbar::greyed-reason-text",
            ]
            .map(x_and_width)
        })
        .collect();
    assert_eq!(got, cases.map(|case| case.3).to_vec());
}

/// Neither toolbar draws a Save checkpoint button in any run state; the one
/// Save checkpoint button lives in the dock's checkpoint panel and follows
/// `can-save-checkpoint`.
#[test]
fn toolbars_draw_no_save_checkpoint() {
    let app = app_at(1440, 900);
    app.global::<Shell>().set_show_empty_state(false);
    app.global::<Shell>().set_project_loaded(true);
    let saves = |app: &AppWindow| {
        ElementHandle::find_by_accessible_label(app, "Save checkpoint")
            .filter(|e| e.accessible_role() == Some(AccessibleRole::Button))
            .collect::<Vec<_>>()
    };
    for (mode, toolbar_id) in [
        ("stacking", "AppWindow::toolbar"),
        ("editor", "AppWindow::editor-toolbar"),
    ] {
        app.global::<Shell>().set_mode(mode.into());
        let toolbar = ElementQuery::from_root(&app)
            .match_id(toolbar_id)
            .find_first()
            .unwrap_or_else(|| panic!("the {mode} toolbar is drawn"));
        for state in ["idle", "running", "paused", "failed", "queued"] {
            app.global::<Shell>().set_toolbar_run_state(state.into());
            for can_save in [false, true] {
                app.global::<Shell>().set_can_save_checkpoint(can_save);
                for label in ["Save checkpoint", "Fuse stack · Save checkpoint"] {
                    let drawn = toolbar
                        .query_descendants()
                        .match_predicate(|e| e.accessible_label().as_deref() == Some(label))
                        .find_all()
                        .len();
                    assert_eq!(
                        drawn, 0,
                        "{label:?} must not be drawn in the {mode} toolbar, {state}"
                    );
                }
                let panel = saves(&app);
                assert_eq!(
                    panel.len(),
                    1,
                    "{mode}, {state}: one Save checkpoint button"
                );
                assert_eq!(
                    panel[0].accessible_enabled(),
                    Some(can_save),
                    "{mode}, {state}: Save follows can-save-checkpoint"
                );
                let in_dock = ElementQuery::from_root(&app)
                    .match_id("FFDock::checkpoint-panel")
                    .find_first()
                    .expect("the dock holds the checkpoint panel")
                    .query_descendants()
                    .match_id("FFCheckpointPanel::save-checkpoint")
                    .find_first();
                assert!(
                    in_dock.is_some(),
                    "{mode}, {state}: Save lives in the panel"
                );
            }
        }
    }
}

/// Right edge of `id`'s element.
fn right_edge(app: &AppWindow, id: &str) -> f32 {
    let (x, _, w, _) = rect(app, id);
    x + w
}

/// The bottom bar's progress track, in reading order (stage -> step -> bar),
/// at the base width and at the 1200px minimum: the step text follows the
/// stage word, the bar starts after the room the longest count needs, and
/// its width is dynamic, always ending a gap before the overlay selector.
#[test]
fn bottom_bar_progress() {
    const GAP: f32 = 14.0;
    for (width, height, step_row, bar_row) in [(1440, 900, 856.0, 876.5), (1200, 760, 716.0, 736.5)]
    {
        let app = app_at(width, height);
        app.global::<Shell>().set_project_loaded(true);
        app.global::<Shell>().set_stage_word("Aligning".into());
        app.global::<Shell>().set_step_text("42 of 61".into());
        app.global::<Shell>().set_bar_fraction(0.5);

        let stage_end = right_edge(&app, "FFBottomBar::status-text");
        let (step_x, step_y, _, _) = rect(&app, "FFBottomBar::step-text");
        assert_eq!(
            (step_x, step_y),
            (stage_end + GAP, step_row),
            "{width}px wide: step text"
        );

        // The room is the width of the longest count, which the step text
        // takes when it shows that count.
        app.global::<Shell>().set_step_text("9999 of 9999".into());
        let (_, _, room_w, _) = rect(&app, "FFBottomBar::step-text");
        app.global::<Shell>().set_step_text("42 of 61".into());
        let (bar_x, bar_y, bar_w, bar_h) = rect(&app, "FFBottomBar::progress-bar");
        assert_eq!(
            (bar_x, bar_y, bar_h),
            (stage_end + GAP + room_w + GAP, bar_row, 3.0),
            "{width}px wide: bar"
        );
        assert!(bar_w > 0.0, "{width}px wide: bar width {bar_w}");
    }
}

/// The step text keeps a 14 px gap clear of the bar for the longest count
/// the room is sized for, and the bar's start holds still while the count
/// gains digits.
#[test]
fn bottom_bar_step_text_clears_the_bar() {
    const GAP: f32 = 14.0;
    for width in [1200, 1440] {
        let app = app_at(width, 900);
        app.global::<Shell>().set_project_loaded(true);
        app.global::<Shell>().set_stage_word("Fusing".into());
        app.global::<Shell>().set_bar_fraction(0.5);

        let mut bar_starts = Vec::new();
        for text in [
            "9 of 9999",
            "10 of 9999",
            "100 of 9999",
            "1000 of 9999",
            "0%",
            "100%",
            "9999 of 9999",
        ] {
            app.global::<Shell>().set_step_text(text.into());
            let step_end = right_edge(&app, "FFBottomBar::step-text");
            let (bar_x, _, _, _) = rect(&app, "FFBottomBar::progress-bar");
            assert!(
                step_end + GAP <= bar_x + EPS,
                "{width}px wide: {text:?} ends at {step_end}, bar starts at {bar_x}"
            );
            bar_starts.push(bar_x);
        }
        assert!(
            bar_starts.windows(2).all(|w| w[0] == w[1]),
            "{width}px wide: the bar start moved with the count: {bar_starts:?}"
        );
    }
}

/// The progress track, and the rail row that takes its place, end exactly
/// 14 px before the overlay selector at every window width from the minimum up.
#[test]
fn bottom_bar_progress_ends_before_the_overlay_selector() {
    for width in [1200, 1280, 1440, 1920] {
        let app = app_at(width, 900);
        app.global::<Shell>().set_project_loaded(true);
        app.global::<Shell>().set_bar_fraction(0.5);

        let (selector_x, _, _, _) = rect(&app, "FFBottomBar::overlay-selector");
        assert_eq!(
            selector_x - right_edge(&app, "FFBottomBar::progress-bar"),
            14.0,
            "{width}px wide: gap between track and overlay selector"
        );

        app.global::<Shell>().set_live_stack_selected(true);
        app.global::<Shell>()
            .set_rail_message("The rail stopped".into());
        assert_eq!(
            selector_x - right_edge(&app, "FFBottomBar::rail-row"),
            14.0,
            "{width}px wide: gap between rail row and overlay selector"
        );
    }
}

/// The icon of a rail refusal that fits on one line is centred on the row,
/// and the row on the bar, as when the message does not wrap.
// tier: synthetic; layer: GUI view
#[test]
fn a_one_line_rail_refusal_keeps_its_icon_centred_in_the_bar() {
    for (width, height) in [(1200, 760), (1440, 900)] {
        let app = app_at(width, height);
        app.global::<Shell>().set_project_loaded(true);
        app.global::<Shell>().set_live_stack_selected(true);
        app.global::<Shell>()
            .set_rail_message("The rail stopped".into());
        let row = ElementQuery::from_root(&app)
            .match_id("FFBottomBar::rail-row")
            .find_first()
            .expect("the rail row is drawn");
        let icon = row
            .query_descendants()
            .match_type_name("Image")
            .find_first()
            .expect("the refusal has an icon");
        let bar = ElementQuery::from_root(&app)
            .match_type_name("FFBottomBar")
            .find_first()
            .expect("the bottom bar is drawn");
        let middle =
            |element: &ElementHandle| element.absolute_position().y + element.size().height / 2.0;
        assert_eq!(
            middle(&row),
            middle(&bar),
            "{width}x{height}: the row is centred on the bar"
        );
        assert_eq!(
            middle(&icon),
            middle(&row),
            "{width}x{height}: the icon is centred on the row"
        );
    }
}

/// At the minimum window, with the longest step text and either overlay mode
/// name selected, the left group (status text, step text, progress) ends left
/// of the selector and the progress track takes all the room up to a 14 px gap
/// before it.
#[test]
fn bottom_bar_fits_at_the_minimum_width() {
    let app = app_at(1200, 760);
    app.global::<Shell>().set_project_loaded(true);
    app.global::<Shell>().set_stage_word("Aligning".into());
    app.global::<Shell>().set_step_text("9999 of 9999".into());
    app.global::<Shell>().set_bar_fraction(0.5);

    for mode in ["Depth", "Focus Peaking"] {
        app.global::<Shell>().set_overlay_mode_label(mode.into());
        let (selector_x, _, _, _) = rect(&app, "FFBottomBar::overlay-selector");
        let (bar_x, _, bar_w, _) = rect(&app, "FFBottomBar::progress-bar");
        assert!(
            right_edge(&app, "FFBottomBar::status-text")
                <= right_edge(&app, "FFBottomBar::step-text"),
            "{mode}: the step text follows the status text"
        );
        assert!(
            right_edge(&app, "FFBottomBar::step-text") < bar_x,
            "{mode}: the progress track starts after the step text"
        );
        assert!(bar_w >= 0.0, "{mode}: progress width {bar_w}");
        assert_eq!(
            bar_x + bar_w + 14.0,
            selector_x,
            "{mode}: the track ends 14 px before the selector"
        );
    }
}

/// The overlay controls run right to left at 14 px gaps from the zoom pill:
/// slider with its readout, toggle, selector, whatever the window width or
/// the selected mode name; no divider and no caption sit among them.
#[test]
fn overlay_cluster_keeps_its_right_edge_offsets() {
    const GAP: f32 = 14.0;
    for width in [1200, 1280, 1440, 1920] {
        let app = app_at(width, 900);
        app.global::<Shell>().set_show_empty_state(false);
        for mode in ["Depth", "Focus Peaking"] {
            app.global::<Shell>().set_overlay_mode_label(mode.into());
            let case = format!("{width}px wide, {mode}");
            let cluster = rect(&app, "FFBottomBar::zoom-cluster");
            let slider = rect(&app, "FFBottomBar::overlay-slider");
            let toggle = rect(&app, "FFBottomBar::overlay-toggle");
            let selector = rect(&app, "FFBottomBar::overlay-selector");

            assert_eq!(
                right_edge(&app, "AppWindow::bottom-bar") - (cluster.0 + cluster.2),
                12.0,
                "{case}: zoom cluster inset"
            );
            assert_eq!(slider.0 + slider.2 + GAP, cluster.0, "{case}: slider");
            assert_eq!(toggle.0 + toggle.2 + GAP, slider.0, "{case}: toggle");
            assert_eq!(selector.0 + selector.2 + GAP, toggle.0, "{case}: selector");
            for id in ["FFBottomBar::overlay-rule", "FFBottomBar::overlay-caption"] {
                assert!(all(&app, id).is_empty(), "{case}: {id} must not exist");
            }
        }
    }
}

/// The loading indicator's show threshold: still hidden 100ms short of the
/// 500ms it needs, visible once past it.
#[test]
fn loading_indicator_appears_only_past_its_threshold() {
    let app = app_at(1440, 900);
    app.global::<Shell>().set_load_active(true);
    // Registers the freshly-`running` threshold timer against the current
    // mocked tick -- without this zero-length call, the later jump below
    // would start the timer's own countdown from whatever tick it first
    // gets instantiated at instead of from here.
    i_slint_backend_testing::mock_elapsed_time(std::time::Duration::ZERO);
    // The panel's opacity animates: read it before the gate opens.
    common::loading_indicator_opacity(&app);

    i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(400));
    assert_eq!(
        common::loading_indicator_opacity(&app),
        0.0,
        "must stay hidden 100ms short of the 500ms threshold"
    );

    i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(150));
    // The fade-in runs over the 400 ms motion-slow after the gate opens.
    i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(400));
    assert!(
        common::loading_indicator_opacity(&app) > 0.0,
        "must be visible once the threshold has passed"
    );
}

/// A load that ends before the threshold never shows the indicator at all --
/// clearing `load-active` before the gate opens must not open it later.
#[test]
fn loading_indicator_never_shows_for_a_load_that_ends_before_the_threshold() {
    let app = app_at(1440, 900);
    app.global::<Shell>().set_load_active(true);
    i_slint_backend_testing::mock_elapsed_time(std::time::Duration::ZERO);
    common::loading_indicator_opacity(&app);

    i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(400));
    assert_eq!(common::loading_indicator_opacity(&app), 0.0);

    app.global::<Shell>().set_load_active(false);
    i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_millis(150));
    assert_eq!(
        common::loading_indicator_opacity(&app),
        0.0,
        "a load that finished before the threshold must never flash the indicator"
    );
}

/// The bottom bar's overlay selector, toggle and slider exist in stacking and
/// in editor mode, with or without a project, and the slider stays present
/// (greyed by its own `disabled` binding) whether the overlay is on or off.
#[test]
fn overlay_controls_exist_in_both_modes() {
    let app = app_at(1440, 900);
    app.global::<Shell>().set_show_empty_state(false);

    let present = |id: &str| {
        ElementQuery::from_root(&app)
            .match_id(id)
            .find_first()
            .is_some()
    };
    let ids = [
        "FFBottomBar::overlay-selector",
        "FFBottomBar::overlay-toggle",
        "FFBottomBar::overlay-slider",
    ];

    for mode in ["stacking", "editor"] {
        app.global::<Shell>().set_mode(mode.into());
        for loaded in [false, true] {
            app.global::<Shell>().set_project_loaded(loaded);
            for on in [false, true] {
                app.global::<Shell>().set_overlay_on(on);
                for id in ids {
                    assert!(
                        present(id),
                        "{id}: {mode} mode, project {loaded}, overlay {on}"
                    );
                }
            }
        }
    }
}

/// With `overlay-available` false the toggle takes no click in stacking mode;
/// with it true the same click fires `overlay-toggled` once.
#[test]
fn overlay_toggle_is_inert_while_disabled() {
    let app = app_at(1440, 900);
    app.global::<Shell>().set_show_empty_state(false);
    app.global::<Shell>().set_mode("stacking".into());
    let fired = std::rc::Rc::new(std::cell::Cell::new(0u32));
    app.global::<Shell>().on_overlay_toggled({
        let fired = fired.clone();
        move |_| fired.set(fired.get() + 1)
    });

    let (x, y, w, h) = rect(&app, "FFBottomBar::overlay-toggle");
    let position = slint::LogicalPosition::new(x + w / 2.0, y + h / 2.0);
    let click = || {
        app.window()
            .dispatch_event(slint::platform::WindowEvent::PointerPressed {
                position,
                button: slint::platform::PointerEventButton::Left,
            });
        app.window()
            .dispatch_event(slint::platform::WindowEvent::PointerReleased {
                position,
                button: slint::platform::PointerEventButton::Left,
            });
    };

    app.global::<Shell>().set_overlay_available(false);
    click();
    assert_eq!(fired.get(), 0, "a disabled toggle takes no click");

    app.global::<Shell>().set_overlay_available(true);
    click();
    assert_eq!(fired.get(), 1, "an enabled toggle fires once");
}

/// The overlay mode selector as assistive technology sees it.
fn overlay_selector(app: &AppWindow) -> ElementHandle {
    one(app, "FFBottomBar::overlay-selector")
        .query_descendants()
        .match_accessible_role(AccessibleRole::Combobox)
        .find_first()
        .expect("the selector is a combobox")
}

/// The rows of the overlay's mode list.
fn overlay_mode_rows(app: &AppWindow) -> Vec<ElementHandle> {
    one(app, "FFBottomBar::overlay-mode-list")
        .query_descendants()
        .match_accessible_role(AccessibleRole::Button)
        .find_all()
}

/// The selector names the active mode, in both shell modes, with or without a
/// project.
#[test]
fn overlay_selector_shows_the_active_mode_name() {
    let app = app_at(1440, 900);
    app.global::<Shell>().set_show_empty_state(false);
    let mut widths: Vec<(&str, f32)> = Vec::new();

    for mode in ["stacking", "editor"] {
        app.global::<Shell>().set_mode(mode.into());
        for loaded in [false, true] {
            app.global::<Shell>().set_project_loaded(loaded);
            for name in ["Depth", "Focus Peaking"] {
                app.global::<Shell>().set_overlay_mode_label(name.into());
                let case = format!("{mode} mode, project {loaded}, {name}");
                assert_eq!(
                    overlay_selector(&app).accessible_label().as_deref(),
                    Some(name),
                    "{case}"
                );
                let (_, _, w, h) = rect(&app, "FFBottomBar::overlay-selector");
                assert_eq!(h, 28.0, "{case}");
                widths.push((name, w));
            }
        }
    }
    // The pill hugs its label: the longer mode name makes the wider pill.
    let width_of = |wanted: &str| {
        let sizes: Vec<f32> = widths
            .iter()
            .filter(|(name, _)| *name == wanted)
            .map(|&(_, w)| w)
            .collect();
        assert!(
            sizes.windows(2).all(|pair| pair[0] == pair[1]),
            "{wanted}: width changed between modes: {sizes:?}"
        );
        sizes[0]
    };
    assert!(
        width_of("Focus Peaking") > width_of("Depth"),
        "the selector hugs its label"
    );
    assert!(all(&app, "FFBottomBar::overlay-caption").is_empty());
}

/// The selector opens a list above the bar whose rows take clicks; a row sets
/// the mode, closes the list and relabels the selector.
#[test]
fn overlay_selector_choice_sets_the_mode() {
    use focusforge_gui::OverlayMode;

    for width in [1200, 1920] {
        let rig = bar_rig(
            common::editor_controller(&format!("overlay_choice_{width}")),
            width,
        );
        let app = &rig.app;
        let open = || app.global::<Shell>().get_overlay_mode_menu_open();

        for (row, mode, name) in [
            (1, OverlayMode::FocusPeaking, "Focus Peaking"),
            (1, OverlayMode::FocusPeaking, "Focus Peaking"),
            (0, OverlayMode::Depth, "Depth"),
        ] {
            let case = format!("window {width}, row {row}");
            let before = rig.controller.lock().unwrap().overlay_mode();
            rig.click(&overlay_selector(app));
            assert!(open(), "{case}: the selector opens the list");

            let (selector_x, _, selector_w, _) = rect(app, "FFBottomBar::overlay-selector");
            let (_, bar_y, _, _) = rect(app, "AppWindow::bottom-bar");
            let (x, y, w, h) = rect(app, "FFBottomBar::overlay-mode-list");
            assert_eq!(
                (x, w, y + h),
                (selector_x, selector_w.max(120.0), bar_y - 4.0),
                "{case}"
            );
            let rows: Vec<_> = overlay_mode_rows(app)
                .iter()
                .map(|r| (r.accessible_label().unwrap(), r.accessible_checked()))
                .collect();
            assert_eq!(
                rows,
                [
                    ("Depth".into(), Some(before == OverlayMode::Depth)),
                    (
                        "Focus Peaking".into(),
                        Some(before == OverlayMode::FocusPeaking)
                    ),
                ],
                "{case}"
            );

            rig.click(&overlay_mode_rows(app)[row]);
            assert_eq!(
                rig.controller.lock().unwrap().overlay_mode(),
                mode,
                "{case}"
            );
            assert!(!open(), "{case}: a choice closes the list");
            assert_eq!(
                overlay_selector(app).accessible_label().as_deref(),
                Some(name),
                "{case}"
            );
        }
    }
}

/// A click anywhere else, or on the selector again, closes the list and leaves
/// the mode; the click does nothing besides.
#[test]
fn overlay_selector_closes_on_an_outside_click() {
    use focusforge_gui::OverlayMode;

    let rig = bar_rig(common::editor_controller("overlay_outside"), 1440);
    let app = &rig.app;
    rig.controller
        .lock()
        .unwrap()
        .set_overlay_mode(OverlayMode::FocusPeaking);
    rig.push();

    let centre = |element: ElementHandle| common::element_center(&element);
    for (place, position) in [
        ("stage", centre(one(app, "AppWindow::canvas-ground"))),
        ("dock", centre(one(app, "AppWindow::dock"))),
        // Declared above the bar, so it would take the click itself.
        ("editor toolbar", centre(chip_body(app, "Pipette"))),
        ("selector", centre(overlay_selector(app))),
    ] {
        rig.click(&overlay_selector(app));
        assert!(app.global::<Shell>().get_overlay_mode_menu_open());

        click_canvas(&rig, position);
        assert!(
            !app.global::<Shell>().get_overlay_mode_menu_open(),
            "{place}"
        );
        assert_eq!(
            rig.controller.lock().unwrap().overlay_mode(),
            OverlayMode::FocusPeaking,
            "{place}"
        );
        assert!(!rig.picking(), "{place}: Pipette was not chosen");
    }
}

/// With `overlay-available` false the selector takes no click and no default
/// action; with it true it opens the list even while the overlay is off.
#[test]
fn overlay_selector_is_inert_while_disabled() {
    let app = app_at(1440, 900);
    app.global::<Shell>().set_show_empty_state(false);
    let fired = std::rc::Rc::new(std::cell::Cell::new(0u32));
    app.global::<Shell>().on_overlay_mode_menu_toggled({
        let fired = fired.clone();
        move || fired.set(fired.get() + 1)
    });

    app.global::<Shell>().set_overlay_available(false);
    left_click(&one(&app, "FFBottomBar::overlay-selector"));
    assert_eq!(fired.get(), 0, "a disabled selector takes no click");
    assert_eq!(overlay_selector(&app).accessible_enabled(), Some(false));
    overlay_selector(&app).invoke_accessible_default_action();
    assert_eq!(fired.get(), 0, "nor a default action");

    app.global::<Shell>().set_overlay_available(true);
    app.global::<Shell>().set_overlay_on(false);
    assert_eq!(overlay_selector(&app).accessible_enabled(), Some(true));
    left_click(&one(&app, "FFBottomBar::overlay-selector"));
    assert_eq!(fired.get(), 1, "an enabled selector fires once");
    overlay_selector(&app).invoke_accessible_default_action();
    assert_eq!(fired.get(), 2, "and once for a default action");
}

#[test]
fn detached_pane_uses_a_distinct_accessible_dock_control() {
    let pane = include_str!("../../../ui/ui/components/ff_pane.slint");
    let control = include_str!("../../../ui/ui/components/ff_undock_control.slint");
    assert!(
        pane.contains("visible: (root.project-loaded || root.live-stack) && root.undock-enabled")
    );
    assert!(control.contains("Back to main window"));
    assert!(control.contains("dock-pane.svg"));
}

#[test]
fn detached_main_pane_fills_the_canvas_on_either_side() {
    let app = app_at(1440, 900);
    app.global::<Shell>().set_show_empty_state(false);
    for (detached, remaining) in [
        ("frame", "FFCanvas::pane-right"),
        ("composite", "FFCanvas::pane-left"),
    ] {
        app.global::<Shell>().set_detached_pane(detached.into());
        assert_rect(&app, remaining, (57.0, 93.0, 1070.0, 751.0));
    }
    app.global::<Shell>().set_detached_pane("".into());
    assert_rect(&app, "FFCanvas::pane-left", (57.0, 93.0, 530.0, 751.0));
    assert_rect(&app, "FFCanvas::pane-right", (597.0, 93.0, 530.0, 751.0));
}

// --- Performance tab -------------------------------------------------------

type SharedController = std::sync::Arc<std::sync::Mutex<AppController>>;

fn performance_window(controller: &SharedController) -> AppWindow {
    let app = app_at(1440, 900);
    focusforge_gui::bridge::push_performance_view(&app, controller);
    app.global::<Shell>().set_settings_open(true);
    app.global::<Shell>()
        .set_settings_section("performance".into());
    app
}

fn performance_tab(app: &AppWindow) -> ElementHandle {
    ElementQuery::from_root(app)
        .match_descendants()
        .match_type_name("FFPerformanceTab")
        .find_first()
        .expect("no FFPerformanceTab element found")
}

/// Whether the tab's switch draws as on: the knob rests at the right end.
fn performance_switch_is_on(tab: &ElementHandle) -> bool {
    i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_secs(1));
    let toggle = by_position(tab.query_descendants().match_type_name("FFToggle"));
    let knob = by_position(tab.query_descendants().match_id("FFToggle::knob"));
    assert_eq!(knob.len(), 1, "the tab has exactly one switch");
    knob[0].absolute_position().x - toggle[0].absolute_position().x > 10.0
}

fn performance_cap_inputs(tab: &ElementHandle) -> Vec<ElementHandle> {
    by_position(tab.query_descendants().match_id("FFTextField::input"))
}

fn performance_row_texts(tab: &ElementHandle) -> Vec<String> {
    by_position(tab.query_descendants().match_type_name("FFRowText"))
        .iter()
        .map(|text| text.accessible_label().unwrap_or_default().to_string())
        .collect()
}

fn performance_placeholders(tab: &ElementHandle) -> Vec<String> {
    by_position(
        tab.query_descendants()
            .match_type_name("FFTextField")
            .match_descendants()
            .match_accessible_role(AccessibleRole::Text),
    )
    .iter()
    .map(|text| text.accessible_label().unwrap_or_default().to_string())
    .collect()
}

fn performance_unit_menus(tab: &ElementHandle) -> Vec<ElementHandle> {
    by_position(
        tab.query_descendants()
            .match_accessible_role(AccessibleRole::Combobox),
    )
}

/// The row of an open unit list that reads `label`.
fn open_unit_option(tab: &ElementHandle, label: &str) -> ElementHandle {
    common::settle_slide();
    tab.query_descendants()
        .match_id("FFMenuList::option-row")
        .find_all()
        .into_iter()
        .find(|row| row.accessible_label().as_deref() == Some(label))
        .unwrap_or_else(|| panic!("no {label:?} row in an open unit list"))
}

fn performance_texts(tab: &ElementHandle) -> Vec<String> {
    by_position(
        tab.query_descendants()
            .match_accessible_role(AccessibleRole::Text),
    )
    .iter()
    .map(|text| text.accessible_label().unwrap_or_default().to_string())
    .collect()
}

/// The tab draws what the controller's view holds: the switch, a number and a
/// unit for each memory limit (or the placeholder), and the backend row,
/// whichever way the stored settings are.
#[test]
fn performance_tab_shows_the_controller_view() {
    if common::ran_in_child("shell::performance_tab_shows_the_controller_view") {
        return;
    }
    let mut on = AppController::new();
    on.set_gpu_fusion(true);
    let mut capped = AppController::new();
    capped.set_gpu_fusion(false);
    capped.set_host_memory_cap("2GiB");
    capped.set_vram_cap("512MiB");

    for (controller, gpu, caps, placeholders) in [
        (on, true, None, vec!["Not known yet"]),
        (capped, false, Some((["2", "512"], ["GiB", "MiB"])), vec![]),
    ] {
        let view = controller.performance_view();
        assert_eq!(view.gpu, gpu);
        let shared: SharedController = std::sync::Arc::new(std::sync::Mutex::new(controller));
        let app = performance_window(&shared);
        let tab = performance_tab(&app);

        assert_eq!(performance_switch_is_on(&tab), gpu);
        let numbers: Vec<String> = performance_cap_inputs(&tab)
            .iter()
            .map(|input| input.accessible_value().unwrap_or_default().to_string())
            .collect();
        assert_eq!(
            numbers,
            [view.host_cap.text.clone(), view.vram_cap.text.clone()]
        );
        let units: Vec<(String, String)> = performance_unit_menus(&tab)
            .iter()
            .map(|menu| {
                (
                    menu.accessible_label().unwrap_or_default().to_string(),
                    menu.accessible_value().unwrap_or_default().to_string(),
                )
            })
            .collect();
        assert_eq!(
            units,
            [
                (
                    "Memory unit".to_string(),
                    view.host_cap.unit.label().to_string()
                ),
                (
                    "VRAM unit".to_string(),
                    view.vram_cap.unit.label().to_string()
                ),
            ]
        );
        match caps {
            Some((expected_numbers, expected_units)) => {
                assert_eq!(numbers, expected_numbers);
                assert_eq!(
                    [view.host_cap.unit.label(), view.vram_cap.unit.label()],
                    expected_units
                );
            }
            None => {
                assert!(
                    !numbers[0].is_empty() && numbers[0].bytes().all(|b| b.is_ascii_digit()),
                    "the host row shows the default budget: {numbers:?}"
                );
                assert_eq!(numbers[1], "", "the VRAM row has no number before a probe");
            }
        }
        assert_eq!(performance_placeholders(&tab), placeholders);
        assert_eq!(performance_row_texts(&tab), [english(&view.backend)]);
        let texts = performance_texts(&tab);
        for label in ["Memory (RAM)", "VRAM"] {
            assert!(
                texts.iter().any(|text| text == label),
                "no {label:?} in {texts:?}"
            );
        }
        assert!(
            texts.iter().all(|text| !text.contains("budget")),
            "the tab has no budget row: {texts:?}"
        );
    }
}

// tier: synthetic; layer: GUI view
#[test]
fn storage_folder_dialogs_fit_at_both_sizes_and_their_buttons_reach_the_controller() {
    use slint::platform::Key;

    // (row, id the window shows, buttons after Cancel)
    let rows: [(StorageFolder, &str, &[&str]); 3] = [
        (
            StorageFolder::Logs,
            "logs",
            &["Keep old logs", "Delete old logs"],
        ),
        (
            StorageFolder::Crashes,
            "crashes",
            &["Keep old reports", "Delete old reports"],
        ),
        (StorageFolder::Settings, "settings", &["Move settings"]),
    ];
    for size in [(1440, 900), (900, 600)] {
        for (row, id, names) in rows {
            let base = tempfile::tempdir().unwrap();
            let (window, config) = working_folder_window(base.path(), size);
            let app = &window.app;
            let shell = app.global::<Shell>();
            let target = base.path().join("target");
            let open = |folder: &std::path::Path| {
                {
                    let mut controller = window.controller.lock().unwrap();
                    controller.edit_folder(row, &folder.display().to_string());
                    controller.commit_folder(row);
                }
                focusforge_gui::bridge::push_storage_view(&window.app, &window.controller);
            };
            let footer_labels = || {
                let footer = ElementQuery::from_root(app)
                    .match_type_name("FFDialogFooter")
                    .find_first()
                    .expect("the dialog's footer");
                let mut buttons = footer
                    .query_descendants()
                    .match_type_name("FFButton")
                    .find_all();
                buttons.sort_by(|a, b| a.absolute_position().x.total_cmp(&b.absolute_position().x));
                let panel = ElementQuery::from_root(app)
                    .match_id("FFModalPanel::panel")
                    .find_first()
                    .expect("the open dialog's panel");
                for button in &buttons {
                    let (p, q) = (button.absolute_position(), panel.absolute_position());
                    assert!(
                        p.x >= q.x
                            && p.x + button.size().width <= q.x + panel.size().width
                            && p.y + button.size().height <= q.y + panel.size().height,
                        "{size:?} {id}: a footer button is inside the panel"
                    );
                }
                buttons
                    .iter()
                    .map(|b| b.accessible_label().unwrap_or_default().to_string())
                    .collect::<Vec<_>>()
            };
            let expected: Vec<String> = std::iter::once("Cancel")
                .chain(names.iter().copied())
                .map(str::to_string)
                .collect();

            open(&target);
            assert_eq!(shell.get_folder_change_row(), id, "{size:?}");
            assert_eq!(footer_labels(), expected, "{size:?} {id}");
            type_into(app, &slint::SharedString::from(Key::Return));
            assert_eq!(shell.get_folder_change_row(), id, "Return changes nothing");
            type_into(app, &slint::SharedString::from(Key::Escape));
            assert_eq!(
                shell.get_folder_change_row(),
                "",
                "{size:?} {id}: Escape cancels"
            );
            let table = focusforge_gui::storage_settings::load(&config);
            assert_eq!(table.log.folder, None);
            assert_eq!(table.move_settings_to, None);

            for name in names {
                open(&target);
                let button = ElementQuery::from_root(app)
                    .match_type_name("FFDialogFooter")
                    .find_first()
                    .expect("the footer")
                    .query_descendants()
                    .match_type_name("FFButton")
                    .match_accessible_label(*name)
                    .find_first()
                    .unwrap_or_else(|| panic!("no {name:?} button"));
                window.click(&button);
                assert_eq!(shell.get_folder_change_row(), "", "{id} {name}");
                let view = window.controller.lock().unwrap().storage_view();
                assert!(view.row(row).pending, "{id} {name}: the line waits");
                let table = focusforge_gui::storage_settings::load(&config);
                let old = base.path().join("data");
                let deletes = name.starts_with("Delete");
                match row {
                    StorageFolder::Logs => {
                        assert_eq!(table.log.folder.as_deref(), Some(target.as_path()));
                        assert_eq!(
                            table.log.clear,
                            deletes.then(|| old.join("logs")),
                            "{size:?} {name}: only Delete saves a clear"
                        );
                    }
                    StorageFolder::Crashes => {
                        assert_eq!(table.crash.folder.as_deref(), Some(target.as_path()));
                        assert_eq!(
                            table.crash.clear,
                            deletes.then(|| old.join("crashes")),
                            "{size:?} {name}: only Delete saves a clear"
                        );
                        assert!(table.crash_since.is_some(), "{name}: the cut-off is saved");
                        assert_eq!(
                            table.crash_from,
                            Some(old.join("crashes")),
                            "{name}: the folder the reports came from is saved"
                        );
                    }
                    _ => {
                        assert_eq!(table.move_settings_to.as_deref(), Some(target.as_path()));
                        assert!(table.move_settings_keep_mine, "{name}");
                    }
                }
                window.controller.lock().unwrap().undo_folder(row);
            }
        }
    }

    // The settings row's second question: its two buttons, Escape cancels.
    for size in [(1440, 900), (900, 600)] {
        let base = tempfile::tempdir().unwrap();
        let (window, config) = working_folder_window(base.path(), size);
        let app = &window.app;
        let shell = app.global::<Shell>();
        let held = base.path().join("held");
        fs::create_dir_all(&held).unwrap();
        fs::write(held.join("settings.toml"), "").unwrap();
        let button = |name: &str| {
            ElementQuery::from_root(app)
                .match_type_name("FFDialogFooter")
                .find_first()
                .expect("the footer")
                .query_descendants()
                .match_type_name("FFButton")
                .match_accessible_label(name)
                .find_first()
                .unwrap_or_else(|| panic!("no {name:?} button"))
        };
        for (name, keep_mine) in [("Use its settings", false), ("Keep my settings", true)] {
            {
                let mut controller = window.controller.lock().unwrap();
                controller.edit_folder(StorageFolder::Settings, &held.display().to_string());
                controller.commit_folder(StorageFolder::Settings);
            }
            focusforge_gui::bridge::push_storage_view(&window.app, &window.controller);
            window.click(&button("Move settings"));
            assert!(
                shell.get_folder_change_existing(),
                "{size:?}: the second question"
            );
            assert_eq!(shell.get_folder_change_row(), "settings");
            window.click(&button(name));
            assert_eq!(shell.get_folder_change_row(), "");
            let table = focusforge_gui::storage_settings::load(&config);
            assert_eq!(table.move_settings_to.as_deref(), Some(held.as_path()));
            assert_eq!(table.move_settings_keep_mine, keep_mine, "{name}");
            window
                .controller
                .lock()
                .unwrap()
                .undo_folder(StorageFolder::Settings);
        }
        {
            let mut controller = window.controller.lock().unwrap();
            controller.edit_folder(StorageFolder::Settings, &held.display().to_string());
            controller.commit_folder(StorageFolder::Settings);
        }
        focusforge_gui::bridge::push_storage_view(&window.app, &window.controller);
        window.click(&button("Move settings"));
        type_into(app, &slint::SharedString::from(Key::Escape));
        assert_eq!(
            shell.get_folder_change_row(),
            "",
            "{size:?}: Escape cancels"
        );
        assert_eq!(
            focusforge_gui::storage_settings::load(&config).move_settings_to,
            None
        );
    }

    let dialogs = ui_source("shell/dialogs.slint");
    for name in [
        "FFLogFolderChange",
        "FFCrashFolderChange",
        "FFSettingsMove",
        "FFSettingsExisting",
    ] {
        let block = dialogs
            .split(&format!("export component {name}"))
            .nth(1)
            .and_then(|rest| rest.split("\n}").next())
            .unwrap_or_else(|| panic!("no {name}"));
        assert!(block.contains("confirm-tooltip: @tr("), "{name}");
        assert!(!block.contains("tooltip: \"\""), "{name}: no empty tooltip");
        assert_eq!(
            block.contains("secondary-label"),
            block.contains("secondary-tooltip: @tr("),
            "{name}: a second button has its tooltip"
        );
    }
}

/// The tab is layout over shared components: its sections, rows, switch,
/// fields and note are the shared ones, and it styles nothing itself.
#[test]
fn performance_tab_composes_only_shared_components() {
    let tab = ui_source("shell/settings_modal/performance_tab.slint");
    for needle in [
        " Text {",
        "color:",
        "font-",
        "background",
        "border-",
        "Theme.status-",
        "Theme.text-",
        "Theme.surface-",
    ] {
        assert!(!tab.contains(needle), "the tab sets {needle:?}");
    }
    for shared in [
        "FFSettingsSection {",
        "FFSettingsRow {",
        "FFToggle {",
        "FFSizeField {",
        "FFErrorRow {",
        "FFMenuList {",
        "FFRowText {",
        "FFStatusText {",
    ] {
        assert!(tab.contains(shared), "the tab does not draw {shared}");
    }
    for gone in ["FFTextField {", "Host budget", "VRAM budget"] {
        assert!(!tab.contains(gone), "the tab still has {gone}");
    }
}

// --- Storage tab -----------------------------------------------------------

fn storage_window(controller: &SharedController) -> AppWindow {
    let app = app_at(1440, 900);
    focusforge_gui::bridge::push_storage_view(&app, controller);
    app.global::<Shell>().set_settings_open(true);
    app.global::<Shell>().set_settings_section("storage".into());
    app
}

fn storage_tab(app: &AppWindow) -> ElementHandle {
    ElementQuery::from_root(app)
        .match_descendants()
        .match_type_name("FFStorageTab")
        .find_first()
        .expect("no FFStorageTab element found")
}

/// The tab's row texts, top to bottom: each location's path, its suffix or
/// the unavailable word, then the action row's helper.
fn storage_row_texts(tab: &ElementHandle) -> Vec<String> {
    by_position(tab.query_descendants().match_type_name("FFRowText"))
        .iter()
        .map(|text| text.accessible_label().unwrap_or_default().to_string())
        .collect()
}

fn storage_button(tab: &ElementHandle) -> ElementHandle {
    let mut buttons = by_position(tab.query_descendants().match_type_name("FFButton"));
    assert_eq!(buttons.len(), 1, "the tab has exactly one button");
    buttons.remove(0)
}

fn storage_status_line(tab: &ElementHandle) -> String {
    let lines = by_position(tab.query_descendants().match_type_name("FFStatusText"));
    assert_eq!(lines.len(), 1, "the tab has exactly one status line");
    lines[0].accessible_label().unwrap_or_default().to_string()
}

/// The tab draws what the controller's view holds: the four locations, the
/// button's enabled state and the status line, and the button raises the
/// clear request only while enabled.
#[test]
fn storage_tab_shows_the_controller_view() {
    let root = tempfile::tempdir().unwrap();
    let config = root.path().join("shown-config");
    let data = root.path().join("shown-data");
    for dir in [&config, &data.join("logs"), &data.join("scratch")] {
        fs::create_dir_all(dir).unwrap();
    }
    fs::write(config.join("settings.toml"), "").unwrap();
    let mut controller = AppController::new();
    controller.install_recent(Vec::new(), config);
    controller.set_diagnostics_dirs(Some(data.clone()));
    controller.set_scratch_root_for_test(data.join("scratch"));

    let view = controller.storage_view();
    assert!(view.crashes.missing && !view.logs.missing && !view.scratch.missing);
    let shared: SharedController = std::sync::Arc::new(std::sync::Mutex::new(controller));
    let app = storage_window(&shared);
    let tab = storage_tab(&app);

    assert_eq!(
        storage_row_texts(&tab),
        ["Speeds up fusing a stack again."],
        "the four folders are fields, not row texts"
    );
    let state = app.global::<Shell>().get_storage();
    assert_eq!(
        state.working.text,
        data.join("scratch").display().to_string(),
        "the field shows the folder in use"
    );
    assert_eq!(state.logs.text, data.join("logs").display().to_string());
    assert_eq!(
        state.crashes.text,
        data.join("crashes").display().to_string()
    );
    assert_eq!(
        state.settings.text,
        view.row(StorageFolder::Settings).folder.as_str()
    );
    assert!(view.crashes.path.contains("shown-data") && view.crashes.path.ends_with("crashes"));
    let button = storage_button(&tab);
    assert_eq!(button.accessible_label().as_deref(), Some("Clear cache"));
    assert_eq!(button.accessible_enabled(), Some(true));
    assert_eq!(storage_status_line(&tab), "");

    let requested = std::rc::Rc::new(std::cell::Cell::new(0));
    app.global::<Shell>().on_storage_clear_requested({
        let requested = requested.clone();
        move || requested.set(requested.get() + 1)
    });
    button.mock_single_click(slint::platform::PointerEventButton::Left);
    assert_eq!(requested.get(), 1, "an enabled button asks for the clear");

    let mut state = app.global::<Shell>().get_storage();
    state.clear_enabled = false;
    state.status = "Not while fusing.".into();
    state.status_tone = "warning".into();
    app.global::<Shell>().set_storage(state);
    assert_eq!(button.accessible_enabled(), Some(false));
    assert_eq!(storage_status_line(&tab), "Not while fusing.");
    button.mock_single_click(slint::platform::PointerEventButton::Left);
    assert_eq!(requested.get(), 1, "a disabled button asks for nothing");
}

/// With no config or data directory the three fields stay empty and the
/// working folder keeps its path; a clear's result reaches the status line.
#[test]
fn storage_tab_shows_unresolved_locations_and_the_last_result() {
    let scratch = tempfile::tempdir().unwrap();
    let mut controller = AppController::new();
    controller.set_scratch_root_for_test(scratch.path().to_path_buf());
    controller.clear_stage_cache();
    let shared: SharedController = std::sync::Arc::new(std::sync::Mutex::new(controller));
    let app = storage_window(&shared);
    let tab = storage_tab(&app);

    assert_eq!(storage_row_texts(&tab), ["Speeds up fusing a stack again."]);
    let state = app.global::<Shell>().get_storage();
    assert_eq!(state.working.text, scratch.path().display().to_string());
    assert_eq!(
        (
            state.settings.text.as_str(),
            state.logs.text.as_str(),
            state.crashes.text.as_str()
        ),
        ("", "", ""),
        "a folder that did not resolve leaves its field empty"
    );
    assert_eq!(storage_status_line(&tab), "Cache cleared.");
    assert_eq!(
        app.global::<Shell>().get_storage().status_tone.as_str(),
        "success"
    );
}

/// The working folder's row is as tall as the other rows while its field has
/// no status line, and holds the line under the field when there is one.
#[test]
fn storage_working_folder_row_grows_to_hold_its_status_line() {
    let scratch = tempfile::tempdir().unwrap();
    let mut controller = AppController::new();
    controller.set_scratch_root_for_test(scratch.path().to_path_buf());
    let shared: SharedController = std::sync::Arc::new(std::sync::Mutex::new(controller));
    let app = storage_window(&shared);
    let tab = storage_tab(&app);
    let heights = |tab: &ElementHandle| -> Vec<f32> {
        by_position(tab.query_descendants().match_type_name("FFSettingsRow"))
            .iter()
            .map(|row| row.size().height)
            .collect()
    };

    let plain = heights(&tab);
    let working = *plain.last().expect("the working folder row");
    assert_eq!(
        working, 41.0,
        "40 px and its rule, like the other rows: {plain:?}"
    );

    let mut state = app.global::<Shell>().get_storage();
    state.working.status = "Type the full path of a folder.".into();
    state.working.status_tone = "failure".into();
    app.global::<Shell>().set_storage(state);
    let with_line = heights(&tab);
    assert_eq!(with_line.len(), plain.len());
    assert_eq!(with_line.last().copied(), Some(61.0), "{with_line:?}");
    assert_eq!(
        with_line[..with_line.len() - 1],
        plain[..plain.len() - 1],
        "the other rows keep their height"
    );
    let field = ElementQuery::from_root(&app)
        .match_descendants()
        .match_type_name("FFFolderField")
        .find_first()
        .expect("the working folder field");
    let row = by_position(tab.query_descendants().match_type_name("FFSettingsRow"))
        .pop()
        .unwrap();
    let (field_bottom, row_bottom) = (
        field.absolute_position().y + field.size().height,
        row.absolute_position().y + row.size().height,
    );
    assert!(
        field_bottom < row_bottom,
        "the field with its line ends inside the row: {field_bottom} < {row_bottom}"
    );
}

/// A window whose controller runs on `<base>/data/scratch` with the working
/// folder row's setting under `<base>/config`.
fn working_folder_window(base: &std::path::Path, size: (u32, u32)) -> (common::Headless, PathBuf) {
    let (config, data) = (base.join("config"), base.join("data"));
    let mut controller = AppController::new();
    controller.install_recent(Vec::new(), config.clone());
    controller.set_default_settings_folder(Some(config.clone()));
    controller.set_diagnostics_dirs(Some(data.clone()));
    controller.install_working_folder_in(Some(&config), Some(&data), false, false);
    let window = common::headless_at(controller, slint::PhysicalSize::new(size.0, size.1));
    (window, config)
}

/// Types `folder` into the working folder row's field and commits it, then
/// pushes the view as the bridge's forward does.
fn open_working_folder_dialog(window: &common::Headless, folder: &std::path::Path) {
    {
        let mut controller = window.controller.lock().unwrap();
        controller.edit_folder(StorageFolder::Working, &folder.display().to_string());
        controller.commit_folder(StorageFolder::Working);
    }
    focusforge_gui::bridge::push_storage_view(&window.app, &window.controller);
    assert_eq!(
        window.app.global::<Shell>().get_folder_change_row(),
        "working",
        "a good path opens the confirmation"
    );
}

// tier: synthetic; layer: GUI view
#[test]
fn working_folder_confirm_footer_fits_and_its_buttons_reach_the_controller() {
    use i_slint_backend_testing::ElementHandle;
    use slint::platform::Key;

    let rect = |element: &ElementHandle| {
        let (position, size) = (element.absolute_position(), element.size());
        (position.x, position.y, size.width, size.height)
    };
    let inside = |inner: (f32, f32, f32, f32), outer: (f32, f32, f32, f32)| {
        inner.0 >= outer.0
            && inner.1 >= outer.1
            && inner.0 + inner.2 <= outer.0 + outer.2
            && inner.1 + inner.3 <= outer.1 + outer.3
    };
    for size in [(1440, 900), (900, 600)] {
        let base = tempfile::tempdir().unwrap();
        let (window, config) = working_folder_window(base.path(), size);
        let app = &window.app;
        let saved = || focusforge_gui::storage_settings::load(&config).working;
        let root = PathBuf::from(
            window
                .controller
                .lock()
                .unwrap()
                .storage_view()
                .row(StorageFolder::Working)
                .folder
                .clone(),
        );
        let first = base.path().join("first");
        open_working_folder_dialog(&window, &first);
        let shell = app.global::<Shell>();
        assert_eq!(
            shell.get_folder_change_context(),
            first.display().to_string().as_str()
        );

        let panel = ElementQuery::from_root(app)
            .match_id("FFModalPanel::panel")
            .find_first()
            .expect("the open dialog's panel");
        let footer = ElementQuery::from_root(app)
            .match_type_name("FFDialogFooter")
            .find_first()
            .expect("the dialog's footer");
        let mut buttons = footer
            .query_descendants()
            .match_type_name("FFButton")
            .find_all();
        buttons.sort_by(|a, b| a.absolute_position().x.total_cmp(&b.absolute_position().x));
        let labels: Vec<_> = buttons
            .iter()
            .map(|button| button.accessible_label().unwrap_or_default().to_string())
            .collect();
        assert_eq!(
            labels,
            ["Cancel", "Keep old files", "Delete old files"],
            "{size:?}"
        );
        for (i, button) in buttons.iter().enumerate() {
            assert!(
                inside(rect(button), rect(&panel)),
                "{size:?}: button {i} in the panel"
            );
            let text = button
                .query_descendants()
                .match_type_name("Text")
                .find_first()
                .expect("the button's label");
            assert!(
                inside(rect(&text), rect(button)),
                "{size:?}: {} inside its button {:?} vs {:?}",
                labels[i],
                rect(&text),
                rect(button)
            );
            if let Some(next) = buttons.get(i + 1) {
                assert!(
                    rect(button).0 + rect(button).2 <= rect(next).0,
                    "{size:?}: no overlap"
                );
            }
        }

        // Return confirms nothing; Escape cancels.
        type_into(app, &slint::SharedString::from(Key::Return));
        assert_eq!(
            shell.get_folder_change_row(),
            "working",
            "Return changes nothing"
        );
        assert_eq!(saved().folder, None);
        type_into(app, &slint::SharedString::from(Key::Escape));
        assert_eq!(
            shell.get_folder_change_row(),
            "",
            "{size:?}: Escape cancels"
        );
        assert_eq!(saved().folder, None);

        // `Keep old files`, then `Delete old files`.
        open_working_folder_dialog(&window, &first);
        let button = |name: &str| {
            ElementQuery::from_root(app)
                .match_type_name("FFDialogFooter")
                .find_first()
                .expect("the footer")
                .query_descendants()
                .match_type_name("FFButton")
                .match_accessible_label(name)
                .find_first()
                .unwrap_or_else(|| panic!("no {name:?} button"))
        };
        window.click(&button("Keep old files"));
        assert_eq!(shell.get_folder_change_row(), "");
        assert_eq!(saved().folder.as_deref(), Some(first.as_path()));
        assert_eq!(saved().clear, None, "{size:?}: keep saves no clear");

        let second = base.path().join("second");
        open_working_folder_dialog(&window, &second);
        window.click(&button("Delete old files"));
        assert_eq!(shell.get_folder_change_row(), "");
        assert_eq!(saved().folder.as_deref(), Some(second.as_path()));
        assert_eq!(
            saved().clear.as_deref(),
            Some(root.as_path()),
            "{size:?}: delete saves it"
        );
    }

    let dialogs = ui_source("shell/dialogs.slint");
    let block = dialogs
        .split("export component FFWorkingFolderChange")
        .nth(1)
        .and_then(|rest| rest.split("\n}").next())
        .expect("the dialog component");
    assert!(
        block.contains("confirm-kind: \"danger\";"),
        "the delete button is danger"
    );
    for tooltip in ["secondary-tooltip: @tr(", "confirm-tooltip: @tr("] {
        assert!(block.contains(tooltip), "{tooltip}");
    }
    assert!(!block.contains("tooltip: \"\""), "no empty tooltip");
}

/// The tab is layout over shared components: its sections, path rows and
/// action row are the shared ones, and it styles nothing itself.
#[test]
fn storage_tab_composes_only_shared_components() {
    let tab = ui_source("shell/settings_modal/storage_tab.slint");
    for needle in [
        " Text {",
        "color:",
        "font-",
        "background",
        "border-",
        "Theme.status-",
        "Theme.text-",
        "Theme.surface-",
    ] {
        assert!(!tab.contains(needle), "the tab sets {needle:?}");
    }
    for shared in [
        "FFSettingsSection {",
        "FFSettingsRow {",
        "FFFolderField {",
        "FFSettingsActionRow {",
    ] {
        assert!(tab.contains(shared), "the tab does not draw {shared}");
    }
    for own in [
        "FFTextField {",
        "FFField {",
        "FFIconButton {",
        "FFStatusText {",
    ] {
        assert!(
            !tab.contains(own),
            "the working folder is the shared field, not {own}"
        );
    }
}

// tier: synthetic; layer: GUI view
#[test]
fn folder_inputs_share_one_component() {
    for (file, uses) in [
        ("shell/settings_modal/storage_tab.slint", 4),
        ("shell/dock/live_settings_panel.slint", 1),
        ("shell/rig_overlay.slint", 1),
        ("shell/settings_modal/diagnostics_panel.slint", 1),
    ] {
        let source = ui_source(file);
        assert_eq!(source.matches("FFFolderField {").count(), uses, "{file}");
        let block = &source[source.find("FFFolderField {").unwrap()..];
        let block = &block[..block.find("choose-requested").expect("the icon is wired")];
        assert!(
            block.contains("choose-name: @tr(") || block.contains("choose-name: Shell."),
            "{file}: the choose icon is named, so it has a tooltip"
        );
        for own in ["folder.svg", "folder-open.svg"] {
            assert!(
                !source.contains(own),
                "{file} draws its own {own} beside a field"
            );
        }
    }

    let rig = settings_escape::rig();
    rig.open_settings(focusforge_gui::SettingsSection::Diagnostics);
    focusforge_gui::bridge::push_diagnostics_view(&rig.app, &rig.controller);
    let field = one(&rig.app, "FFDiagnosticsPanel::dest-field");
    assert_eq!(field.type_name().as_deref(), Some("FFFolderField"));
    let tooltip = field
        .query_descendants()
        .match_predicate(|e| {
            e.accessible_label().as_deref() == Some("Choose the folder for the support file")
        })
        .find_first();
    assert!(tooltip.is_some(), "the choose icon carries its name");
}

fn press_key(app: &AppWindow, key: slint::platform::Key) {
    use slint::platform::WindowEvent;
    let text: slint::SharedString = key.into();
    app.window()
        .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
    app.window()
        .dispatch_event(WindowEvent::KeyReleased { text });
}

/// Clicking the switch asks for the opposite setting. Typing in a number
/// reports every accepted digit and commits nothing; leaving the number or
/// pressing Enter commits once each, and picking a unit reports it.
#[test]
fn performance_controls_report_to_their_callbacks() {
    if common::ran_in_child("shell::performance_controls_report_to_their_callbacks") {
        return;
    }
    use slint::platform::{Key, PointerEventButton, WindowEvent};

    let controller = AppController::new();
    let shared: SharedController = std::sync::Arc::new(std::sync::Mutex::new(controller));
    let app = performance_window(&shared);
    app.window()
        .dispatch_event(WindowEvent::WindowActiveChanged(true));
    let tab = performance_tab(&app);

    let toggled = std::rc::Rc::new(std::cell::RefCell::new(Vec::<bool>::new()));
    app.global::<Shell>().on_performance_gpu_toggled({
        let toggled = toggled.clone();
        move |on| toggled.borrow_mut().push(on)
    });
    let host_edits = std::rc::Rc::new(std::cell::RefCell::new(Vec::<String>::new()));
    app.global::<Shell>().on_performance_host_cap_edited({
        let edits = host_edits.clone();
        move |text| edits.borrow_mut().push(text.to_string())
    });
    let vram_edits = std::rc::Rc::new(std::cell::RefCell::new(Vec::<String>::new()));
    app.global::<Shell>().on_performance_vram_cap_edited({
        let edits = vram_edits.clone();
        move |text| edits.borrow_mut().push(text.to_string())
    });
    let commits = std::rc::Rc::new(std::cell::Cell::new(0));
    app.global::<Shell>().on_performance_cap_committed({
        let commits = commits.clone();
        move || commits.set(commits.get() + 1)
    });
    let host_units = std::rc::Rc::new(std::cell::RefCell::new(Vec::<String>::new()));
    app.global::<Shell>().on_performance_host_unit_selected({
        let units = host_units.clone();
        move |unit| units.borrow_mut().push(unit.to_string())
    });

    let before = performance_switch_is_on(&tab);
    tab.query_descendants()
        .match_id("FFToggle::area")
        .find_first()
        .expect("the switch has a touch area")
        .mock_single_click(PointerEventButton::Left);
    assert_eq!(*toggled.borrow(), [!before]);

    let inputs = performance_cap_inputs(&tab);
    let shown = inputs[0].accessible_value().unwrap_or_default();
    inputs[0].mock_single_click(PointerEventButton::Left);
    type_into(&app, "2G5");
    assert_eq!(
        *host_edits.borrow(),
        [format!("{shown}2"), format!("{shown}25")],
        "the letter is not accepted into the number"
    );
    slint::platform::update_timers_and_animations();
    assert_eq!(commits.get(), 0, "typing commits nothing");

    inputs[1].mock_single_click(PointerEventButton::Left);
    slint::platform::update_timers_and_animations();
    assert_eq!(commits.get(), 1, "leaving the host number commits once");
    type_into(&app, "5");
    assert_eq!(*vram_edits.borrow(), ["5"]);
    assert_eq!(commits.get(), 1, "typing commits nothing");
    press_key(&app, Key::Return);
    assert_eq!(commits.get(), 2, "Enter commits once");

    assert!(host_units.borrow().is_empty(), "no unit was picked yet");
    let mut state = app.global::<Shell>().get_performance();
    state.host_cap.unit_open = true;
    app.global::<Shell>().set_performance(state);
    open_unit_option(&tab, "GiB").mock_single_click(PointerEventButton::Left);
    assert_eq!(*host_units.borrow(), ["GiB"]);
}

/// Confirming a number the system cannot give clamps the row, and the field
/// shows the clamped value rather than the digits that were typed.
#[test]
fn cap_field_shows_the_clamped_value_after_an_edit() {
    use focusforge_gui::SettingsSection;
    use slint::platform::{Key, PointerEventButton};

    let rig = settings_escape::rig();
    rig.open_settings(SettingsSection::Performance);
    focusforge_gui::bridge::push_performance_view(&rig.app, &rig.controller);
    let tab = performance_tab(&rig.app);
    let host = performance_cap_inputs(&tab).remove(0);

    let shown = host.accessible_value().unwrap_or_default();
    host.mock_single_click(PointerEventButton::Left);
    type_into(&rig.app, "99999999");
    assert_eq!(
        host.accessible_value().as_deref(),
        Some(format!("{shown}99999999").as_str())
    );
    press_key(&rig.app, Key::Return);

    let view = rig.controller.lock().unwrap().performance_view();
    assert_ne!(view.host_cap.text, "99999999", "the number was clamped");
    assert_eq!(view.host_cap.limit.key, TextKey::MemoryMaxPossible);
    assert_eq!(
        host.accessible_value().as_deref(),
        Some(view.host_cap.text.as_str()),
        "the field shows the view's number, not the typed digits"
    );
    let lines: Vec<String> = by_position(
        tab.query_descendants()
            .match_type_name("FFErrorRow")
            .match_descendants()
            .match_accessible_role(AccessibleRole::Text),
    )
    .iter()
    .map(|line| line.accessible_label().unwrap_or_default().to_string())
    .collect();
    assert_eq!(
        lines,
        [english(&view.host_cap.limit)],
        "the line names the maximum"
    );
}

/// A unit picked while a typed number is unconfirmed commits it in that unit;
/// a clamp there shows the clamped value in the field too.
#[test]
fn cap_field_shows_the_clamped_value_after_a_unit_pick() {
    use focusforge_gui::SettingsSection;
    use slint::platform::PointerEventButton;

    let rig = settings_escape::rig();
    rig.open_settings(SettingsSection::Performance);
    focusforge_gui::bridge::push_performance_view(&rig.app, &rig.controller);
    let tab = performance_tab(&rig.app);
    let host = performance_cap_inputs(&tab).remove(0);

    host.mock_single_click(PointerEventButton::Left);
    type_into(&rig.app, "99999999");
    rig.controller.lock().unwrap().toggle_host_unit_list();
    focusforge_gui::bridge::push_performance_view(&rig.app, &rig.controller);
    open_unit_option(&tab, "GiB").mock_single_click(PointerEventButton::Left);

    let view = rig.controller.lock().unwrap().performance_view();
    assert_eq!(view.host_cap.limit.key, TextKey::MemoryMaxPossible);
    assert_eq!(
        host.accessible_value().as_deref(),
        Some(view.host_cap.text.as_str()),
        "the field shows the view's number, not the typed digits"
    );
}

/// A cap entry longer than the field scrolls to keep the cursor in view,
/// and moving the cursor to the start brings the start back.
#[test]
fn performance_cap_entry_scrolls_to_follow_the_cursor() {
    use slint::platform::{Key, WindowEvent};

    let controller: SharedController =
        std::sync::Arc::new(std::sync::Mutex::new(AppController::new()));
    let app = app_at(1440, 900);
    let _installed = focusforge_gui::bridge::install(
        &app,
        controller.clone(),
        common::empty_canvas(),
        std::rc::Rc::new(std::cell::RefCell::new(None)),
    );
    app.global::<Shell>().set_settings_open(true);
    app.global::<Shell>()
        .set_settings_section("performance".into());
    focusforge_gui::bridge::push_performance_view(&app, &controller);
    let tab = performance_tab(&app);

    for field in 0..2 {
        performance_cap_inputs(&tab)[field]
            .mock_single_click(slint::platform::PointerEventButton::Left);
        let rest = performance_cap_inputs(&tab)[field].absolute_position().x;

        type_into(&app, "12345");
        assert_eq!(
            performance_cap_inputs(&tab)[field].absolute_position().x,
            rest,
            "field {field}: a short entry does not scroll"
        );

        type_into(&app, &"1234567890".repeat(4));
        let scrolled = performance_cap_inputs(&tab)[field].absolute_position().x;
        assert!(
            scrolled < rest - 20.0,
            "field {field}: a long entry scrolls left, rest {rest}, now {scrolled}"
        );

        // Plain Home moves no cursor on Apple platforms; the Control/Command
        // chord with Left reaches the start of this one-word entry on all.
        for key in [Key::Control, Key::LeftArrow] {
            app.window()
                .dispatch_event(WindowEvent::KeyPressed { text: key.into() });
        }
        for key in [Key::LeftArrow, Key::Control] {
            app.window()
                .dispatch_event(WindowEvent::KeyReleased { text: key.into() });
        }
        assert_eq!(
            performance_cap_inputs(&tab)[field].absolute_position().x,
            rest,
            "field {field}: the start-of-entry chord shows the start of the entry again"
        );
    }
}

/// Each cap field follows its cursor through a long entry: the cursor at the
/// end sits 4 px inside the field's right edge, the text never moves right of
/// its origin, and the cursor back at the start shows the start.
#[test]
fn performance_cap_field_scrolls_to_keep_the_cursor_visible() {
    use focusforge_gui::SettingsSection;
    use slint::platform::PointerEventButton;

    let rig = settings_escape::rig();
    rig.open_settings(SettingsSection::Performance);
    focusforge_gui::bridge::push_performance_view(&rig.app, &rig.controller);
    let tab = performance_tab(&rig.app);
    let cap_field = |index: usize| {
        by_position(tab.query_descendants().match_type_name("FFTextField")).remove(index)
    };

    for index in 0..2 {
        performance_cap_inputs(&tab)[index].mock_single_click(PointerEventButton::Left);
        common::assert_field_follows_cursor(&rig.app, &|| cap_field(index));
    }
}

/// The "Save to" field follows its cursor through a path longer than the
/// field.
#[test]
fn diagnostics_destination_field_scrolls_to_keep_cursor_visible() {
    use focusforge_gui::SettingsSection;

    let rig = settings_escape::rig();
    rig.open_settings(SettingsSection::Diagnostics);
    focusforge_gui::bridge::push_diagnostics_view(&rig.app, &rig.controller);
    rig.click_element("FFDiagnosticsPanel::dest-field");
    common::assert_field_follows_cursor(&rig.app, &|| {
        one(&rig.app, "FFDiagnosticsPanel::dest-field")
            .query_descendants()
            .match_type_name("FFTextField")
            .find_first()
            .expect("the Save to text field")
    });
}

/// One Live stack list's scrollbar callbacks and `viewport-y`, as the window
/// exposes them.
struct LiveScroll {
    name: &'static str,
    pointer: fn(&AppWindow, i32, f32, f32, f32, f32),
    dragged: fn(&AppWindow, f32, f32, f32),
    viewport_y: fn(&AppWindow) -> f32,
}

const LIVE_SCROLLS: [LiveScroll; 4] = [
    LiveScroll {
        name: "Live settings",
        pointer: |app: &AppWindow, kind, y, cy, ch, vh| {
            app.global::<Shell>()
                .invoke_live_settings_scrollbar_pointer(kind, y, cy, ch, vh)
        },
        dragged: |app: &AppWindow, y, ch, vh| {
            app.global::<Shell>()
                .invoke_live_settings_scrollbar_dragged(y, ch, vh)
        },
        viewport_y: |app: &AppWindow| app.global::<Shell>().get_live_settings_viewport_y(),
    },
    LiveScroll {
        name: "Live frames",
        pointer: |app: &AppWindow, kind, y, cy, ch, vh| {
            app.global::<Shell>()
                .invoke_live_frames_scrollbar_pointer(kind, y, cy, ch, vh)
        },
        dragged: |app: &AppWindow, y, ch, vh| {
            app.global::<Shell>()
                .invoke_live_frames_scrollbar_dragged(y, ch, vh)
        },
        viewport_y: |app: &AppWindow| app.global::<Shell>().get_live_frames_viewport_y(),
    },
    LiveScroll {
        name: "run gaps",
        pointer: |app: &AppWindow, kind, y, cy, ch, vh| {
            app.global::<Shell>()
                .invoke_live_run_gaps_scrollbar_pointer(kind, y, cy, ch, vh)
        },
        dragged: |app: &AppWindow, y, ch, vh| {
            app.global::<Shell>()
                .invoke_live_run_gaps_scrollbar_dragged(y, ch, vh)
        },
        viewport_y: |app: &AppWindow| app.global::<Shell>().get_live_run_gaps_viewport_y(),
    },
    LiveScroll {
        name: "run positions",
        pointer: |app: &AppWindow, kind, y, cy, ch, vh| {
            app.global::<Shell>()
                .invoke_live_run_positions_scrollbar_pointer(kind, y, cy, ch, vh)
        },
        dragged: |app: &AppWindow, y, ch, vh| {
            app.global::<Shell>()
                .invoke_live_run_positions_scrollbar_dragged(y, ch, vh)
        },
        viewport_y: |app: &AppWindow| app.global::<Shell>().get_live_run_positions_viewport_y(),
    },
];

/// A press and drag on one Live list's scrollbar moves that list and no
/// other: the thumb press grabs without jumping, the bare-track press centres
/// the thumb, the drag follows it and clamps at both ends.
#[test]
fn live_lists_scrollbar_moves_only_its_own_list() {
    let (content, viewport) = (930.0_f32, 460.0_f32);
    let max = content - viewport;
    let thumb = (viewport * viewport / content).max(16.0);
    for (index, live) in LIVE_SCROLLS.iter().enumerate() {
        let app = app_at(1440, 900);
        let _installed = focusforge_gui::bridge::install(
            &app,
            std::sync::Arc::new(std::sync::Mutex::new(AppController::new())),
            common::empty_canvas(),
            std::rc::Rc::new(std::cell::RefCell::new(None)),
        );
        let offsets = || LIVE_SCROLLS.each_ref().map(|list| -(list.viewport_y)(&app));
        let only_here = |offset: f32, what: &str| {
            let mut expected = [0.0; 4];
            expected[index] = offset;
            for (i, (got, want)) in offsets().iter().zip(expected).enumerate() {
                assert!(
                    (got - want).abs() < 1e-3,
                    "{}: {what}: {} sits at {got}, expected {want}",
                    live.name,
                    LIVE_SCROLLS[i].name
                );
            }
        };
        let (down, up) = (0, 1);

        (live.pointer)(&app, down, thumb / 2.0, 0.0, content, viewport);
        only_here(0.0, "a thumb press does not jump");
        (live.dragged)(&app, thumb / 2.0 + 40.0, content, viewport);
        only_here(40.0 * content / viewport, "a thumb drag");
        (live.pointer)(&app, up, thumb / 2.0 + 40.0, 0.0, content, viewport);
        (live.dragged)(&app, thumb / 2.0 + 80.0, content, viewport);
        only_here(40.0 * content / viewport, "a drag after the release");

        let track = viewport - 10.0;
        let current = offsets()[index];
        (live.pointer)(&app, down, track, -current, content, viewport);
        only_here(
            ((track - thumb / 2.0) * content / viewport).clamp(0.0, max),
            "a bare-track press centres the thumb",
        );
        (live.dragged)(&app, -500.0, content, viewport);
        only_here(0.0, "a drag above the track clamps at the top");
        (live.dragged)(&app, 5000.0, content, viewport);
        only_here(max, "a drag below the track clamps at the end");
    }
}

/// Resizes the window, lays `pane` out and runs the `changed` handlers.
fn resize_and_settle(app: &AppWindow, height: u32, pane: &str) {
    app.window()
        .set_size(slint::PhysicalSize::new(1440, height));
    rect(app, pane);
    slint::platform::update_timers_and_animations();
}

#[test]
fn live_settings_pane_reclamps_when_the_window_grows() {
    const PANE: &str = "FFLiveSettingsPanel::scroller";
    let app = app_at(1440, 600);
    let shell = app.global::<Shell>();
    shell.set_show_empty_state(false);
    shell.set_live_stack_selected(true);
    shell.set_dock_tab("settings".into());
    let end = || (rect(&app, PANE).3 - rect(&app, "FFLiveSettingsPanel::sections").3).min(0.0);
    resize_and_settle(&app, 600, PANE);
    let before = end();
    shell.set_live_settings_viewport_y(before);
    slint::platform::update_timers_and_animations();

    resize_and_settle(&app, 700, PANE);
    let grown = end();
    assert!(before < grown && grown < 0.0, "{before} then {grown}");
    let got = shell.get_live_settings_viewport_y();
    assert!((got - grown).abs() < EPS, "grown: {got}, expected {grown}");

    resize_and_settle(&app, 2000, PANE);
    assert_eq!(shell.get_live_settings_viewport_y(), 0.0);
}

#[test]
fn live_frames_list_reclamps_when_the_window_grows() {
    const PANE: &str = "FFImagesPanel::list";
    const CONTENT: f32 = 900.0;
    // A Live frames list scrolled `short` of its end.
    let scrolled_short = |short: f32| {
        let app = app_at(1440, 700);
        let shell = app.global::<Shell>();
        shell.set_show_empty_state(false);
        shell.set_live_stack_selected(true);
        shell.set_dock_tab("images".into());
        shell.set_live_frames(slint::ModelRc::new(slint::VecModel::from(vec![
            focusforge_gui::ImageRowView::default(),
        ])));
        shell.set_live_frames_content_height(CONTENT);
        resize_and_settle(&app, 700, PANE);
        let offset = rect(&app, PANE).3 - CONTENT + short;
        assert!(offset < 0.0, "the list scrolls: {offset}");
        shell.set_live_frames_viewport_y(offset);
        slint::platform::update_timers_and_animations();
        assert!(!shell.get_live_frames_at_end(), "scrolled off the end");
        (app, offset)
    };

    let (app, _) = scrolled_short(40.0);
    resize_and_settle(&app, 800, PANE);
    let shell = app.global::<Shell>();
    let end = rect(&app, PANE).3 - CONTENT;
    assert!(end < 0.0, "the grown list still scrolls: {end}");
    let got = shell.get_live_frames_viewport_y();
    assert!((got - end).abs() < EPS, "grown: {got}, expected {end}");
    assert!(shell.get_live_frames_at_end(), "back at the end");

    let (app, offset) = scrolled_short(300.0);
    resize_and_settle(&app, 800, PANE);
    let shell = app.global::<Shell>();
    assert_eq!(shell.get_live_frames_viewport_y(), offset);
    assert!(!shell.get_live_frames_at_end());

    resize_and_settle(&app, 2000, PANE);
    assert_eq!(shell.get_live_frames_viewport_y(), 0.0);
    assert!(shell.get_live_frames_at_end());
}

// --- About tab -------------------------------------------------------------

const ABOUT_TERMS: &str = "Additional terms under GPLv3 section 7 apply; see the NOTICE file.";
const ABOUT_REDISTRIBUTE: &str = "FocusForge is free software: you can redistribute it and/or modify it under the terms of the GNU General Public License as published by the Free Software Foundation, version 3 of the License.";
const ABOUT_WARRANTY: &str =
    "This program comes with ABSOLUTELY NO WARRANTY. See the LICENSE file.";

fn about_window() -> AppWindow {
    let app = app_at(1440, 900);
    focusforge_gui::bridge::push_about_view(&app);
    app.global::<Shell>().set_settings_open(true);
    app.global::<Shell>().set_settings_section("about".into());
    app
}

/// The text the About tab draws, one string per line of the tab: a row is its
/// label and value joined by ` | `, a heading or paragraph stands alone.
fn about_rows(app: &AppWindow) -> Vec<String> {
    let tab = ElementQuery::from_root(app)
        .match_descendants()
        .match_type_name("FFAboutTab")
        .find_first()
        .expect("no FFAboutTab element found");
    let mut texts: Vec<(f32, f32, String)> = Vec::new();
    for handle in tab
        .query_descendants()
        .match_accessible_role(AccessibleRole::Text)
        .find_all()
    {
        let pos = handle.absolute_position();
        if texts.iter().all(|(x, y, _)| (*x, *y) != (pos.x, pos.y)) {
            let label = handle.accessible_label().unwrap_or_default().to_string();
            texts.push((pos.x, pos.y, label));
        }
    }
    texts.sort_by(|a, b| a.1.total_cmp(&b.1));
    let mut lines: Vec<(f32, Vec<(f32, String)>)> = Vec::new();
    for (x, y, label) in texts {
        match lines.last_mut() {
            Some((top, line)) if y - *top < 8.0 => line.push((x, label)),
            _ => lines.push((y, vec![(x, label)])),
        }
    }
    lines
        .into_iter()
        .map(|(_, mut line)| {
            line.sort_by(|a, b| a.0.total_cmp(&b.0));
            line.into_iter()
                .map(|(_, label)| label)
                .collect::<Vec<_>>()
                .join(" | ")
        })
        .collect()
}

/// The version and the source come from the build, the licence and the notice
/// are fixed text; a state set from outside is drawn as given, so neither
/// build value is a literal in the tab.
#[test]
fn about_tab_shows_the_build_metadata() {
    let app = about_window();
    let version = env!("CARGO_PKG_VERSION");

    let rows = about_rows(&app);
    let (source_row, rest) = rows.split_last().expect("the tab draws rows");
    let source = source_row
        .strip_prefix("Source | ")
        .expect("the last row is Source");
    assert!(!source.is_empty());
    assert_eq!(
        format!("https://{source}"),
        env!("CARGO_PKG_REPOSITORY"),
        "the source is the repository without its scheme"
    );
    let notice = |version: &str| -> Vec<String> {
        let mut rows = about_rows_around(version, "", &[]);
        rows.extend(
            [
                "Copyright © 2026 Johannes Sood",
                ABOUT_TERMS,
                ABOUT_REDISTRIBUTE,
                ABOUT_WARRANTY,
            ]
            .map(String::from),
        );
        rows
    };
    assert_eq!(rest, notice(version));

    app.global::<Shell>().set_about(focusforge_gui::AboutState {
        version: "9.9.9".into(),
        source: "example.org/x".into(),
    });
    let rows = about_rows(&app);
    let (source_row, rest) = rows.split_last().unwrap();
    assert_eq!(source_row, "Source | example.org/x");
    assert_eq!(rest, notice("9.9.9"));
}

/// With no update result, failure or save error shown, the tab's content (its
/// last section plus the bottom inset) is shorter than its viewport in every
/// window language, so the pane cannot be scrolled.
// tier: synthetic; layer: GUI view
#[test]
fn about_tab_fits_the_settings_window_without_scrolling() {
    const BOTTOM_INSET: f32 = 16.0;
    common::init_window_backend();
    let mut too_tall = Vec::new();
    for language in ["en", "de", "fr", "es", "it"] {
        focusforge_gui::window_language::apply(Some(language));
        let app = about_window();
        let (_, top, _, viewport) = rect(&app, "FFAboutTab::scroller");
        let tab = ElementQuery::from_root(&app)
            .match_descendants()
            .match_type_name("FFAboutTab")
            .find_first()
            .expect("no FFAboutTab element found");
        let bottom = tab
            .query_descendants()
            .match_type_name("FFSettingsSection")
            .find_all()
            .iter()
            .map(|section| section.absolute_position().y + section.size().height)
            .fold(f32::MIN, f32::max);
        let content = bottom + BOTTOM_INSET - top;
        if content + 1.0 > viewport {
            too_tall.push(format!(
                "{language}: {content} px in a {viewport} px viewport"
            ));
        }
    }
    focusforge_gui::window_language::apply(Some("en"));
    assert!(
        too_tall.is_empty(),
        "the About tab's content is taller than its viewport in {too_tall:?}"
    );
}

/// The rows from the top of the tab through the Notice heading: the Check now
/// row (an empty label and value column around its button), its status line,
/// then `result`. A heading row carries the empty slots of its count and note.
fn about_rows_around(version: &str, status: &str, result: &[&str]) -> Vec<String> {
    let mut rows: Vec<String> = [
        "FocusForge |  | ",
        &format!("Version | {version}"),
        "License | GPL-3.0-only",
        "Updates |  | ",
        "Check for updates at start",
        " |  | Check now",
        status,
    ]
    .map(String::from)
    .into();
    rows.extend(result.iter().map(|row| row.to_string()));
    rows.push("Notice |  | ".into());
    rows
}

/// The spinners inside the About tab.
fn spinners(app: &AppWindow) -> usize {
    let tab = ElementQuery::from_root(app)
        .match_descendants()
        .match_type_name("FFAboutTab")
        .find_first()
        .expect("no FFAboutTab element found");
    tab.query_descendants()
        .match_type_name("FFSpinner")
        .find_all()
        .len()
}

/// The update controls draw what the controller's state says: the status slot
/// and the spinner while checking, the two-line result row for a newer
/// version, one line for a failure, and the save error with its follow-up.
#[test]
fn about_tab_draws_the_update_states() {
    use focusforge_gui::UpdateControlsState;
    let version = env!("CARGO_PKG_VERSION");
    let app = about_window();
    // Rows below the viewport are not drawn, so a state's rows are read down
    // to the Notice heading, which every state keeps in view.
    let draw = |state: UpdateControlsState| {
        app.global::<Shell>().set_update_controls(state);
        let mut rows = about_rows(&app);
        let notice = rows.iter().position(|row| row == "Notice |  | ").unwrap();
        rows.truncate(notice + 1);
        rows
    };
    let idle = UpdateControlsState {
        check_on_start: true,
        check_enabled: true,
        status_tone: "none".into(),
        ..Default::default()
    };

    assert_eq!(draw(idle.clone()), about_rows_around(version, "", &[]));
    assert_eq!(spinners(&app), 0, "idle");

    let checking = draw(UpdateControlsState {
        checking: true,
        check_enabled: false,
        status: "Checking for updates…".into(),
        ..idle.clone()
    });
    assert_eq!(
        checking,
        about_rows_around(version, "Checking for updates…", &[])
    );
    assert_eq!(spinners(&app), 1, "checking");

    let up_to_date = draw(UpdateControlsState {
        status: "FocusForge is up to date.".into(),
        status_tone: "success".into(),
        ..idle.clone()
    });
    assert_eq!(
        up_to_date,
        about_rows_around(version, "FocusForge is up to date.", &[])
    );
    assert_eq!(spinners(&app), 0, "up to date");

    let newer = draw(UpdateControlsState {
        result_text: "FocusForge 999.0.0 is available.".into(),
        skip_enabled: true,
        ..idle.clone()
    });
    assert_eq!(
        newer,
        about_rows_around(
            version,
            "",
            &[
                "FocusForge 999.0.0 is available.",
                "Open download page | Skip this version"
            ]
        ),
        "the result is two lines: the text, then the link beside the Skip button"
    );
    assert_eq!(spinners(&app), 0, "newer");

    let failed = draw(UpdateControlsState {
        failure: "Couldn't check for updates: connection refused".into(),
        ..idle.clone()
    });
    assert_eq!(
        failed,
        about_rows_around(
            version,
            "",
            &["Couldn't check for updates: connection refused"]
        ),
        "the failure is one line"
    );
    assert_eq!(spinners(&app), 0, "failed");

    let save_error = draw(UpdateControlsState {
        save_error: "Couldn't save settings.toml: not valid TOML".into(),
        ..idle
    });
    assert_eq!(
        save_error,
        about_rows_around(
            version,
            "",
            &[
                "Couldn't save settings.toml: not valid TOML",
                "Applies until you quit."
            ]
        )
    );
    assert_eq!(spinners(&app), 0, "save error");

    // The longest state overflows the viewport; scrolled to the end, Source
    // is still the last row.
    let tab = ElementQuery::from_root(&app)
        .match_descendants()
        .match_type_name("FFAboutTab")
        .find_first()
        .expect("no FFAboutTab element found");
    let (pos, size) = (tab.absolute_position(), tab.size());
    app.window()
        .dispatch_event(slint::platform::WindowEvent::PointerScrolled {
            position: slint::LogicalPosition::new(
                pos.x + size.width / 2.0,
                pos.y + size.height / 2.0,
            ),
            delta_x: 0.0,
            delta_y: -400.0,
        });
    let rows = about_rows(&app);
    let last = rows.last().expect("the tab draws rows");
    assert!(last.starts_with("Source | "), "{last:?}");
}

/// The tab is layout over shared components: its sections, rows and texts are
/// the shared ones, and it styles nothing itself.
#[test]
fn about_tab_composes_only_shared_components() {
    let tab = ui_source("shell/settings_modal/about_tab.slint");
    for needle in [
        " Text {",
        "color:",
        "font-",
        "background",
        "border-",
        "Theme.status-",
        "Theme.text-",
        "Theme.surface-",
    ] {
        assert!(!tab.contains(needle), "the tab sets {needle:?}");
    }
    for shared in [
        "FFSettingsSection {",
        "FFSettingsRow {",
        "FFRowText {",
        "FFSettingsActionRow {",
        "FFToggle {",
        "FFLinkText {",
        "FFScrollbar {",
        "Flickable {",
    ] {
        assert!(tab.contains(shared), "the tab does not draw {shared}");
    }
}

fn string_model(items: &[&str]) -> slint::ModelRc<slint::SharedString> {
    let items: Vec<slint::SharedString> = items.iter().map(|s| (*s).into()).collect();
    slint::ModelRc::new(slint::VecModel::from(items))
}

fn all(app: &AppWindow, id: &str) -> Vec<ElementHandle> {
    ElementQuery::from_root(app).match_id(id).find_all()
}

fn one(app: &AppWindow, id: &str) -> ElementHandle {
    let mut found = all(app, id);
    assert_eq!(found.len(), 1, "exactly one {id}");
    found.remove(0)
}

/// The label and checked state of every segment under each `FFSegmented`.
fn segment_rows(app: &AppWindow) -> Vec<Vec<(String, Option<bool>)>> {
    all(app, "FFSegmented::root")
        .iter()
        .map(|row| {
            row.query_descendants()
                .match_id("FFSegmented::segment")
                .find_all()
                .iter()
                .inspect(|s| {
                    assert_eq!(s.accessible_role(), Some(AccessibleRole::Button));
                    assert_eq!(s.accessible_enabled(), Some(true));
                })
                .map(|s| {
                    (
                        s.accessible_label().unwrap().to_string(),
                        s.accessible_checked(),
                    )
                })
                .collect()
        })
        .collect()
}

/// Each segment of an `FFSegmented` is a button carrying its label, and only
/// the selected one reports checked.
#[test]
fn segmented_segments_are_labelled_buttons() {
    let app = app_at(1440, 900);
    app.global::<Shell>().set_editor_enabled(true);
    app.global::<Shell>().set_export_open(true);
    app.global::<Shell>()
        .set_export_format_segments(string_model(&["TIFF", "PNG", "JPEG"]));
    app.global::<Shell>()
        .set_export_format_selected("JPEG".into());
    let row = |id: &str, choices: &[&str], selected: &str| focusforge_gui::ExportRowView {
        id: id.into(),
        choices: string_model(choices),
        value_text: selected.into(),
        selected: selected.into(),
        ..Default::default()
    };
    app.global::<Shell>().set_export_rows(
        std::rc::Rc::new(slint::VecModel::from(vec![
            row("quality", &[], "90"),
            row("chroma", &["4:4:4", "4:2:0"], "4:2:0"),
        ]))
        .into(),
    );
    app.global::<Shell>().set_export_slider_group(true);

    let mark = |label: &str, selected: &str| (label.to_string(), Some(label == selected));
    assert_eq!(
        segment_rows(&app),
        [
            ["Stacking", "Editor"].map(|l| mark(l, "Stacking")).to_vec(),
            ["TIFF", "PNG", "JPEG"].map(|l| mark(l, "JPEG")).to_vec(),
            ["4:4:4", "4:2:0"].map(|l| mark(l, "4:2:0")).to_vec(),
        ]
    );
    let window_wide: Vec<_> = all(&app, "FFSegmented::segment")
        .iter()
        .map(|s| s.accessible_label().unwrap().to_string())
        .collect();
    assert_eq!(
        window_wide,
        [
            "Stacking", "Editor", "TIFF", "PNG", "JPEG", "4:4:4", "4:2:0"
        ]
    );

    app.global::<Shell>()
        .set_export_format_selected("TIFF".into());
    assert_eq!(
        segment_rows(&app)[1],
        ["TIFF", "PNG", "JPEG"].map(|l| mark(l, "TIFF")).to_vec()
    );
}

/// Icon-only buttons in the bottom bar and the settings window carry a name.
#[test]
fn zoom_and_settings_close_are_labelled_buttons() {
    let app = app_at(1440, 900);
    app.global::<Shell>().set_project_loaded(true);
    app.global::<Shell>().set_settings_open(true);
    for (id, label) in [
        ("FFZoomCluster::zoom-out", "Zoom out"),
        ("FFZoomCluster::zoom-in", "Zoom in"),
        ("FFSettingsModal::close", "Close settings"),
    ] {
        let button = one(&app, id);
        assert_eq!(
            button.accessible_role(),
            Some(AccessibleRole::Button),
            "{id}"
        );
        assert_eq!(button.accessible_label().as_deref(), Some(label), "{id}");
    }
}

/// The toolbar's undo and redo are addressed by their own ids and follow the
/// history; the pipette is a chip found by its label and follows the chip's
/// active state.
#[test]
fn editor_undo_redo_are_labelled_buttons() {
    let app = app_at(1440, 900);
    app.global::<Shell>().set_show_empty_state(false);
    app.global::<Shell>().set_mode("editor".into());
    let state = |id: &str| {
        let button = one(&app, &format!("FFEditorToolbar::{id}"));
        assert_eq!(button.accessible_role(), Some(AccessibleRole::Button));
        (
            button.accessible_label().unwrap().to_string(),
            button.accessible_enabled(),
            button.accessible_checked(),
        )
    };
    let pipette = |app: &AppWindow| chip_body(app, "Pipette").accessible_checked();
    let chips = |picking: bool| {
        vec![
            chip_view("Brush", "Normal", true, !picking),
            chip_view("Pipette", "", false, picking),
        ]
    };

    app.global::<Shell>().set_can_undo(false);
    app.global::<Shell>().set_can_redo(true);
    set_chips(&app, chips(false));
    assert_eq!(state("undo"), ("Undo".into(), Some(false), Some(false)));
    assert_eq!(state("redo"), ("Redo".into(), Some(true), Some(false)));
    assert_eq!(pipette(&app), Some(false));

    app.global::<Shell>().set_can_undo(true);
    app.global::<Shell>().set_can_redo(false);
    set_chips(&app, chips(true));
    assert_eq!(state("undo").1, Some(true));
    assert_eq!(state("redo").1, Some(false));
    assert_eq!(pipette(&app), Some(true));
}

fn move_pointer(app: &AppWindow, position: slint::LogicalPosition) {
    app.window()
        .dispatch_event(slint::platform::WindowEvent::PointerMoved { position });
}

/// Moves the pointer to the centre of match `index` of `id`.
fn hover(app: &AppWindow, id: &str, index: usize) {
    let handle = all(app, id).remove(index);
    let (pos, size) = (handle.absolute_position(), handle.size());
    move_pointer(
        app,
        slint::LogicalPosition::new(pos.x + size.width / 2.0, pos.y + size.height / 2.0),
    );
}

fn assert_button(handle: &ElementHandle, label: &str) {
    assert_eq!(handle.accessible_role(), Some(AccessibleRole::Button));
    assert_eq!(handle.accessible_label().as_deref(), Some(label));
    assert_eq!(handle.accessible_enabled(), Some(true), "{label}");
}

/// The trash and the close glyph exist only under the pointer, and then
/// only on a deletable row or an opened card.
#[test]
fn hover_only_controls_appear_with_id_only_under_the_pointer() {
    let app = app_at(1440, 900);
    app.global::<Shell>().set_show_empty_state(false);
    app.global::<Shell>().set_project_loaded(true);
    let rows = |deletable: bool, count: usize| {
        let row = |i: usize| focusforge_gui::CheckpointEntryView {
            kind: "row".into(),
            algorithm: "Pyramid".into(),
            time_text: "10:00".into(),
            top: common::geometry_px("checkpoint-row-height") * i as f32,
            deletable,
            ..Default::default()
        };
        std::rc::Rc::new(slint::VecModel::from(
            (0..count).map(row).collect::<Vec<_>>(),
        ))
    };
    let away = slint::LogicalPosition::new(4.0, 4.0);

    app.global::<Shell>()
        .set_checkpoint_rows(rows(true, 2).into());
    app.global::<Shell>()
        .set_checkpoint_content_height(2.0 * common::geometry_px("checkpoint-row-height"));
    assert!(all(&app, "FFCheckpointRow::trash").is_empty());
    hover(&app, "FFCheckpointRow::area", 1);
    let trash = all(&app, "FFCheckpointRow::trash");
    assert_eq!(trash.len(), 1);
    assert_button(&trash[0], "Delete checkpoint");
    let row = all(&app, "FFCheckpointRow::area").remove(1);
    assert!(
        trash[0].absolute_position().y >= row.absolute_position().y,
        "the trash belongs to the hovered row, not the first"
    );
    move_pointer(&app, away);
    assert!(all(&app, "FFCheckpointRow::trash").is_empty());

    app.global::<Shell>()
        .set_checkpoint_rows(rows(false, 1).into());
    app.global::<Shell>()
        .set_checkpoint_content_height(common::geometry_px("checkpoint-row-height"));
    hover(&app, "FFCheckpointRow::area", 0);
    assert!(
        all(&app, "FFCheckpointRow::trash").is_empty(),
        "a lone row offers no delete"
    );
    move_pointer(&app, away);

    app.global::<Shell>().set_projects_overlay_open(true);
    let card = |opened: bool| focusforge_gui::ProjectCardView {
        kind: "open".into(),
        opened,
        project_name: "demo".into(),
        ..Default::default()
    };
    app.global::<Shell>().set_gallery_content_height(300.0);
    app.global::<Shell>()
        .set_project_cards(std::rc::Rc::new(slint::VecModel::from(vec![card(true)])).into());
    common::settle_slide();
    assert!(all(&app, "FFProjectCard::close").is_empty());
    hover(&app, "FFProjectCard::card-area", 0);
    let close = all(&app, "FFProjectCard::close");
    assert_eq!(close.len(), 1);
    assert_button(&close[0], "Close");
    move_pointer(&app, away);
    assert!(all(&app, "FFProjectCard::close").is_empty());

    app.global::<Shell>()
        .set_project_cards(std::rc::Rc::new(slint::VecModel::from(vec![card(false)])).into());
    hover(&app, "FFProjectCard::card-area", 0);
    assert!(
        all(&app, "FFProjectCard::close").is_empty(),
        "a card that is not opened has no close glyph"
    );
}

/// The one switch window-wide carrying `name`.
fn switch(app: &AppWindow, name: &str) -> ElementHandle {
    let mut found: Vec<_> = all(app, "FFToggle::area")
        .into_iter()
        .filter(|s| s.accessible_label().as_deref() == Some(name))
        .collect();
    assert_eq!(found.len(), 1, "exactly one switch named {name:?}");
    let found = found.remove(0);
    assert_eq!(found.accessible_role(), Some(AccessibleRole::Button));
    found
}

/// The switches outside the dock panel carry their row name and report
/// their on state.
#[test]
fn switches_carry_their_row_name() {
    let app = app_at(1440, 900);
    app.global::<Shell>().set_show_empty_state(false);

    for on in [true, false] {
        app.global::<Shell>().set_overlay_on(on);
        assert_eq!(switch(&app, "Overlay").accessible_checked(), Some(on));
    }

    app.global::<Shell>().set_export_open(true);
    for on in [true, false] {
        app.global::<Shell>().set_export_metadata_on(on);
        assert_eq!(
            switch(&app, "Keep EXIF and colour profile").accessible_checked(),
            Some(on)
        );
    }

    app.global::<Shell>().set_settings_open(true);
    let mut performance = app.global::<Shell>().get_performance();
    performance.gpu = true;
    app.global::<Shell>().set_performance(performance);
    assert_eq!(
        switch(&app, "Use graphics card").accessible_checked(),
        Some(true)
    );
}

/// One editor-bar chip view as `push_editor_toolbar` would push it.
fn chip_view(
    label: &str,
    value_text: &str,
    show_dot: bool,
    active: bool,
) -> focusforge_gui::FunctionChipView {
    focusforge_gui::FunctionChipView {
        id: label.to_lowercase().into(),
        label: label.into(),
        show_dot,
        dot_diameter: 8.0,
        value_text: value_text.into(),
        active,
        ..Default::default()
    }
}

fn set_chips(app: &AppWindow, views: Vec<focusforge_gui::FunctionChipView>) {
    app.global::<Shell>()
        .set_function_chips(std::rc::Rc::new(slint::VecModel::from(views)).into());
}

/// The body of the one chip labelled `label`.
fn chip_body(app: &AppWindow, label: &str) -> ElementHandle {
    let mut found: Vec<_> = all(app, "FFFunctionChip::body-area")
        .into_iter()
        .filter(|body| body.accessible_label().as_deref() == Some(label))
        .collect();
    assert_eq!(found.len(), 1, "exactly one chip labelled {label:?}");
    let body = found.remove(0);
    assert_eq!(body.accessible_role(), Some(AccessibleRole::Button));
    body
}

/// The chevron of the chip labelled `label`.
fn chip_chevron(app: &AppWindow, label: &str) -> ElementHandle {
    let name = format!("{label} settings");
    let mut found: Vec<_> = ElementHandle::find_by_accessible_label(app, &name).collect();
    assert_eq!(found.len(), 1, "exactly one chevron named {name:?}");
    found.remove(0)
}

fn left_click(element: &ElementHandle) {
    element.mock_single_click(slint::platform::PointerEventButton::Left);
}

/// A window in editor mode over `controller`, wired the way the application
/// runs it, with the bar pushed from the controller's own state.
struct BarRig {
    app: AppWindow,
    controller: SharedController,
    _installed: focusforge_gui::bridge::Installed,
}

fn bar_rig(controller: AppController, window_width: u32) -> BarRig {
    let controller: SharedController = std::sync::Arc::new(std::sync::Mutex::new(controller));
    let app = app_at(window_width, 900);
    let installed = focusforge_gui::bridge::install(
        &app,
        controller.clone(),
        common::empty_canvas(),
        std::rc::Rc::new(std::cell::RefCell::new(None)),
    );
    app.global::<Shell>().set_show_empty_state(false);
    app.global::<Shell>().set_mode("editor".into());
    let rig = BarRig {
        app,
        controller,
        _installed: installed,
    };
    rig.push();
    rig
}

impl BarRig {
    fn push(&self) {
        focusforge_gui::bridge::push_editor_toolbar(&self.app, &self.controller.lock().unwrap());
    }

    /// Clicks `element`, pushes the state the click changed and lets a menu
    /// it moved settle.
    fn click(&self, element: &ElementHandle) {
        left_click(element);
        self.push();
        common::settle_slide();
    }

    fn picking(&self) -> bool {
        self.controller.lock().unwrap().brush_toolbar_view().picking
    }

    fn open_flyout_title(&self) -> Option<String> {
        self.controller
            .lock()
            .unwrap()
            .open_flyout()
            .map(|flyout| render(&self.app, &Text::new(flyout.title)))
    }
}

/// The bar holds one chip per registered function, in registry order, and
/// no per-setting controls; stacking mode shows no chip.
#[test]
fn editor_bar_shows_one_chip_per_registered_function() {
    let registry = ["Brush", "Pipette"];
    for width in [1440, 1200] {
        let rig = bar_rig(
            common::scratch_controller(&format!("bar_chips_{width}")),
            width,
        );
        let app = &rig.app;
        let case = format!("window {width}");

        assert_eq!(
            all(app, "FFEditorToolbar::chip").len(),
            registry.len(),
            "{case}"
        );
        let labels: Vec<String> = all(app, "FFFunctionChip::body-area")
            .iter()
            .inspect(|body| assert_eq!(body.accessible_role(), Some(AccessibleRole::Button)))
            .map(|body| body.accessible_label().unwrap().to_string())
            .collect();
        assert_eq!(labels, registry, "{case}: chips follow registry order");

        let bar = one(app, "AppWindow::editor-toolbar");
        for old in [
            "FFSlider",
            "FFMenu",
            "FFToggle",
            "FFSegmented",
            "FFFunctionFlyout",
        ] {
            assert!(
                bar.query_descendants()
                    .match_type_name(old)
                    .find_all()
                    .is_empty(),
                "{case}: no {old} on the bar while no flyout is open"
            );
        }
        assert!(
            all(app, "FFEditorToolbar::pipette").is_empty(),
            "{case}: the standalone pipette button is gone"
        );
        for (id, label) in [("undo", "Undo"), ("redo", "Redo")] {
            let button = one(app, &format!("FFEditorToolbar::{id}"));
            assert_eq!(button.accessible_role(), Some(AccessibleRole::Button));
            assert_eq!(button.accessible_label().as_deref(), Some(label));
        }

        app.global::<Shell>().set_mode("stacking".into());
        assert!(
            all(app, "FFEditorToolbar::chip").is_empty(),
            "{case}: stacking mode shows no chip"
        );
    }
}

/// Clicking a chip's body raises `function-selected` with its id, and with a
/// controller behind the window the chips' checked state follows `picking`.
#[test]
fn pipette_chip_toggles_picking() {
    use std::cell::RefCell;
    use std::rc::Rc;

    let app = app_at(1440, 900);
    app.global::<Shell>().set_show_empty_state(false);
    app.global::<Shell>().set_mode("editor".into());
    set_chips(
        &app,
        vec![
            chip_view("Brush", "Normal", true, true),
            chip_view("Pipette", "", false, false),
        ],
    );
    let raised = Rc::new(RefCell::new(Vec::<String>::new()));
    app.global::<Shell>().on_function_selected({
        let raised = raised.clone();
        move |id| raised.borrow_mut().push(id.to_string())
    });
    left_click(&chip_body(&app, "Pipette"));
    left_click(&chip_body(&app, "Brush"));
    assert_eq!(*raised.borrow(), ["pipette", "brush"]);

    let rig = bar_rig(common::editor_controller("pipette_chip_picking"), 1440);
    let checked = |label: &str| chip_body(&rig.app, label).accessible_checked();
    let state = |picking: bool| {
        assert_eq!(rig.picking(), picking);
        assert_eq!(
            checked("Pipette"),
            Some(picking),
            "Pipette, picking {picking}"
        );
        assert_eq!(checked("Brush"), Some(!picking), "Brush, picking {picking}");
    };

    state(false);
    rig.click(&chip_body(&rig.app, "Pipette"));
    state(true);
    rig.click(&chip_body(&rig.app, "Brush"));
    state(false);
    rig.click(&chip_body(&rig.app, "Pipette"));
    state(true);
}

/// With the chip's tool selected, a click anywhere on it, the chevron
/// included, opens its flyout and the next click at the same point closes it;
/// a click on an unselected chip only selects it.
#[test]
fn selected_chip_click_toggles_flyout_anywhere() {
    use slint::LogicalPosition;

    let centre = |element: &ElementHandle| {
        let (at, size) = (element.absolute_position(), element.size());
        LogicalPosition::new(at.x + size.width * 0.5, at.y + size.height * 0.5)
    };
    // glyph centre, label start, the body's last 2 px
    let body_points = |body: &ElementHandle| {
        let (at, size) = (body.absolute_position(), body.size());
        let y = at.y + size.height * 0.5;
        [17.0, 33.0, size.width - 1.0].map(|dx| LogicalPosition::new(at.x + dx, y))
    };

    for width in [1200, 1440] {
        let rig = bar_rig(common::editor_controller("chip_click_anywhere"), width);
        let mut brush_points = body_points(&chip_body(&rig.app, "Brush")).to_vec();
        brush_points.push(centre(&chip_chevron(&rig.app, "Brush")));
        for (n, point) in brush_points.into_iter().enumerate() {
            let case = format!("window {width}, Brush point {n}");
            assert_eq!(rig.open_flyout_title(), None, "{case}: starts closed");
            click_canvas(&rig, point);
            assert_eq!(
                rig.open_flyout_title().as_deref(),
                Some("Brush"),
                "{case}: opens"
            );
            click_canvas(&rig, point);
            assert_eq!(rig.open_flyout_title(), None, "{case}: closes");
            assert!(!rig.picking(), "{case}: Brush stays the tool");
        }

        click_canvas(&rig, centre(&chip_body(&rig.app, "Pipette")));
        assert!(
            rig.picking(),
            "window {width}: first click arms the pipette"
        );
        assert_eq!(
            rig.open_flyout_title(),
            None,
            "window {width}: and opens nothing"
        );
        let pipette_points = [
            centre(&chip_body(&rig.app, "Pipette")),
            centre(&chip_chevron(&rig.app, "Pipette")),
        ];
        for (n, point) in pipette_points.into_iter().enumerate() {
            let case = format!("window {width}, Pipette point {n}");
            click_canvas(&rig, point);
            assert_eq!(
                rig.open_flyout_title().as_deref(),
                Some("Pipette"),
                "{case}: opens"
            );
            click_canvas(&rig, point);
            assert_eq!(rig.open_flyout_title(), None, "{case}: closes");
            assert!(rig.picking(), "{case}: stays armed");
        }
    }
}

/// The Brush flyout's `Preview` switch reads the window-wide preview state,
/// and a switch click and a `p` press flip the same state in both directions.
#[test]
fn brush_flyout_preview_switch_follows_the_preview_state() {
    let rig = bar_rig(common::editor_controller("flyout_preview_switch"), 1440);
    rig.click(&chip_chevron(&rig.app, "Brush"));
    assert_eq!(rig.open_flyout_title().as_deref(), Some("Brush"));

    let mut expected = false;
    for by_key in [true, false, false, true] {
        assert_eq!(
            switch(&rig.app, "Preview").accessible_checked(),
            Some(expected)
        );
        if by_key {
            let mut controller = rig.controller.lock().unwrap();
            controller.key(true, "p", focusforge_gui::input_map::Modifiers::default());
            drop(controller);
            rig.push();
        } else {
            rig.click(&switch(&rig.app, "Preview"));
        }
        expected = !expected;
        assert_eq!(
            rig.controller.lock().unwrap().brush_preview(),
            expected,
            "the state flips once per input (by key: {by_key})"
        );
        assert_eq!(
            switch(&rig.app, "Preview").accessible_checked(),
            Some(expected),
            "the switch reads the state (by key: {by_key})"
        );
    }
}

/// A controller with nothing fused leaves both chips muted: a chip click
/// selects nothing, and the opened flyout shows its reason with the
/// settings locked.
#[test]
fn muted_function_chip_cannot_be_selected() {
    use slint::Model;

    let rig = bar_rig(common::scratch_controller("muted_chip"), 1440);
    let app = &rig.app;

    let chips = app.global::<Shell>().get_function_chips();
    assert_eq!(chips.row_count(), 2);
    for i in 0..chips.row_count() {
        let chip = chips.row_data(i).unwrap();
        assert!(
            chip.muted && !chip.active,
            "{} is muted and unchecked",
            chip.label
        );
    }

    for label in ["Pipette", "Brush"] {
        rig.click(&chip_body(app, label));
        assert!(!rig.picking(), "a click on {label} arms nothing");
        assert_eq!(chip_body(app, label).accessible_checked(), Some(false));
    }

    rig.click(&chip_chevron(app, "Brush"));
    assert_eq!(rig.open_flyout_title().as_deref(), Some("Brush"));
    assert!(
        ElementHandle::find_by_accessible_label(app, "Fuse the stack first")
            .next()
            .is_some(),
        "the flyout names why Brush is muted"
    );
    assert!(app.global::<Shell>().get_flyout_locked());
    assert_eq!(switch(app, "Preview").accessible_enabled(), Some(false));
    let before = rig.controller.lock().unwrap().brush_preview();
    rig.click(&switch(app, "Preview"));
    assert_eq!(rig.controller.lock().unwrap().brush_preview(), before);
}

/// The chevron opens and closes its flyout, another chip's chevron switches
/// flyouts, and a press outside a flyout closes it without reaching what lies
/// beneath, while a press on the flyout's padding leaves it open.
#[test]
fn flyout_chevron_toggles_and_a_press_outside_is_swallowed() {
    use std::cell::Cell;
    use std::rc::Rc;

    let rig = bar_rig(common::editor_controller("flyout_dismiss"), 1440);
    let app = &rig.app;
    app.global::<Shell>().set_project_loaded(true);
    let zooms = Rc::new(Cell::new(0));
    app.global::<Shell>().on_zoom_in_requested({
        let zooms = zooms.clone();
        move || zooms.set(zooms.get() + 1)
    });

    assert_eq!(rig.open_flyout_title(), None);
    rig.click(&chip_chevron(app, "Brush"));
    assert_eq!(rig.open_flyout_title().as_deref(), Some("Brush"));
    rig.click(&chip_chevron(app, "Brush"));
    assert_eq!(rig.open_flyout_title(), None, "the chevron again closes it");
    rig.click(&chip_chevron(app, "Brush"));
    rig.click(&chip_chevron(app, "Pipette"));
    assert_eq!(
        rig.open_flyout_title().as_deref(),
        Some("Pipette"),
        "another chip's chevron switches flyouts"
    );
    rig.click(&chip_chevron(app, "Brush"));

    let flyout = ElementQuery::from_root(app)
        .match_type_name("FFFunctionFlyout")
        .find_first()
        .expect("the open flyout is drawn");
    let corner = flyout.absolute_position();
    let inside = slint::LogicalPosition::new(corner.x + 3.0, corner.y + 3.0);
    for event in [
        slint::platform::WindowEvent::PointerPressed {
            position: inside,
            button: slint::platform::PointerEventButton::Left,
        },
        slint::platform::WindowEvent::PointerReleased {
            position: inside,
            button: slint::platform::PointerEventButton::Left,
        },
    ] {
        app.window().dispatch_event(event);
    }
    rig.push();
    assert_eq!(
        rig.open_flyout_title().as_deref(),
        Some("Brush"),
        "a press on the flyout's padding leaves it open"
    );

    rig.click(&one(app, "FFZoomCluster::zoom-in"));
    assert_eq!(rig.open_flyout_title(), None, "a press outside closes it");
    assert_eq!(zooms.get(), 0, "the press that closed it went no further");
    rig.click(&one(app, "FFZoomCluster::zoom-in"));
    assert_eq!(zooms.get(), 1, "with no flyout open the button answers");
}

/// Where the bar puts its chips and the Undo and Redo group at the minimum
/// window width and at 1330 and 1440. Offsets are from the toolbar's left
/// edge; Redo ends `editor-toolbar-right-inset` before the bar's right edge.
#[test]
fn editor_bar_fits_the_minimum_window() {
    const INSET: f32 = 12.0;
    const CHIP_GAP: f32 = 10.0;
    const UNDO_TO_REDO: f32 = 5.0;
    let right_inset = common::geometry_px("editor-toolbar-right-inset");

    // The toolbar is the window less the dock (301) and icon bar (45).
    for window in [1200, 1330, 1440] {
        let app = app_at(window, 900);
        app.global::<Shell>().set_show_empty_state(false);
        app.global::<Shell>().set_mode("editor".into());
        // `Lighten` is the longest mode name, so the Brush chip is widest.
        set_chips(
            &app,
            vec![
                chip_view("Brush", "Lighten", true, true),
                chip_view("Pipette", "", false, false),
            ],
        );
        let case = format!("window {window}");
        let (bar_x, _, bar_width, _) = rect(&app, "AppWindow::editor-toolbar");
        assert_eq!(bar_width, window as f32 - 346.0, "{case}: toolbar width");

        let chips: Vec<_> = all(&app, "FFEditorToolbar::chip")
            .iter()
            .map(|chip| (chip.absolute_position().x - bar_x, chip.size().width))
            .collect();
        assert_eq!(chips.len(), 2, "{case}");
        assert!(
            (chips[0].0 - INSET).abs() < EPS,
            "{case}: first chip at {}",
            chips[0].0
        );
        let gap = chips[1].0 - (chips[0].0 + chips[0].1);
        assert!(
            (gap - CHIP_GAP).abs() < EPS,
            "{case}: {gap} px between chips"
        );

        let (undo_x, _, undo_width, _) = rect(&app, "FFEditorToolbar::undo");
        let (redo_x, _, redo_width, _) = rect(&app, "FFEditorToolbar::redo");
        assert!(
            (bar_x + bar_width - (redo_x + redo_width) - right_inset).abs() < EPS,
            "{case}: Redo's right inset"
        );
        assert!(
            (redo_x - (undo_x + undo_width) - UNDO_TO_REDO).abs() < EPS,
            "{case}: Undo sits {} px before Redo",
            redo_x - (undo_x + undo_width)
        );
        assert!(
            bar_x + chips[1].0 + chips[1].1 <= undo_x,
            "{case}: no chip overlaps the Undo group"
        );
    }
}

/// The Brush chip's dot is drawn in the selected source frame's colour at the
/// brush-size diameter; the Pipette chip carries a glyph and no dot colour.
#[test]
fn brush_chip_dot_takes_the_source_colour_and_keeps_its_size() {
    use slint::Model;
    let rig = bar_rig(common::editor_controller("brush_dot_colour"), 1440);
    let (source, diameter) = {
        let controller = rig.controller.lock().unwrap();
        let Some(focusforge_gui::LabelMark::Swatch([r, g, b])) = controller.frame_pane_label_mark()
        else {
            panic!("the editor shows a frame label with a colour dot");
        };
        let brush =
            controller.function_chip(focusforge_gui::function_registry::FunctionId::Brush, false);
        (
            slint::Color::from_rgb_u8(r, g, b),
            brush.dot_diameter.expect("the Brush chip draws a dot"),
        )
    };

    let chips = rig.app.global::<Shell>().get_function_chips();
    let brush = chips.row_data(0).expect("the Brush chip leads");
    assert!(brush.show_dot);
    assert_eq!(
        brush.dot_color, source,
        "the dot is the source frame's colour"
    );
    assert_eq!(brush.dot_diameter, diameter, "the dot keeps the brush size");
    let pipette = chips.row_data(1).expect("the Pipette chip follows");
    assert!(!pipette.show_dot);
    assert_eq!(
        pipette.dot_color.alpha(),
        0,
        "a glyph chip has no dot colour"
    );
}

/// Opens the function search on the rig's controller and pushes it.
fn open_search(rig: &BarRig) {
    rig.controller.lock().unwrap().open_function_search();
    rig.push();
}

/// A bar window over `controller` with the canvas laid out, and the centre
/// of its right pane.
fn canvas_rig(controller: AppController, window_width: u32) -> (BarRig, slint::LogicalPosition) {
    let rig = bar_rig(controller, window_width);
    rig.app.global::<Shell>().set_project_loaded(true);
    slint::platform::update_timers_and_animations();
    rig.app.global::<Shell>().invoke_canvas_resized();
    let (x, y, w, h) = rect(&rig.app, "FFCanvas::pane-right");
    (rig, slint::LogicalPosition::new(x + w * 0.5, y + h * 0.5))
}

/// Dispatches `event`, runs the queued property changes and pushes the state
/// the event changed.
fn dispatch_and_push(rig: &BarRig, event: slint::platform::WindowEvent) {
    rig.app.window().dispatch_event(event);
    slint::platform::update_timers_and_animations();
    rig.push();
}

fn click_canvas(rig: &BarRig, position: slint::LogicalPosition) {
    use slint::platform::{PointerEventButton, WindowEvent};
    let button = PointerEventButton::Left;
    dispatch_and_push(rig, WindowEvent::PointerMoved { position });
    dispatch_and_push(rig, WindowEvent::PointerPressed { position, button });
    dispatch_and_push(rig, WindowEvent::PointerReleased { position, button });
    common::settle_region_renders(&mut rig.controller.lock().unwrap());
    rig.push();
}

/// A real pointer press at `from`, two moves and a release at `to`, as a drag
/// along a slider track.
fn drag_track(rig: &BarRig, from: slint::LogicalPosition, to: slint::LogicalPosition) {
    use slint::platform::{PointerEventButton, WindowEvent};
    let button = PointerEventButton::Left;
    let middle = slint::LogicalPosition::new((from.x + to.x) / 2.0, from.y);
    dispatch_and_push(rig, WindowEvent::PointerMoved { position: from });
    dispatch_and_push(
        rig,
        WindowEvent::PointerPressed {
            position: from,
            button,
        },
    );
    dispatch_and_push(rig, WindowEvent::PointerMoved { position: middle });
    dispatch_and_push(rig, WindowEvent::PointerMoved { position: to });
    dispatch_and_push(
        rig,
        WindowEvent::PointerReleased {
            position: to,
            button,
        },
    );
}

/// Dispatches `event` and runs the queued property changes, with no push: only
/// what the window's own callbacks repaint shows.
fn dispatch_only(rig: &BarRig, event: slint::platform::WindowEvent) {
    rig.app.window().dispatch_event(event);
    slint::platform::update_timers_and_animations();
}

/// A lone `Alt` press or release, as the window delivers it.
fn alt_event(pressed: bool) -> slint::platform::WindowEvent {
    let text: slint::SharedString = "\u{12}".into();
    if pressed {
        slint::platform::WindowEvent::KeyPressed { text }
    } else {
        slint::platform::WindowEvent::KeyReleased { text }
    }
}

/// The `Alt` key alone swaps the brush ring for the pipette over either pane
/// and back, with the pointer still and nothing but the key callbacks'
/// repaints pushing the cursor; auto-repeat changes nothing.
#[test]
fn alt_key_switches_the_cursor_without_a_pointer_move() {
    use slint::platform::WindowEvent;
    let (rig, right) = canvas_rig(common::editor_controller("alt_key_cursor"), 1440);
    let (x, y, w, h) = rect(&rig.app, "FFCanvas::pane-left");
    let left = slint::LogicalPosition::new(x + w * 0.5, y + h * 0.5);
    let picking = || rig.app.global::<Shell>().get_cursor_picking();
    for (pane, position) in [("right", right), ("left", left)] {
        dispatch_and_push(&rig, WindowEvent::PointerMoved { position });
        assert!(!picking(), "{pane}: the brush ring before Alt");
        dispatch_only(&rig, alt_event(true));
        assert!(picking(), "{pane}: Alt down shows the pipette");
        for _ in 0..2 {
            dispatch_only(&rig, alt_event(true));
            assert!(picking(), "{pane}: auto-repeat keeps the pipette");
        }
        dispatch_only(&rig, alt_event(false));
        assert!(!picking(), "{pane}: Alt up shows the brush ring");
    }
}

/// The same key pair delivered to the detached pane's window reaches the main
/// window's cursor.
#[test]
fn alt_key_switches_the_cursor_in_the_detached_pane() {
    use slint::platform::WindowEvent;
    let (rig, right) = canvas_rig(common::editor_controller("alt_key_detached"), 1440);
    dispatch_and_push(&rig, WindowEvent::PointerMoved { position: right });
    rig.app
        .global::<Shell>()
        .invoke_composite_undock_requested();
    slint::platform::update_timers_and_animations();
    let detached = focusforge_gui::bridge::comparison_window().expect("the pane is detached");
    let picking = || rig.app.global::<Shell>().get_cursor_picking();
    let send = |event| {
        detached.window().dispatch_event(event);
        slint::platform::update_timers_and_animations();
    };
    assert!(!picking());
    send(alt_event(true));
    assert!(picking(), "Alt down in the detached pane");
    send(alt_event(false));
    assert!(!picking(), "Alt up in the detached pane");
}

/// A focus change while `Alt` is held, and a release that arrives under a
/// dialog, leave the brush cursor, not a latched pipette.
#[test]
fn focus_loss_and_a_dialog_do_not_latch_alt() {
    use slint::platform::WindowEvent;
    let (rig, right) = canvas_rig(common::editor_controller("alt_latch"), 1440);
    dispatch_and_push(&rig, WindowEvent::PointerMoved { position: right });
    let picking = || rig.app.global::<Shell>().get_cursor_picking();

    dispatch_only(&rig, alt_event(true));
    assert!(picking());
    rig.app.global::<Shell>().invoke_canvas_focus_changed();
    assert!(!picking(), "focus loss repaints the brush ring");
    rig.app.global::<Shell>().invoke_canvas_focus_changed();
    assert!(!picking(), "coming back leaves the pipette off");

    dispatch_only(&rig, alt_event(true));
    assert!(picking());
    rig.controller.lock().unwrap().open_settings();
    dispatch_only(&rig, alt_event(false));
    rig.controller.lock().unwrap().close_settings();
    assert!(
        !rig.controller
            .lock()
            .unwrap()
            .brush_cursor_view()
            .expect("the dialog is closed")
            .picking,
        "the release under the dialog was not lost"
    );
}

/// A key press and release.
fn tap(rig: &BarRig, text: impl Into<slint::SharedString>) {
    use slint::platform::WindowEvent;
    let text = text.into();
    dispatch_and_push(rig, WindowEvent::KeyPressed { text: text.clone() });
    dispatch_and_push(rig, WindowEvent::KeyReleased { text });
}

/// `text` pressed with Control held, as the window reports a chord.
fn tap_ctrl(rig: &BarRig, text: &str) {
    use slint::platform::{Key, WindowEvent};
    let control: slint::SharedString = Key::Control.into();
    dispatch_and_push(
        rig,
        WindowEvent::KeyPressed {
            text: control.clone(),
        },
    );
    tap(rig, text);
    dispatch_and_push(rig, WindowEvent::KeyReleased { text: control });
}

/// The caps the closed search field draws.
fn search_field_caps(app: &AppWindow) -> Vec<String> {
    one(app, "FFSearchField::caps")
        .query_descendants()
        .match_type_name("FFKeyCap")
        .find_all()
        .iter()
        .map(|cap| {
            cap.query_descendants()
                .match_accessible_role(AccessibleRole::Text)
                .find_first()
                .and_then(|text| text.accessible_label())
                .expect("a key cap draws its text")
                .to_string()
        })
        .collect()
}

/// Ctrl+K from the canvas opens the palette with typing going to its query;
/// Up, Down and Return choose a row; Escape typed in the query row closes the
/// palette and leaves the canvas holding the keyboard.
#[test]
fn function_search_ctrl_k_focuses_query_and_escape_returns_focus() {
    use slint::platform::Key;

    for width in [1200, 1440] {
        let case = format!("window {width}");

        let (plain, point) = canvas_rig(common::editor_controller("ctrl_k_plain"), width);
        click_canvas(&plain, point);
        tap_ctrl(&plain, "k");
        assert!(
            !plain.controller.lock().unwrap().function_search_open(),
            "{case}: the default capacity has no search"
        );

        let (rig, point) = canvas_rig(common::searchable_editor_controller("ctrl_k"), width);
        let ops = || {
            let controller = rig.controller.lock().unwrap();
            controller.edit_session().map_or(0, |s| s.op_count())
        };
        let state = || {
            let controller = rig.controller.lock().unwrap();
            (
                controller.function_search_open(),
                controller.function_search_query().to_string(),
                controller
                    .open_flyout()
                    .map(|f| render(&rig.app, &Text::new(f.title))),
            )
        };
        let undo_state = || {
            let controller = rig.controller.lock().unwrap();
            let session = controller.edit_session().unwrap();
            (session.can_undo(), session.can_redo())
        };
        click_canvas(&rig, point);
        assert_eq!(ops(), 1, "{case}: a stroke to undo later");

        tap_ctrl(&rig, "k");
        assert_eq!(state(), (true, String::new(), None), "{case}: opened");
        tap(&rig, "x");
        assert_eq!(state().1, "x", "{case}: typing lands in the query");
        tap(&rig, Key::Backspace);
        assert_eq!(state().1, "", "{case}: the query is empty again");

        tap(&rig, Key::DownArrow);
        tap(&rig, Key::DownArrow);
        tap(&rig, Key::Return);
        assert_eq!(
            state(),
            (false, String::new(), Some("Pipette".to_string())),
            "{case}: Down, Down, Return opens the second row's flyout"
        );
        tap(&rig, Key::Escape);
        assert_eq!(state().2, None, "{case}: Escape closes the flyout");

        tap_ctrl(&rig, "k");
        assert!(state().0, "{case}: opens again");
        tap(&rig, Key::Escape);
        assert_eq!(
            state(),
            (false, String::new(), None),
            "{case}: Escape in the query row closes the palette"
        );
        tap(&rig, "2");
        assert_eq!(
            rig.controller.lock().unwrap().brush_toolbar_view().mode,
            focusforge_gui::job::BrushMode::Lighten,
            "{case}: the canvas holds the keyboard"
        );
        tap_ctrl(&rig, "z");
        assert_eq!(
            undo_state(),
            (false, true),
            "{case}: Ctrl+Z undid the stroke"
        );
    }
}

/// The drag areas of the sliders in the open flyout, top to bottom.
fn flyout_tracks(rig: &BarRig) -> Vec<ElementHandle> {
    one(&rig.app, "AppWindow::editor-toolbar")
        .query_descendants()
        .match_id("FFSlider::drag-area")
        .find_all()
}

/// Drags the `index`th flyout slider (Size, Softness, Opacity) from a quarter
/// to three quarters of its track.
fn drag_flyout_slider(rig: &BarRig, index: usize) {
    drag_across(rig, &flyout_tracks(rig).remove(index));
}

/// Drags along `track` from a quarter to three quarters of its width.
fn drag_across(rig: &BarRig, track: &ElementHandle) {
    let (origin, size) = (track.absolute_position(), track.size());
    let y = origin.y + size.height / 2.0;
    drag_track(
        rig,
        slint::LogicalPosition::new(origin.x + size.width * 0.25, y),
        slint::LogicalPosition::new(origin.x + size.width * 0.75, y),
    );
}

/// After a real press-drag-release on any Brush flyout slider, the editor's
/// keys still reach the controller: the mode keys, `p`, Space and Escape.
#[test]
fn flyout_slider_drag_leaves_editor_keys_working() {
    use focusforge_gui::job::BrushMode;
    use slint::platform::{Key, WindowEvent};

    for width in [1200, 1440] {
        for (index, slider) in ["Size", "Softness", "Opacity"].into_iter().enumerate() {
            let case = format!("window {width}, {slider} slider");
            let (rig, _) = canvas_rig(common::editor_controller("flyout_slider_keys"), width);
            let mode = || rig.controller.lock().unwrap().brush_toolbar_view().mode;
            let preview = || rig.controller.lock().unwrap().brush_preview();
            let space_held = || rig.controller.lock().unwrap().space_held();

            rig.click(&chip_chevron(&rig.app, "Brush"));
            assert_eq!(rig.open_flyout_title().as_deref(), Some("Brush"), "{case}");
            assert_eq!(flyout_tracks(&rig).len(), 3, "{case}");
            drag_flyout_slider(&rig, index);

            for (key, expected) in [
                ("4", BrushMode::Detail),
                ("1", BrushMode::Normal),
                ("3", BrushMode::Darken),
                ("2", BrushMode::Lighten),
            ] {
                tap(&rig, key);
                assert_eq!(mode(), expected, "{case}: {key} sets the brush mode");
                assert_eq!(
                    rig.open_flyout_title().as_deref(),
                    Some("Brush"),
                    "{case}: the flyout stays open"
                );
            }

            assert!(!preview(), "{case}: Preview starts off");
            tap(&rig, "p");
            assert!(preview(), "{case}: p turns Preview on");
            tap(&rig, "p");
            assert!(!preview(), "{case}: p turns Preview off");

            dispatch_and_push(&rig, WindowEvent::KeyPressed { text: " ".into() });
            assert!(space_held(), "{case}: a Space press is held");
            dispatch_and_push(&rig, WindowEvent::KeyReleased { text: " ".into() });
            assert!(!space_held(), "{case}: its release clears it");

            tap(&rig, Key::Escape);
            assert_eq!(rig.open_flyout_title(), None, "{case}: Escape closes");
            assert_eq!(mode(), BrushMode::Lighten, "{case}: the mode is kept");
        }
    }
}

/// After a real press-drag-release on the bottom bar's Overlay slider, the
/// window keys still arrive, each once: the mode keys, Space and Escape.
#[test]
fn overlay_slider_drag_leaves_window_keys_working() {
    use focusforge_gui::job::BrushMode;
    use slint::platform::{Key, WindowEvent};
    use std::cell::RefCell;
    use std::rc::Rc;

    for width in [1200, 1440] {
        let case = format!("window {width}");
        let (rig, _) = canvas_rig(common::editor_controller("overlay_slider_keys"), width);
        rig.controller.lock().unwrap().set_overlay_on(true);
        rig.push();
        assert!(
            rig.app.global::<Shell>().get_overlay_available()
                && rig.app.global::<Shell>().get_overlay_on(),
            "{case}: the Overlay slider is enabled"
        );
        let drag = || {
            let track = one(&rig.app, "FFBottomBar::overlay-slider")
                .query_descendants()
                .match_id("FFSlider::drag-area")
                .find_first()
                .expect("the Overlay slider has a track");
            drag_across(&rig, &track);
        };
        let mode = || rig.controller.lock().unwrap().brush_toolbar_view().mode;
        let space_held = || rig.controller.lock().unwrap().space_held();

        let before = rig.app.global::<Shell>().get_overlay_fraction();
        drag();
        assert_ne!(
            rig.app.global::<Shell>().get_overlay_fraction(),
            before,
            "{case}: the drag moved the slider"
        );
        for (key, expected) in [
            ("4", BrushMode::Detail),
            ("1", BrushMode::Normal),
            ("3", BrushMode::Darken),
            ("2", BrushMode::Lighten),
        ] {
            tap(&rig, key);
            assert_eq!(mode(), expected, "{case}: {key} sets the brush mode");
        }
        dispatch_and_push(&rig, WindowEvent::KeyPressed { text: " ".into() });
        assert!(space_held(), "{case}: a Space press is held");
        dispatch_and_push(&rig, WindowEvent::KeyReleased { text: " ".into() });
        assert!(!space_held(), "{case}: its release clears it");
        rig.controller.lock().unwrap().toggle_projects_overlay();
        tap(&rig, Key::Escape);
        assert!(
            !rig.controller.lock().unwrap().projects_overlay_open(),
            "{case}: Escape closes the projects overlay"
        );

        let seen = Rc::new(RefCell::new(Vec::new()));
        rig.app.on_canvas_key_pressed({
            let seen = seen.clone();
            move |text, _, _, _| seen.borrow_mut().push(text.to_string())
        });
        drag();
        tap(&rig, "2");
        tap(&rig, Key::Escape);
        let escape: slint::SharedString = Key::Escape.into();
        assert_eq!(
            *seen.borrow(),
            ["2".to_string(), escape.to_string()],
            "{case}: each key reaches the window once"
        );
    }
}

/// Closing the Brush flyout after a slider drag puts the keyboard back on the
/// canvas, unless Settings is open and keeps it.
#[test]
fn flyout_close_returns_focus_to_the_canvas() {
    use focusforge_gui::job::BrushMode;
    use slint::platform::Key;

    for width in [1200, 1440] {
        for outside in [false, true] {
            let by = if outside {
                "a press outside"
            } else {
                "the chevron"
            };
            let case = format!("window {width}, closed by {by}");
            let (rig, point) = canvas_rig(common::editor_controller("flyout_close_focus"), width);
            let ops = || {
                let controller = rig.controller.lock().unwrap();
                controller.edit_session().map_or(0, |s| s.op_count())
            };
            let undo_state = || {
                let controller = rig.controller.lock().unwrap();
                let session = controller.edit_session().unwrap();
                (session.can_undo(), session.can_redo())
            };
            click_canvas(&rig, point);
            assert_eq!(ops(), 1, "{case}: a stroke to undo later");

            rig.click(&chip_chevron(&rig.app, "Brush"));
            drag_flyout_slider(&rig, 2);
            if outside {
                click_canvas(&rig, point);
            } else {
                rig.click(&chip_chevron(&rig.app, "Brush"));
            }
            assert_eq!(rig.open_flyout_title(), None, "{case}: the flyout closed");
            assert_eq!(ops(), 1, "{case}: closing paints nothing");

            tap(&rig, "3");
            assert_eq!(
                rig.controller.lock().unwrap().brush_toolbar_view().mode,
                BrushMode::Darken,
                "{case}: the canvas holds the keyboard"
            );
            tap_ctrl(&rig, "z");
            assert_eq!(
                undo_state(),
                (false, true),
                "{case}: Ctrl+Z undid the stroke"
            );
        }

        let (rig, _) = canvas_rig(common::editor_controller("flyout_close_settings"), width);
        rig.click(&chip_chevron(&rig.app, "Brush"));
        drag_flyout_slider(&rig, 2);
        rig.app.global::<Shell>().set_settings_open(true);
        slint::platform::update_timers_and_animations();
        rig.controller.lock().unwrap().close_function_flyout();
        rig.push();
        tap(&rig, Key::Escape);
        assert!(
            !rig.app.global::<Shell>().get_settings_open(),
            "window {width}: a flyout close leaves the keyboard in Settings, Escape closes it"
        );
    }
}

/// The closed field draws the caps of the trigger the controller reports,
/// and follows a rebinding.
#[test]
fn function_search_field_caps_follow_the_binding() {
    let rig = bar_rig(common::searchable_editor_controller("field_caps"), 1440);
    assert_eq!(
        search_field_caps(&rig.app),
        common::drawn_caps(&["Ctrl", "K"])
    );

    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("settings.toml"),
        "[input]\n\n[[input.bindings]]\ntrigger = \"p\"\neditor = \"open-function-search\"\n\n[[input.bindings]]\ntrigger = \"ctrl+k\"\n",
    )
    .unwrap();
    rig.controller
        .lock()
        .unwrap()
        .install_input_table(focusforge_gui::input_config::load(dir.path()).table);
    rig.push();
    slint::platform::update_timers_and_animations();
    assert_eq!(search_field_caps(&rig.app), ["P"]);
}

/// Only the row the keyboard selection is on draws the tint.
#[test]
fn function_search_selected_row_follows_the_highlight() {
    let rig = bar_rig(common::searchable_editor_controller("selected_row"), 1440);
    let tints = || all(&rig.app, "FFFunctionSearchRow::tint");
    open_search(&rig);
    assert!(tints().is_empty(), "no tint before an arrow key");

    let rows: Vec<f32> = all(&rig.app, "FFFunctionSearchRow::area")
        .iter()
        .map(|area| area.absolute_position().y)
        .collect();
    for (marked, row_y) in rows.iter().enumerate() {
        {
            let mut controller = rig.controller.lock().unwrap();
            controller.function_search_move_highlight(1);
        }
        rig.push();
        let found = tints();
        assert_eq!(found.len(), 1, "row {marked}: one tint");
        let y = found[0].absolute_position().y;
        assert!(
            (y - row_y).abs() < EPS,
            "row {marked}: the tint is at {y}, the row at {row_y}"
        );
    }

    search_edited(&rig, "pi");
    assert!(tints().is_empty(), "typing clears the tint");
}

/// Types `query` into the open search as the query row reports it.
fn search_edited(rig: &BarRig, query: &str) {
    rig.controller.lock().unwrap().function_search_edited(query);
    rig.push();
}

/// The label of every row the open palette draws, in order.
fn search_row_labels(app: &AppWindow) -> Vec<String> {
    all(app, "FFFunctionSearchRow::area")
        .iter()
        .map(|area| area.accessible_label().unwrap().to_string())
        .collect()
}

/// How many group headings the open palette draws.
fn search_heading_count(app: &AppWindow) -> usize {
    all(app, "FFFunctionSearch::palette")
        .iter()
        .flat_map(|palette| {
            palette
                .query_descendants()
                .match_type_name("FFSectionHeading")
                .find_all()
        })
        .count()
}

/// The text of every no-match line the open palette draws.
fn search_empty_lines(app: &AppWindow) -> Vec<String> {
    all(app, "FFSearchPalette::empty-line")
        .iter()
        .map(|line| line.accessible_label().unwrap().to_string())
        .collect()
}

fn search_row(app: &AppWindow, label: &str) -> ElementHandle {
    let mut found: Vec<_> = all(app, "FFFunctionSearchRow::area")
        .into_iter()
        .filter(|area| area.accessible_label().as_deref() == Some(label))
        .collect();
    assert_eq!(found.len(), 1, "exactly one search row labelled {label:?}");
    found.remove(0)
}

/// The palette lists exactly the registered functions under one heading:
/// Brush with no key caps, Pipette with its two, nothing for a query that
/// matches no label, and nothing at all while the search is closed.
#[test]
fn function_search_palette_lists_the_registry() {
    let rig = bar_rig(
        common::searchable_editor_controller("search_palette_lists"),
        1440,
    );
    let app = &rig.app;
    assert!(
        all(app, "FFFunctionSearch::palette").is_empty(),
        "a closed search draws no palette"
    );

    open_search(&rig);
    assert_eq!(
        search_row_labels(app),
        ["Brush", "Pipette"],
        "registry order"
    );
    assert_eq!(search_heading_count(app), 1, "one group heading");
    let caps: Vec<usize> = ElementQuery::from_root(app)
        .match_type_name("FFFunctionSearchRow")
        .find_all()
        .iter()
        .map(|row| {
            row.query_descendants()
                .match_type_name("FFKeyCap")
                .find_all()
                .len()
        })
        .collect();
    assert_eq!(caps, [0, 2], "Brush has no key, Pipette has Alt and Click");

    for query in ["preview", "fuse"] {
        search_edited(&rig, query);
        assert!(search_row_labels(app).is_empty(), "{query:?} lists no row");
        assert_eq!(search_heading_count(app), 0, "{query:?} lists no group");
    }
}

/// An overlay without subtitle or note, a gallery without a notice and a
/// palette with a typed query draw no text, so the accessibility tree holds no
/// element with an empty label for them.
#[test]
fn an_empty_text_is_no_accessible_element() {
    let rig = bar_rig(
        common::searchable_editor_controller("empty_text_accessible"),
        1440,
    );
    let app = &rig.app;
    let shell = app.global::<Shell>();
    // The elements of `id` without a label, while the element `shown` of their surface is drawn.
    let empty = |id: &'static str, shown: &str| {
        // The first read starts an overlay's slide, which then runs to its end.
        all(app, shown);
        common::settle_slide();
        assert!(!all(app, shown).is_empty(), "{shown} is on screen");
        all(app, id)
            .iter()
            .any(|text| text.accessible_label().unwrap_or_default().is_empty())
            .then_some(id)
    };
    open_search(&rig);
    let query = one(app, "FFSearchPalette::input");
    left_click(&query);
    app.window()
        .dispatch_event(slint::platform::WindowEvent::KeyPressed { text: "b".into() });
    assert_eq!(query.accessible_value().unwrap_or_default(), "b");
    let mut found = vec![empty(
        "FFSearchPalette::placeholder",
        "FFSearchPalette::input",
    )];
    shell.set_projects_overlay_open(true);
    shell.set_gallery_notice("".into());
    found.push(empty(
        "FFProjectsGallery::notice",
        "FFOverlayFrame::title-text",
    ));
    // The step calculator has neither subtitle nor note.
    shell.set_projects_overlay_open(false);
    shell.set_calculator_open(true);
    for id in ["FFOverlayFrame::subtitle-text", "FFOverlayFrame::note-text"] {
        found.push(empty(id, "FFCalculatorOverlay::frame"));
    }
    let found: Vec<_> = found.into_iter().flatten().collect();
    assert!(found.is_empty(), "empty texts are drawn: {found:?}");
}

/// A non-blank query that matches nothing replaces the list with one line
/// quoting the trimmed query; any query that matches shows no such line.
#[test]
fn function_search_no_match_line() {
    let rig = bar_rig(
        common::searchable_editor_controller("search_no_match"),
        1440,
    );
    let app = &rig.app;
    open_search(&rig);
    assert!(search_empty_lines(app).is_empty(), "an empty query matches");

    for query in ["xyz", "  xyz  "] {
        search_edited(&rig, query);
        assert_eq!(
            search_empty_lines(app),
            ["No tools match \u{201c}xyz\u{201d}"],
            "query {query:?}"
        );
        assert!(search_row_labels(app).is_empty(), "no row beside the line");
        assert_eq!(search_heading_count(app), 0, "no heading beside the line");
    }
    for query in ["pi", " ", ""] {
        search_edited(&rig, query);
        assert!(search_empty_lines(app).is_empty(), "query {query:?}");
        assert_eq!(search_heading_count(app), 1, "query {query:?}");
    }
    search_edited(&rig, "pi");
    assert_eq!(search_row_labels(app), ["Pipette"]);
}

/// A translated window over a finished stack with the pipette on Ctrl+click.
fn pseudo_bar_rig(name: &str) -> BarRig {
    use focusforge_gui::input_map::{Action, Button, InputTable, Modifiers, Trigger};

    common::init_window_backend();
    focusforge_gui::window_language::apply(Some("qps"));
    let mut table = InputTable::default();
    table
        .bindings
        .iter_mut()
        .find(|b| b.editor == Some(Action::PickSourceUnderPointer))
        .expect("the default table binds the pipette")
        .trigger = Trigger::Click {
        button: Button::Left,
        mods: Modifiers {
            ctrl: true,
            ..Modifiers::NONE
        },
    };
    let mut controller = common::searchable_editor_controller(name);
    controller.install_input_table(table);
    bar_rig(controller, 1440)
}

/// `key`'s words in `rig`'s window, which must differ from `english`.
fn pseudo_words(rig: &BarRig, key: TextKey, english: &str) -> String {
    let words = render(&rig.app, &Text::new(key));
    assert_ne!(words, english, "{key:?} is not translated");
    words
}

// tier: synthetic; layer: GUI view
#[test]
fn every_cap_holder_words_ctrl_alike_in_a_translated_window() {
    use focusforge_gui::function_registry::FunctionId;
    use slint::Model as _;

    let rig = pseudo_bar_rig("pseudo_caps");
    let ctrl = common::drawn_ctrl_cap(pseudo_words(&rig, TextKey::CapCtrl, "Ctrl"));
    focusforge_gui::bridge::push_input_map_view(&rig.app, &rig.controller.lock().unwrap());
    rig.controller
        .lock()
        .unwrap()
        .toggle_function_flyout(FunctionId::Pipette);
    rig.push();
    let shell = rig.app.global::<Shell>();
    let first = |caps: slint::ModelRc<slint::SharedString>| caps.iter().next().unwrap();

    assert_eq!(first(shell.get_function_search_key_caps()), ctrl);
    assert_eq!(first(shell.get_flyout_key_caps()), ctrl);
    assert_eq!(first(shell.get_undo_shortcut()), ctrl);
    let row_caps: Vec<_> = shell
        .get_shortcut_areas()
        .iter()
        .flat_map(|area| area.rows.iter().collect::<Vec<_>>())
        .flat_map(|row| row.chords.iter().collect::<Vec<_>>())
        .flat_map(|chord| chord.caps.iter().collect::<Vec<_>>())
        .collect();
    assert!(
        row_caps.iter().any(|cap| *cap == ctrl.as_str()),
        "{row_caps:?}"
    );
    assert!(row_caps.iter().all(|cap| cap != "Ctrl"), "{row_caps:?}");
    let search_caps: Vec<_> = shell
        .get_function_search_groups()
        .iter()
        .flat_map(|group| group.rows.iter().collect::<Vec<_>>())
        .flat_map(|row| row.key_caps.iter().collect::<Vec<_>>())
        .collect();
    assert_eq!(
        search_caps.first().map(|cap| cap.as_str()),
        Some(ctrl.as_str())
    );

    assert_eq!(
        shell.get_flyout_title(),
        pseudo_words(&rig, TextKey::FunctionPipette, "Pipette").as_str()
    );
    assert_eq!(
        shell.get_flyout_how_to(),
        render(&rig.app, &Text::new(TextKey::FunctionPipetteHowTo)).as_str()
    );
    assert_ne!(shell.get_function_search_footer_text(), "2 of 3 pinned");
    focusforge_gui::window_language::apply(Some("en"));
}

// tier: synthetic; layer: GUI view
#[test]
fn a_translated_overlay_mode_is_chosen_by_its_row() {
    use focusforge_gui::OverlayMode;

    let rig = pseudo_bar_rig("pseudo_overlay");
    let peaking = pseudo_words(&rig, TextKey::OverlayFocusPeaking, "Focus Peaking");
    rig.click(&overlay_selector(&rig.app));
    rig.click(&overlay_mode_rows(&rig.app)[1]);
    assert_eq!(
        rig.controller.lock().unwrap().overlay_mode(),
        OverlayMode::FocusPeaking
    );
    assert_eq!(
        overlay_selector(&rig.app).accessible_label().as_deref(),
        Some(peaking.as_str())
    );
    focusforge_gui::window_language::apply(Some("en"));
}

// tier: synthetic; layer: GUI view
#[test]
fn function_search_matches_the_translated_name_the_window_shows() {
    let rig = pseudo_bar_rig("pseudo_search");
    let pipette = pseudo_words(&rig, TextKey::FunctionPipette, "Pipette");
    let fragment: String = pipette.chars().take(3).collect();
    open_search(&rig);
    search_edited(&rig, &fragment);
    assert_eq!(
        search_row_labels(&rig.app),
        [pipette.as_str()],
        "{fragment:?}"
    );

    search_edited(&rig, "Pipette");
    assert!(search_row_labels(&rig.app).is_empty());
    let no_match = Text::new(TextKey::FunctionSearchNoMatch).value("Pipette");
    assert_eq!(
        search_empty_lines(&rig.app),
        [render(&rig.app, &no_match).as_str()]
    );
    focusforge_gui::window_language::apply(Some("en"));
}

/// With only Brush pinned, choosing Pipette from the search closes the
/// palette and puts a temporary Pipette chip after Brush, its flyout open;
/// the chip draws its dashed edge once that flyout is closed.
#[test]
fn function_search_temporary_chip_is_dashed_once_closed() {
    use focusforge_gui::function_registry::FunctionId;

    let mut controller = common::searchable_editor_controller("search_temporary_chip");
    controller.set_pinned_functions(&[FunctionId::BRUSH]);
    let rig = bar_rig(controller, 1440);
    let app = &rig.app;
    let dashed = || {
        ElementQuery::from_root(app)
            .match_type_name("ChipDashedEdge")
            .find_all()
            .len()
    };
    let chip_labels = || -> Vec<String> {
        all(app, "FFFunctionChip::body-area")
            .iter()
            .map(|body| body.accessible_label().unwrap().to_string())
            .collect()
    };
    assert_eq!(chip_labels(), ["Brush"]);
    assert_eq!(dashed(), 0);

    open_search(&rig);
    rig.click(&search_row(app, "Pipette"));
    assert!(
        all(app, "FFFunctionSearch::palette").is_empty(),
        "choosing closes the palette"
    );
    assert_eq!(chip_labels(), ["Brush", "Pipette"]);
    assert_eq!(rig.open_flyout_title().as_deref(), Some("Pipette"));
    assert!(!rig.picking(), "choosing does not select");

    rig.controller.lock().unwrap().close_function_flyout();
    rig.push();
    assert_eq!(
        chip_labels(),
        ["Brush", "Pipette"],
        "closing keeps the chip"
    );
    assert_eq!(dashed(), 1, "only the temporary chip is dashed");
}

/// At the minimum window and at 1440 the search field is 210 wide, ends 17 px
/// before Undo with the 1 px separator 8 px from each, and its glyph, hint and
/// caps sit in that order inside it without overlap; the chips end before it.
#[test]
fn function_search_field_fits_at_minimum_width() {
    for window in [1200, 1440] {
        let app = app_at(window, 900);
        app.global::<Shell>().set_show_empty_state(false);
        app.global::<Shell>().set_mode("editor".into());
        app.global::<Shell>().set_function_search_available(true);
        // `Lighten` is the longest mode name, so the Brush chip is widest.
        set_chips(
            &app,
            vec![
                chip_view("Brush", "Lighten", true, true),
                chip_view("Pipette", "", false, false),
            ],
        );
        let case = format!("window {window}");
        let bar = one(&app, "AppWindow::editor-toolbar");
        let (fx, _, fw, fh) = rect(&app, "FFSearchField::root");
        let dividers = bar
            .query_descendants()
            .match_type_name("FFDivider")
            .find_all();
        assert_eq!(dividers.len(), 1, "{case}: one separator on the bar");
        let divider_x = dividers[0].absolute_position().x;
        let (undo_x, ..) = rect(&app, "FFEditorToolbar::undo");

        assert!((fw - 210.0).abs() < EPS, "{case}: field is {fw} wide");
        assert!((fh - 28.0).abs() < EPS, "{case}: field is {fh} high");
        assert!(
            (dividers[0].size().width - 1.0).abs() < EPS,
            "{case}: the separator is 1 px"
        );
        assert!(
            (divider_x - (fx + fw) - 8.0).abs() < EPS,
            "{case}: separator {} px after the field",
            divider_x - (fx + fw)
        );
        assert!(
            (undo_x - (divider_x + 1.0) - 8.0).abs() < EPS,
            "{case}: Undo {} px after the separator",
            undo_x - (divider_x + 1.0)
        );
        assert!(
            (undo_x - (fx + fw) - 17.0).abs() < EPS,
            "{case}: field ends {} px before Undo",
            undo_x - (fx + fw)
        );
        let chips: Vec<_> = all(&app, "FFEditorToolbar::chip")
            .iter()
            .map(|chip| chip.absolute_position().x + chip.size().width)
            .collect();
        assert!(
            chips.iter().all(|end| *end <= fx),
            "{case}: chips end at {chips:?}, before the field at {fx}"
        );

        let (gx, _, gw, _) = rect(&app, "FFSearchField::glyph");
        let (hx, _, hw, _) = rect(&app, "FFSearchField::hint");
        let caps = one(&app, "FFSearchField::caps")
            .query_descendants()
            .match_type_name("FFKeyCap")
            .find_all();
        assert_eq!(caps.len(), 2, "{case}: Ctrl and K");
        let caps_left = caps[0].absolute_position().x;
        let caps_right = caps[1].absolute_position().x + caps[1].size().width;
        assert!(gx >= fx, "{case}: glyph inside the field");
        assert!(hx >= gx + gw, "{case}: hint clears the glyph");
        assert!(hx + hw <= caps_left, "{case}: hint ends before the caps");
        assert!(caps_right <= fx + fw, "{case}: caps inside the field");
    }
}

/// A click anywhere outside the open palette closes it and goes no further:
/// no stroke on the canvas, no undo, no chip selected or opened; a click on
/// the panel keeps it open; the wheel is swallowed; with the palette open a
/// typed key goes to its query, and once closed to the canvas.
#[test]
fn function_search_click_outside_closes_search() {
    use slint::platform::{PointerEventButton, WindowEvent};
    use std::cell::Cell;
    use std::rc::Rc;

    let rig = bar_rig(
        common::searchable_editor_controller("search_click_outside"),
        1440,
    );
    let app = &rig.app;
    app.global::<Shell>().set_project_loaded(true);
    slint::platform::update_timers_and_animations();
    app.global::<Shell>().invoke_canvas_resized();
    let wheels = Rc::new(Cell::new(0));
    app.global::<Shell>().on_canvas_scrolled({
        let wheels = wheels.clone();
        move |_, _, _, _, _, _, _| wheels.set(wheels.get() + 1)
    });

    let event = |event: WindowEvent| {
        app.window().dispatch_event(event);
        slint::platform::update_timers_and_animations();
    };
    let click_at = |position: slint::LogicalPosition| {
        event(WindowEvent::PointerMoved { position });
        event(WindowEvent::PointerPressed {
            position,
            button: PointerEventButton::Left,
        });
        event(WindowEvent::PointerReleased {
            position,
            button: PointerEventButton::Left,
        });
        common::settle_region_renders(&mut rig.controller.lock().unwrap());
        rig.push();
    };
    let type_key = |key: &str| {
        let text = slint::SharedString::from(key);
        event(WindowEvent::KeyPressed { text: text.clone() });
        event(WindowEvent::KeyReleased { text });
        rig.push();
    };
    let centre = |e: &ElementHandle| {
        let p = e.absolute_position();
        let s = e.size();
        slint::LogicalPosition::new(p.x + s.width / 2.0, p.y + s.height / 2.0)
    };
    let (pane_x, pane_y, pane_w, pane_h) = rect(app, "FFCanvas::pane-right");
    let canvas_point = slint::LogicalPosition::new(pane_x + pane_w * 0.5, pane_y + pane_h * 0.5);
    let wheel = || {
        event(WindowEvent::PointerScrolled {
            position: canvas_point,
            delta_x: 0.0,
            delta_y: 10.0,
        });
    };
    let ops = || {
        rig.controller
            .lock()
            .unwrap()
            .edit_session()
            .map_or(0, |s| s.op_count())
    };
    let searching = || rig.controller.lock().unwrap().function_search_open();
    let undo_state = || {
        let controller = rig.controller.lock().unwrap();
        let session = controller.edit_session().unwrap();
        (session.can_undo(), session.can_redo())
    };
    let brush_mode = || rig.controller.lock().unwrap().brush_toolbar_view().mode;

    click_at(canvas_point);
    assert_eq!(ops(), 1, "with the search closed the click paints");
    wheel();
    assert_eq!(wheels.get(), 1, "with the search closed the wheel arrives");
    wheels.set(0);

    open_search(&rig);
    assert!(searching());
    click_at(canvas_point);
    assert!(!searching(), "a click on the canvas closes the search");
    assert_eq!(ops(), 1, "and paints nothing");

    open_search(&rig);
    click_at(centre(&one(app, "FFEditorToolbar::undo")));
    assert!(!searching(), "a click on Undo closes the search");
    assert_eq!(ops(), 1, "the edit log is unchanged");
    assert_eq!(undo_state(), (true, false), "and no undo ran");

    for target in [chip_body(app, "Pipette"), chip_chevron(app, "Brush")] {
        open_search(&rig);
        click_at(centre(&target));
        assert!(!searching(), "a click on a chip closes the search");
        assert_eq!(rig.open_flyout_title(), None, "and opens no flyout");
        assert!(!rig.picking(), "and selects nothing");
    }

    open_search(&rig);
    let (panel_x, panel_y, ..) = rect(app, "FFSearchPalette::panel");
    click_at(slint::LogicalPosition::new(panel_x + 4.0, panel_y + 4.0));
    assert!(searching(), "a click on the panel keeps the search open");
    wheel();
    assert_eq!(wheels.get(), 0, "the open search swallows the wheel");

    type_key("2");
    assert_eq!(
        rig.controller.lock().unwrap().function_search_query(),
        "2",
        "an open search takes the typed key into its query"
    );
    assert_eq!(brush_mode(), focusforge_gui::job::BrushMode::Normal);

    click_at(canvas_point);
    assert!(!searching());
    type_key("2");
    assert_eq!(
        brush_mode(),
        focusforge_gui::job::BrushMode::Lighten,
        "after closing, the typed key reaches the canvas"
    );

    click_at(canvas_point);
    assert_eq!(ops(), 2, "after closing, a click on the canvas paints");
    click_at(centre(&one(app, "FFEditorToolbar::undo")));
    assert!(!searching());
    assert_eq!(
        undo_state(),
        (true, true),
        "after closing, Undo steps the stroke back"
    );
}

#[test]
fn appearance_menu_keyboard_selects_and_escape_keeps_the_session_choice() {
    use slint::platform::{Key, WindowEvent};
    use std::cell::RefCell;
    use std::rc::Rc;

    let app = app_at(1440, 900);
    app.global::<Shell>().set_settings_open(true);
    app.global::<Shell>()
        .set_settings_section("appearance".into());
    app.global::<Shell>()
        .set_appearance_presentation("image-list".into());
    let choices = Rc::new(RefCell::new(Vec::<String>::new()));
    app.global::<Shell>().on_appearance_menu_toggled({
        let weak = app.as_weak();
        move || {
            let app = weak.upgrade().unwrap();
            app.global::<Shell>()
                .set_appearance_menu_open(!app.global::<Shell>().get_appearance_menu_open());
        }
    });
    app.global::<Shell>().on_appearance_presentation_selected({
        let weak = app.as_weak();
        let choices = choices.clone();
        move |choice| {
            choices.borrow_mut().push(choice.to_string());
            let app = weak.upgrade().unwrap();
            app.global::<Shell>().set_appearance_presentation(choice);
            app.global::<Shell>().set_appearance_menu_open(false);
        }
    });
    let press = |key: slint::SharedString| {
        app.window()
            .dispatch_event(WindowEvent::KeyPressed { text: key.clone() });
        app.window()
            .dispatch_event(WindowEvent::KeyReleased { text: key });
        i_slint_backend_testing::mock_elapsed_time(std::time::Duration::ZERO);
    };
    for _ in 0..40 {
        press(Key::Tab.into());
        press(Key::Return.into());
        if app.global::<Shell>().get_appearance_menu_open() {
            break;
        }
    }
    assert!(
        app.global::<Shell>().get_appearance_menu_open(),
        "Tab and Enter must open Show images as"
    );
    press(Key::DownArrow.into());
    assert_eq!(
        app.global::<Shell>().get_appearance_presentation(),
        "image-list",
        "arrow navigation does not commit a choice"
    );
    press(Key::Return.into());
    assert!(!app.global::<Shell>().get_appearance_menu_open());
    assert_eq!(app.global::<Shell>().get_appearance_presentation(), "large");
    assert_eq!(*choices.borrow(), ["large"]);

    press(Key::Return.into());
    press(Key::UpArrow.into());
    press(Key::Escape.into());
    assert!(!app.global::<Shell>().get_appearance_menu_open());
    assert_eq!(
        app.global::<Shell>().get_appearance_presentation(),
        "large",
        "Escape discards the pending choice"
    );
    assert_eq!(*choices.borrow(), ["large"]);

    press(Key::Return.into());
    press(Key::UpArrow.into());
    press(Key::UpArrow.into());
    press(Key::Return.into());
    assert_eq!(app.global::<Shell>().get_appearance_presentation(), "list");
    press(Key::Return.into());
    press(Key::DownArrow.into());
    press(Key::Return.into());
    assert_eq!(*choices.borrow(), ["large", "list", "image-list"]);

    app.global::<Shell>().set_appearance_menu_disabled(true);
    press(Key::Return.into());
    press(Key::DownArrow.into());
    press(Key::Return.into());
    assert!(
        !app.global::<Shell>().get_appearance_menu_open(),
        "disabled Show images as cannot open from the keyboard"
    );
    assert_eq!(*choices.borrow(), ["large", "list", "image-list"]);
}

/// A window as the app starts it over `config_dir`: English, on a machine
/// whose locale is unknown, with the Appearance tab open.
fn language_window(config_dir: &std::path::Path) -> common::Headless {
    use focusforge_gui::appearance_settings::load_language;

    let mut controller = AppController::new();
    controller.install_recent(Vec::new(), config_dir.to_path_buf());
    controller.install_language(load_language(config_dir));
    controller.install_window_language("en", None);
    let window = common::headless(controller);
    focusforge_gui::bridge::push_language_row(&window.app, &window.controller.lock().unwrap());
    window.app.global::<Shell>().set_settings_open(true);
    window
        .app
        .global::<Shell>()
        .set_settings_section("appearance".into());
    window
}

const RESTART_NOTE: &str = "Takes effect after a restart.";

// tier: synthetic; layer: GUI view
#[test]
fn language_row_picks_by_keyboard_and_pointer_and_hints_at_the_restart() {
    use focusforge_gui::appearance_settings::load_language;
    use focusforge_gui::window_language::Language;
    use slint::platform::Key;

    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("settings.toml"),
        "[appearance]\nlanguage = \"fr\"\n",
    )
    .unwrap();
    let window = language_window(dir.path());
    let app = &window.app;
    let shell = app.global::<Shell>();
    let press = |key: Key| {
        type_into(app, &slint::SharedString::from(key));
        i_slint_backend_testing::mock_elapsed_time(std::time::Duration::ZERO);
    };
    let saved = || load_language(dir.path());
    let menu = |name: &str| {
        ElementQuery::from_root(app)
            .match_descendants()
            .match_accessible_role(AccessibleRole::Combobox)
            .match_accessible_label(name)
            .find_first()
            .unwrap_or_else(|| panic!("no menu {name:?}"))
    };
    let options = || -> Vec<ElementHandle> {
        ElementQuery::from_root(app)
            .match_id("FFMenuList::option-row")
            .find_all()
    };
    let pick = |label: &str| {
        window.click(&menu("Language"));
        common::settle_slide();
        let option = options()
            .into_iter()
            .find(|option| option.accessible_label().as_deref() == Some(label))
            .unwrap_or_else(|| panic!("no option {label:?}"));
        window.click(&option);
        common::settle_slide();
    };

    let image_list_heading = ElementQuery::from_root(app)
        .match_descendants()
        .match_accessible_role(AccessibleRole::Text)
        .match_predicate(|text| text.accessible_label().as_deref() == Some("Image list"))
        .find_first()
        .expect("the Image list heading");
    assert!(
        menu("Language").absolute_position().y < image_list_heading.absolute_position().y,
        "the Language section is above Image list"
    );
    let menus: Vec<_> = ElementQuery::from_root(app)
        .match_id("FFMenu::root")
        .find_all()
        .iter()
        .filter_map(|menu| menu.accessible_label())
        .collect();
    assert_eq!(menus, ["Language", "Show images as"]);
    assert_eq!(
        menu("Language").accessible_value().as_deref(),
        Some("Français")
    );
    assert!(window.shows(RESTART_NOTE), "French is not running");

    for _ in 0..40 {
        press(Key::Tab);
        press(Key::DownArrow);
        if shell.get_appearance_language_menu_open() {
            break;
        }
    }
    assert!(
        shell.get_appearance_language_menu_open(),
        "Tab and an arrow must open Language"
    );
    assert!(!shell.get_appearance_menu_open());
    common::settle_slide();
    let shown: Vec<_> = options()
        .iter()
        .map(|option| {
            (
                option.accessible_label().unwrap_or_default().to_string(),
                option.accessible_checked() == Some(true),
            )
        })
        .collect();
    let expected = [
        ("System language", false),
        ("English", false),
        ("Deutsch", false),
        ("Français", true),
        ("Español", false),
        ("Italiano", false),
    ]
    .map(|(label, checked)| (label.to_string(), checked));
    assert_eq!(shown, expected);

    press(Key::UpArrow);
    assert_eq!(saved(), Language::French, "an arrow commits nothing");
    press(Key::Return);
    assert_eq!(saved(), Language::German);
    assert!(!shell.get_appearance_language_menu_open());
    assert!(!shell.get_appearance_menu_open());
    assert_eq!(
        menu("Language").accessible_value().as_deref(),
        Some("Deutsch")
    );
    assert!(window.shows(RESTART_NOTE));
    common::settle_slide();

    pick("English");
    assert_eq!(saved(), Language::English);
    assert!(!shell.get_appearance_language_menu_open());
    assert!(!window.shows(RESTART_NOTE), "English is already running");

    press(Key::Return);
    press(Key::DownArrow);
    press(Key::Escape);
    assert!(!shell.get_appearance_language_menu_open());
    assert_eq!(saved(), Language::English, "Escape discards the entry");
    assert!(!window.shows(RESTART_NOTE));

    press(Key::Return);
    press(Key::DownArrow);
    press(Key::Return);
    assert_eq!(saved(), Language::German);
    assert!(window.shows(RESTART_NOTE));
    common::settle_slide();

    window.click(&menu("Show images as"));
    assert!(shell.get_appearance_menu_open());
    assert!(!shell.get_appearance_language_menu_open());
    window.click(&menu("Language"));
    assert!(shell.get_appearance_language_menu_open());
    assert!(shell.get_appearance_menu_open());
}

// tier: synthetic; layer: GUI view
#[test]
fn language_save_error_keeps_the_choice_for_the_session() {
    use focusforge_gui::window_language::Language;

    let dir = tempfile::tempdir().unwrap();
    let settings = dir.path().join("settings.toml");
    let original = "[appearance";
    fs::write(&settings, original).unwrap();
    let window = language_window(dir.path());
    let shell = window.app.global::<Shell>();
    assert!(!window.shows(RESTART_NOTE));

    shell.invoke_appearance_language_selected("de".into());

    assert!(shell.get_appearance_save_error().contains("not valid TOML"));
    assert!(
        ElementQuery::from_root(&window.app)
            .match_descendants()
            .match_type_name("FFErrorRow")
            .find_first()
            .is_some(),
        "the Appearance tab shows the failed save"
    );
    assert_eq!(shell.get_appearance_language_index(), 2);
    let controller = window.controller.lock().unwrap();
    assert_eq!(controller.language(), Language::German);
    assert!(
        controller.language_restart_pending(),
        "the window still runs in English"
    );
    assert!(window.shows(RESTART_NOTE));
    assert_eq!(fs::read_to_string(&settings).unwrap(), original);
}

#[test]
fn appearance_save_failure_keeps_the_session_choice_and_surfaces_its_error() {
    use focusforge_gui::appearance_settings::SourcePresentation;
    use std::sync::{Arc, Mutex};

    let dir = tempfile::tempdir().unwrap();
    let config_dir = dir
        .path()
        .join(format!("appearance-config-{}", "x".repeat(128)));
    fs::create_dir_all(&config_dir).unwrap();
    let settings = config_dir.join("settings.toml");
    let original = "[appearance";
    fs::write(&settings, original).unwrap();
    let controller = Arc::new(Mutex::new(AppController::new()));
    controller
        .lock()
        .unwrap()
        .install_recent(Vec::new(), config_dir);

    let app = app_at(1200, 900);
    let _installed = focusforge_gui::bridge::install(
        &app,
        controller.clone(),
        common::empty_canvas(),
        std::rc::Rc::new(std::cell::RefCell::new(None)),
    );
    app.global::<Shell>().set_settings_open(true);
    app.global::<Shell>()
        .set_settings_section("appearance".into());
    app.global::<Shell>()
        .invoke_appearance_presentation_selected("large".into());

    assert_eq!(
        controller.lock().unwrap().source_presentation(),
        SourcePresentation::Large,
        "a failed settings write does not discard the session presentation"
    );
    assert_eq!(app.global::<Shell>().get_appearance_presentation(), "large");
    assert!(
        app.global::<Shell>()
            .get_appearance_save_error()
            .contains("not valid TOML"),
        "the Appearance tab exposes the persistence failure"
    );
    assert!(
        app.global::<Shell>()
            .get_appearance_save_error()
            .contains('\n'),
        "the native TOML diagnostic retains its detail lines"
    );
    assert_eq!(fs::read_to_string(&settings).unwrap(), original);

    let error = ElementQuery::from_root(&app)
        .match_descendants()
        .match_type_name("FFErrorRow")
        .find_first()
        .expect("the Appearance save failure is visible");
    let motion_row = ElementQuery::from_root(&app)
        .match_descendants()
        .match_accessible_role(AccessibleRole::Text)
        .match_predicate(|element| {
            element
                .accessible_label()
                .is_some_and(|label| label == "Reduce motion")
        })
        .find_first()
        .expect("the Reduce motion row precedes the save failure");
    let tab = ElementQuery::from_root(&app)
        .match_descendants()
        .match_type_name("FFAppearanceTab")
        .find_first()
        .expect("the Appearance tab is mounted");
    let tab_pos = tab.absolute_position();
    let tab_size = tab.size();
    app.window()
        .dispatch_event(slint::platform::WindowEvent::PointerScrolled {
            position: slint::LogicalPosition::new(
                tab_pos.x + tab_size.width / 2.0,
                tab_pos.y + tab_size.height / 2.0,
            ),
            delta_x: 0.0,
            delta_y: -400.0,
        });
    let session_note = ElementQuery::from_root(&app)
        .match_descendants()
        .match_accessible_role(AccessibleRole::Text)
        .match_predicate(|element| {
            element
                .accessible_label()
                .is_some_and(|label| label == "Applies until you quit.")
        })
        .find_first()
        .expect("the session note follows the save failure");
    assert!(
        session_note.absolute_position().y + session_note.size().height
            <= tab_pos.y + tab_size.height,
        "the scrolled tab shows the session note inside its visible area"
    );
    let error_pos = error.absolute_position();
    let error_size = error.size();
    assert!(
        error_size.height > 16.0,
        "the long native path error reserves its wrapped text height"
    );
    assert!(
        motion_row.absolute_position().y + motion_row.size().height <= error_pos.y,
        "the failure begins after the preceding Reduce motion row"
    );
    assert!(
        error_pos.y + error_size.height <= session_note.absolute_position().y,
        "the wrapped failure ends before the session note"
    );
}

// --- Notification surface --------------------------------------------------

pub(crate) mod notification {
    use super::*;
    use focusforge_gui::notifications::Kind;
    use slint::platform::{Key, PointerEventButton, WindowEvent};
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    type Slot = Rc<RefCell<Option<slint::Timer>>>;

    /// A window over `controller`, wired the way the application runs it,
    /// with the toast already pushed.
    struct Rig {
        app: AppWindow,
        controller: SharedController,
        slot: Slot,
        _installed: focusforge_gui::bridge::Installed,
    }

    fn rig(controller: AppController, width: u32, height: u32) -> Rig {
        let controller: SharedController = Arc::new(Mutex::new(controller));
        let app = app_at(width, height);
        app.window()
            .dispatch_event(WindowEvent::WindowActiveChanged(true));
        let slot: Slot = Rc::new(RefCell::new(None));
        let installed = focusforge_gui::bridge::install(
            &app,
            controller.clone(),
            common::empty_canvas(),
            slot.clone(),
        );
        focusforge_gui::bridge::push_toast(&app, &controller, &slot);
        Rig {
            app,
            controller,
            slot,
            _installed: installed,
        }
    }

    impl Rig {
        fn event(&self, event: WindowEvent) {
            self.app.window().dispatch_event(event);
            slint::platform::update_timers_and_animations();
        }

        fn move_to(&self, x: f32, y: f32) {
            self.event(WindowEvent::PointerMoved {
                position: slint::LogicalPosition::new(x, y),
            });
        }

        fn click(&self, x: f32, y: f32) {
            let position = slint::LogicalPosition::new(x, y);
            self.move_to(x, y);
            self.event(WindowEvent::PointerPressed {
                position,
                button: PointerEventButton::Left,
            });
            self.event(WindowEvent::PointerReleased {
                position,
                button: PointerEventButton::Left,
            });
        }

        /// Clicks the toast card above its button, left of its close control.
        fn click_toast_card(&self) {
            let (x, y, ..) = rect(&self.app, "FFToast::card");
            self.click(x + 150.0, y + 20.0);
        }

        /// Sends Tab until the keyboard is on the toast, which holds its timer.
        fn tab_to_toast(&self) {
            for _ in 0..60 {
                if self.controller.lock().unwrap().toast_deadline().is_none() {
                    return;
                }
                self.key(Key::Tab);
            }
            panic!("Tab never reaches the toast");
        }

        /// Lets the center finish sliding in or out.
        fn settle_slide(&self) {
            i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(500));
            slint::platform::update_timers_and_animations();
        }

        fn key(&self, key: Key) {
            let text: slint::SharedString = key.into();
            self.event(WindowEvent::KeyPressed { text: text.clone() });
            self.event(WindowEvent::KeyReleased { text });
        }

        /// The bell's centre in a window `height` tall.
        fn bell(height: f32) -> (f32, f32) {
            (22.0, height - 64.0)
        }

        fn selection(&self) -> (Option<u64>, bool) {
            self.controller.lock().unwrap().notification_selection()
        }

        fn center_open(&self) -> bool {
            self.controller.lock().unwrap().notification_center_open()
        }

        fn ids(&self) -> Vec<u64> {
            self.controller
                .lock()
                .unwrap()
                .notifications()
                .iter()
                .map(|n| n.id)
                .collect()
        }
    }

    /// A project whose run is still going when `refusals` adds are refused,
    /// settled afterwards: one failure record per refusal. The first toast is
    /// held while the run settles, so a slow settle cannot expire it.
    pub(crate) fn controller_with_refusals(name: &str, refusals: usize) -> AppController {
        let mut controller = common::controller_with_frames(name, 3);
        assert!(controller.start_fuse());
        for _ in 0..refusals {
            let refused = controller
                .add_frames(&[common::fixture_frame("mantis-64", 0)])
                .expect_err("a running job refuses an add");
            assert!(
                matches!(refused, focusforge_gui::entry::ImportRefused::JobRunning),
                "{refused:?}"
            );
            controller.hold_toast(true);
        }
        common::wait_for_settle(&mut controller, Duration::from_secs(60));
        controller.hold_toast(false);
        controller
    }

    /// Two unreported crash reports under a fresh data directory.
    fn crash_data_dir(name: &str) -> std::path::PathBuf {
        let data = common::tree(name);
        let crashes = data.join("crashes");
        fs::create_dir_all(&crashes).unwrap();
        for stamp in ["20260918T010203Z", "20260918T010204Z"] {
            fs::write(
                crashes.join(format!("{stamp}-focusforge-gui-panic.json")),
                "{\"format\":1,\"payload\":\"boom\"}",
            )
            .unwrap();
        }
        data
    }

    fn count_badge(app: &AppWindow) -> Option<String> {
        ElementQuery::from_root(app)
            .match_id("FFIconButton::count")
            .find_first()
            .map(|_| label(app, "FFIconButton::count"))
    }

    #[test]
    fn icon_bar_places_bell_above_settings() {
        for (width, height) in [(1440u32, 900u32), (1200, 760)] {
            let app = app_at(width, height);
            app.global::<Shell>().set_show_empty_state(false);
            app.global::<Shell>().set_projects_overlay_open(true);
            let (w, h) = (width as f32, height as f32);

            assert_rect(&app, "AppWindow::icon-bar", (0.0, 36.0, 45.0, h - 36.0));
            assert_rect(&app, "FFIconBar::bell", (6.0, h - 80.0, 32.0, 32.0));
            assert_rect(&app, "FFIconBar::settings", (6.0, h - 42.0, 32.0, 32.0));
            for id in [
                "AppWindow::toolbar",
                "AppWindow::canvas-ground",
                "AppWindow::bottom-bar",
                "AppWindow::projects-overlay",
            ] {
                assert_eq!(rect(&app, id).0, 45.0, "{id} at {width}x{height}");
            }
            assert_eq!(rect(&app, "AppWindow::bottom-bar").2, w - 45.0);
        }
    }

    fn button_rect(app: &AppWindow, label: &str) -> (f32, f32, f32, f32) {
        let found: Vec<_> = ElementQuery::from_root(app)
            .match_accessible_role(AccessibleRole::Button)
            .find_all()
            .into_iter()
            .filter(|b| b.accessible_label().as_deref() == Some(label))
            .collect();
        assert_eq!(found.len(), 1, "exactly one button named {label:?}");
        let (pos, size) = (found[0].absolute_position(), found[0].size());
        (pos.x, pos.y, size.width, size.height)
    }

    #[test]
    fn analytics_button_sits_under_the_calculator_button() {
        for height in [600u32, 760, 900] {
            let controller =
                common::controller_with_frames(&format!("shell_analytics_{height}"), 2);
            let rig = rig(controller, 1440, height);
            let h = height as f32;
            let calculator = button_rect(&rig.app, "Step calculator");
            let analytics = button_rect(&rig.app, "Analytics");
            assert_eq!(analytics.0, calculator.0, "same x at {height}");
            assert_eq!(
                (analytics.2, analytics.3),
                (calculator.2, calculator.3),
                "same size at {height}"
            );
            assert_eq!(calculator.1, 46.0, "calculator top at {height}");
            assert_eq!(analytics.1, calculator.1 + 38.0, "38 px below at {height}");

            assert_rect(&rig.app, "FFIconBar::bell", (6.0, h - 80.0, 32.0, 32.0));
            assert_rect(&rig.app, "FFIconBar::settings", (6.0, h - 42.0, 32.0, 32.0));

            // Declared after the rail, the button takes the click the rail's
            // ground would otherwise get.
            rig.controller
                .lock()
                .unwrap()
                .set_analytics_hold(Duration::from_secs(30));
            rig.click(
                analytics.0 + analytics.2 / 2.0,
                analytics.1 + analytics.3 / 2.0,
            );
            assert!(
                rig.controller.lock().unwrap().analytics_open(),
                "the click reaches the button at {height}"
            );
        }
    }

    #[test]
    fn unread_badge_counts_and_hides_at_zero() {
        let rig = rig(controller_with_refusals("shell_badge", 3), 1440, 900);
        assert_eq!(rig.app.global::<Shell>().get_notifications_unread(), 3);
        assert_eq!(count_badge(&rig.app).as_deref(), Some("3"));

        let (x, y) = Rig::bell(900.0);
        rig.click(x, y);
        assert!(rig.app.global::<Shell>().get_notification_center_open());
        assert_eq!(rig.app.global::<Shell>().get_notifications_unread(), 0);
        assert_eq!(count_badge(&rig.app), None, "no badge at zero");
    }

    #[test]
    fn the_bell_toggles_the_center() {
        let rig = rig(controller_with_refusals("shell_bell_toggle", 1), 1440, 900);
        let (x, y) = Rig::bell(900.0);
        rig.click(x, y);
        assert!(rig.center_open());
        rig.click(x, y);
        assert!(!rig.center_open(), "the bell closes an open center");
        assert!(!rig.app.global::<Shell>().get_notification_center_open());
        assert_eq!(
            rig.app.global::<Shell>().get_notifications_unread(),
            0,
            "closing reads nothing new"
        );
    }

    #[test]
    fn toast_activation_selects_its_record_after_later_events() {
        let rig = rig(controller_with_refusals("shell_toast_select", 3), 1440, 900);
        let ids = rig.ids();
        assert!(rig.app.global::<Shell>().get_toast_open());
        assert_eq!(
            rig.app.global::<Shell>().get_toast_id() as u64,
            ids[0],
            "the first record is up"
        );
        assert_eq!(rig.app.global::<Shell>().get_toast_kind(), "failure");
        assert_eq!(rig.app.global::<Shell>().get_toast_action(), "");

        rig.click_toast_card();
        assert!(!rig.app.global::<Shell>().get_toast_open());
        assert!(rig.center_open());
        assert_eq!(rig.selection(), (Some(ids[0]), true));
        let rows = rig.app.global::<Shell>().get_notification_rows();
        assert_eq!(slint::Model::row_count(&rows), 3);
        for (row, id) in (0..3).zip(ids.iter().rev()) {
            let view = slint::Model::row_data(&rows, row).unwrap();
            assert_eq!(view.id as u64, *id, "newest first");
            assert_eq!(view.selected, *id == ids[0]);
            assert_eq!(view.expanded, *id == ids[0]);
        }
    }

    #[test]
    fn a_closed_toast_lets_the_pointer_reach_the_canvas() {
        let rig = rig(controller_with_refusals("shell_closed_toast", 1), 1440, 900);
        rig.app.global::<Shell>().set_show_empty_state(false);
        rig.app.global::<Shell>().set_project_loaded(true);
        let reached = Rc::new(RefCell::new(0usize));
        rig.app.global::<Shell>().on_canvas_pointer({
            let reached = reached.clone();
            move |_, kind, _, _, _, _, _| {
                if kind == 0 {
                    *reached.borrow_mut() += 1;
                }
            }
        });

        assert!(rig.app.global::<Shell>().get_toast_open());

        rig.controller
            .lock()
            .unwrap()
            .expire_toast(Instant::now() + Duration::from_secs(7));
        focusforge_gui::bridge::push_toast(&rig.app, &rig.controller, &rig.slot);
        assert!(!rig.app.global::<Shell>().get_toast_open());
        rig.click(150.0, 800.0);
        assert!(*reached.borrow() > 0, "the closed toast takes no input");
    }

    #[test]
    fn center_keys_select_expand_and_escape_hands_focus_to_the_canvas() {
        let rig = rig(controller_with_refusals("shell_center_keys", 2), 1440, 900);
        let ids = rig.ids();
        let (x, y) = Rig::bell(900.0);
        rig.click(x, y);
        rig.settle_slide();
        assert!(rig.center_open());

        rig.key(Key::DownArrow);
        assert_eq!(
            rig.selection(),
            (Some(ids[1]), false),
            "the first row is the newest"
        );
        rig.key(Key::DownArrow);
        assert_eq!(rig.selection(), (Some(ids[0]), false));
        rig.key(Key::Return);
        assert_eq!(rig.selection(), (Some(ids[0]), true));

        rig.key(Key::Escape);
        assert!(!rig.center_open(), "Escape closes the center");
        assert!(
            !rig.controller.lock().unwrap().projects_overlay_open(),
            "Escape never opens Projects"
        );

        rig.key(Key::Return);
        assert!(
            !rig.center_open(),
            "focus is on the canvas, so Return does not open the center again"
        );
    }

    #[test]
    fn a_long_message_scrolls_inside_the_center() {
        let root = common::tree("shell_long_message");
        common::copy_frame(&root, "00.tif", 0);
        for i in 0..160 {
            let dir = root.join(format!("skipped-{i:03}"));
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("readme.txt"), b"not a frame").unwrap();
        }
        let mut controller = AppController::new();
        common::open_and_settle(&mut controller, &[root]);
        let rig = rig(controller, 1200, 760);
        assert_eq!(
            rig.app.global::<Shell>().get_toast_title(),
            "Some images were skipped"
        );
        assert_eq!(rig.app.global::<Shell>().get_toast_kind(), "info");

        rig.app
            .global::<Shell>()
            .invoke_toast_activated(rig.app.global::<Shell>().get_toast_id());
        let rows = rig.app.global::<Shell>().get_notification_rows();
        let view = slint::Model::row_data(&rows, 0).unwrap();
        assert!(view.expanded);
        assert!(
            view.message.starts_with("160 subfolders skipped: ")
                && view.message.contains("skipped-159"),
            "the count and every folder: {}",
            view.message
        );

        let (_, _, _, card) = rect(&rig.app, "FFNotificationRow::card");
        let (_, _, _, viewport) = rect(&rig.app, "FFNotificationCenter::scroller");
        assert!(
            card > viewport,
            "the expanded card ({card}) outgrows the list viewport ({viewport})"
        );
    }

    #[test]
    fn toast_hover_pauses_its_timer() {
        let rig = rig(controller_with_refusals("shell_toast_hover", 1), 1440, 900);
        let original = rig.controller.lock().unwrap().toast_deadline().unwrap();
        let running = || rig.slot.borrow().as_ref().is_some_and(|t| t.running());
        assert!(running(), "one timer is armed for the deadline");

        rig.move_to(150.0, 800.0);
        assert_eq!(rig.controller.lock().unwrap().toast_deadline(), None);
        assert!(!running(), "the same timer is stopped, not replaced");

        rig.move_to(900.0, 500.0);
        let resumed = rig.controller.lock().unwrap().toast_deadline().unwrap();
        assert!(resumed > original, "the time spent paused is added back");
        assert!(running());
    }

    #[test]
    fn a_brightness_row_names_the_frame_file() {
        let controller = common::every_frame_clamps("shell_brightness_row", Some(0));
        let project = controller.notifications()[0]
            .project_title
            .as_ref()
            .map(focusforge_gui::texts::english)
            .expect("a brightness record names its project");
        assert!(
            controller
                .notifications()
                .iter()
                .all(|n| n.kind == Kind::Warning)
        );

        for (note, file) in controller.notifications().iter().zip(["01.tif", "02.tif"]) {
            assert_eq!(
                focusforge_gui::texts::english(&note.title),
                "Brightness not fully matched"
            );
            let message = focusforge_gui::texts::english(&note.message);
            assert_eq!(
                message,
                format!("{file} could not be brought to the same brightness as the other frames.")
            );
            let lower = message.to_lowercase();
            for banned in ["target limited", "bound", "residual", "gain of", "frame 0"] {
                assert!(!lower.contains(banned), "{banned:?} in {message:?}");
            }
        }

        let rig = rig(controller, 1440, 900);
        assert_eq!(
            rig.app.global::<Shell>().get_toast_title(),
            "Brightness not fully matched"
        );
        assert_eq!(rig.app.global::<Shell>().get_toast_kind(), "warning");
        let (x, y) = Rig::bell(900.0);
        rig.click(x, y);
        let rows = rig.app.global::<Shell>().get_notification_rows();
        let contexts: Vec<String> = (0..slint::Model::row_count(&rows))
            .map(|i| {
                slint::Model::row_data(&rows, i)
                    .unwrap()
                    .context
                    .to_string()
            })
            .collect();
        assert_eq!(
            contexts.len(),
            2,
            "the excluded frame is not part of the run"
        );
        for (context, file) in contexts.iter().rev().zip(["01.tif", "02.tif"]) {
            assert!(
                context.starts_with(&format!("{project} · {file}")),
                "{context:?} names {file}"
            );
        }
    }

    #[test]
    fn a_failure_row_shows_the_cause_below_the_lead_sentence() {
        let root = common::tree("shell_failure_row");
        common::copy_frame(&root, "00.tif", 0);
        common::copy_frame(&root, "01.tif", 1);
        let mut controller = AppController::new();
        common::open_and_settle(&mut controller, std::slice::from_ref(&root));
        controller.set_scratch_root_for_test(common::tree("shell_failure_row_scratch"));
        std::fs::write(root.join("01.tif"), b"not a tiff any more").unwrap();
        assert!(controller.start_fuse());
        common::wait_for_settle(&mut controller, Duration::from_secs(60));
        let cause = controller
            .job_failure_message()
            .expect("a corrupted frame fails the run")
            .to_string();

        let rig = rig(controller, 1440, 900);
        rig.app.global::<Shell>().invoke_bell_activated();
        let rows = rig.app.global::<Shell>().get_notification_rows();
        let row = slint::Model::row_data(&rows, 0).expect("the failure has a row");
        assert_eq!(row.title, "Setup failed");
        assert_eq!(
            row.message,
            format!("01.tif can't be read. It may be damaged or changed.\n{cause}")
        );
    }

    #[test]
    fn a_crash_toast_carries_the_crash_kind() {
        let mut controller = AppController::new();
        controller.set_diagnostics_dirs(Some(crash_data_dir("shell_crash_toast")));
        controller.scan_crash_notice();
        let rig = rig(controller, 1440, 900);
        assert!(rig.app.global::<Shell>().get_toast_open());
        assert_eq!(rig.app.global::<Shell>().get_toast_kind(), "crash");
        assert_eq!(
            rig.app.global::<Shell>().get_toast_title(),
            "Last session crashed"
        );
    }

    /// The crash row's Diagnostics button opens the settings modal on its
    /// Diagnostics section, not on the section the modal last showed.
    #[test]
    fn crash_diagnostics_opens_settings_on_the_diagnostics_section() {
        let mut controller = AppController::new();
        controller.set_diagnostics_dirs(Some(crash_data_dir("shell_crash_diagnostics")));
        controller.scan_crash_notice();
        let rig = rig(controller, 1440, 900);
        assert_eq!(
            rig.app.global::<Shell>().get_settings_section().as_str(),
            "performance"
        );

        rig.app
            .global::<Shell>()
            .invoke_notification_diagnostics_requested(rig.ids()[0] as i32);

        assert!(rig.app.global::<Shell>().get_settings_open());
        assert_eq!(
            rig.app.global::<Shell>().get_settings_section().as_str(),
            "diagnostics"
        );
    }

    /// A controller whose saved working folder cannot be created: the start-up
    /// warning, which carries the folder action.
    fn controller_with_bad_working_folder(name: &str) -> AppController {
        let base = common::tree(name);
        let (config, data) = (base.join("config"), base.join("data"));
        fs::create_dir_all(&config).unwrap();
        fs::write(base.join("file"), b"x").unwrap();
        fs::write(
            config.join("settings.toml"),
            format!(
                "[storage]\nworking_folder = {:?}\n",
                base.join("file").join("folder").display().to_string()
            ),
        )
        .unwrap();
        let mut controller = AppController::new();
        controller.install_working_folder_in(Some(&config), Some(&data), false, false);
        controller
    }

    /// A run refused for the working folder's disk: the record carries the
    /// working folder action.
    fn controller_with_full_disk(name: &str) -> AppController {
        let mut controller = common::controller_with_frames(name, 2);
        controller.set_free_space_probe_for_test(Arc::new(|_| {
            Ok(focusforge_core::pipeline::VolumeSpace {
                volume: "work".into(),
                free: 0,
            })
        }));
        assert!(controller.start_fuse());
        common::wait_for_settle(&mut controller, Duration::from_secs(60));
        controller
    }

    /// A record that carries the folder action names it on its toast button and
    /// its expanded row, and both open Settings on the Storage section, while
    /// the toast card opens the center.
    // tier: synthetic; layer: GUI view
    #[test]
    fn notification_storage_action() {
        use slint::Model as _;

        // The first row's action id, read once the centre lists the records.
        let first_row_action = |rig: &Rig| {
            rig.controller.lock().unwrap().open_center();
            focusforge_gui::bridge::push_toast(&rig.app, &rig.controller, &rig.slot);
            let rows = rig.app.global::<Shell>().get_notification_rows();
            rows.row_data(0).unwrap().action.to_string()
        };

        let startup = rig(
            controller_with_bad_working_folder("shell_storage_action"),
            1440,
            900,
        );
        let shell = startup.app.global::<Shell>();
        assert_eq!(shell.get_toast_action(), "folder");
        assert_eq!(shell.get_settings_section().as_str(), "performance");
        shell.invoke_toast_action_activated(shell.get_toast_id());
        assert!(shell.get_settings_open());
        assert_eq!(shell.get_settings_section().as_str(), "storage");
        assert!(!shell.get_toast_open(), "the toast is dismissed");
        assert!(!startup.center_open(), "the centre stays shut");
        assert_eq!(first_row_action(&startup), "folder");

        let refused = rig(
            controller_with_full_disk("shell_storage_action_run"),
            1440,
            900,
        );
        let shell = refused.app.global::<Shell>();
        assert_eq!(shell.get_toast_action(), "working-folder");
        shell.invoke_toast_activated(shell.get_toast_id());
        assert!(refused.center_open(), "the card opens the centre");
        assert!(!shell.get_settings_open(), "and not Settings");
        assert_eq!(first_row_action(&refused), "working-folder");
        shell.invoke_notification_storage_requested(refused.ids()[0] as i32);
        assert!(shell.get_settings_open());
        assert_eq!(shell.get_settings_section().as_str(), "storage");
    }

    /// The icon bar and the center compose primitives and set no colour: the
    /// unread bell glyph and the muted close glyph are `FFIconButton`'s own.
    #[test]
    fn icon_bar_and_center_set_no_colour_themselves() {
        for file in [
            "shell/icon_bar.slint",
            "shell/notification_center.slint",
            "shell/analytics_overlay.slint",
        ] {
            let source = ui_source(file);
            for needle in [
                "color:",
                "background",
                "border-",
                "font-",
                "Theme.text-",
                "Theme.accent-",
                "Theme.surface-",
            ] {
                assert!(!source.contains(needle), "{file} sets {needle:?}");
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn crash_row_shows_the_failed_acknowledgement_error() {
        use std::os::unix::fs::PermissionsExt;

        let data = crash_data_dir("shell_crash_row");
        let crashes = data.join("crashes");
        let writable = fs::metadata(&crashes).unwrap().permissions();
        let mut controller = AppController::new();
        controller.set_diagnostics_dirs(Some(data));
        controller.scan_crash_notice();
        let rig = rig(controller, 1440, 900);
        let id = rig.ids()[0];
        rig.app.global::<Shell>().invoke_bell_activated();
        let row = || {
            slint::Model::row_data(&rig.app.global::<Shell>().get_notification_rows(), 0).unwrap()
        };
        assert_eq!(row().crash_state, "unacknowledged");

        fs::set_permissions(&crashes, fs::Permissions::from_mode(0o555)).unwrap();
        rig.app
            .global::<Shell>()
            .invoke_notification_acknowledge_requested(id as i32);
        let writable_now = fs::write(crashes.join("probe"), "x").is_ok();
        fs::set_permissions(&crashes, writable).unwrap();
        if writable_now {
            return; // privileged user: a read-only directory still accepts writes
        }
        let stored = rig.controller.lock().unwrap().notifications()[0]
            .crash
            .as_ref()
            .and_then(|c| c.error.clone())
            .expect("the refused write is stored");
        assert_eq!(row().crash_state, "failed");
        assert_eq!(row().crash_error, stored.as_str());

        rig.app
            .global::<Shell>()
            .invoke_notification_acknowledge_requested(id as i32);
        assert_eq!(row().crash_state, "acknowledged");
        assert_eq!(row().crash_error, "");
    }

    const PAGE: &str = "https://github.com/jjjsood/FocusForge/releases/tag/v999.0.0";

    /// Publishes the notice for a newer release, any version and address.
    fn newer_release(controller: &mut AppController, version: &str, url: &str) {
        controller.finish_update_check(focusforge_core::update::UpdateCheck::Newer {
            version: version.parse().unwrap(),
            url: url.into(),
        });
    }

    /// Records the addresses `rig`'s controller opens from now on; installing
    /// the window sets its own opener, so this comes after.
    fn record_pages(rig: &Rig) -> Arc<Mutex<Vec<String>>> {
        let opened: Arc<Mutex<Vec<String>>> = Arc::default();
        let recorder = opened.clone();
        rig.controller
            .lock()
            .unwrap()
            .set_url_opener(Arc::new(move |url| {
                recorder.lock().unwrap().push(url.to_owned())
            }));
        opened
    }

    /// A controller whose first toast offers `action`, `""` for none.
    fn controller_with_toast(action: &str, name: &str) -> AppController {
        match action {
            "" => controller_with_refusals(name, 1),
            "folder" => controller_with_bad_working_folder(name),
            "working-folder" => controller_with_full_disk(name),
            "download" => {
                let mut controller = AppController::new();
                newer_release(&mut controller, "999.0.0", PAGE);
                controller
            }
            "diagnostics" => {
                let mut controller = AppController::new();
                controller.set_diagnostics_dirs(Some(crash_data_dir(name)));
                controller.scan_crash_notice();
                controller
            }
            other => panic!("no toast action {other:?}"),
        }
    }

    fn bounds(element: &ElementHandle) -> (f32, f32, f32, f32) {
        let (position, size) = (element.absolute_position(), element.size());
        (position.x, position.y, size.width, size.height)
    }

    /// The center's row cards, top to bottom.
    fn row_cards(app: &AppWindow) -> Vec<(f32, f32, f32, f32)> {
        by_position(ElementQuery::from_root(app).match_id("FFNotificationRow::card"))
            .iter()
            .map(bounds)
            .collect()
    }

    /// How many rows draw their keyboard ring.
    fn rings(app: &AppWindow) -> usize {
        ElementQuery::from_root(app)
            .match_id("FFNotificationRow::ring")
            .find_all()
            .len()
    }

    fn crash_acknowledged(rig: &Rig) -> bool {
        rig.controller
            .lock()
            .unwrap()
            .notifications()
            .iter()
            .any(|n| n.crash.as_ref().is_some_and(|c| c.acknowledged))
    }

    /// `rig` with the center opened by the bell and slid in.
    fn open_by_bell(rig: &Rig) {
        let height = rig.app.window().size().height as f32;
        let (x, y) = Rig::bell(height);
        rig.click(x, y);
        rig.settle_slide();
        assert!(rig.center_open());
    }

    fn click_row(rig: &Rig, row: usize) {
        let (x, y, width, _) = row_cards(&rig.app)[row];
        rig.click(x + width / 2.0, y + 20.0);
    }

    // tier: synthetic; layer: GUI view
    #[test]
    fn notification_centre_rows_sit_in_the_drawer() {
        for (width, height) in [(1280u32, 800u32), (1200, 760)] {
            let name = format!("shell_drawer_{width}");
            let rig = rig(controller_with_refusals(&name, 3), width, height);
            open_by_bell(&rig);

            let (_, center_y, center_width, _) = rect(&rig.app, "AppWindow::notification-center");
            assert_eq!(center_width, 380.0);
            let (_, list_y, ..) = rect(&rig.app, "FFNotificationCenter::scroller");
            assert_eq!(list_y - center_y, 44.0, "the heading");
            assert_eq!(
                row_cards(&rig.app),
                [82.0, 136.0, 190.0].map(|y| (53.0, y, 364.0, 52.0)),
                "{width}x{height}"
            );
            for text in ["Notifications", "3", "This session"] {
                assert!(!label_rects(&rig.app, text).is_empty(), "{text:?}");
            }
            button_rect(&rig.app, "Close notifications");
            assert!(label_rects(&rig.app, "No notifications yet").is_empty());
        }

        let empty = rig(AppController::new(), 1280, 800);
        open_by_bell(&empty);
        assert!(row_cards(&empty.app).is_empty());
        assert!(!label_rects(&empty.app, "No notifications yet").is_empty());
        let heading = rect(&empty.app, "AppWindow::notification-center");
        let zeros = label_rects_in(&empty.app, "0", (heading.0, heading.1, heading.2, 44.0));
        assert!(
            zeros.iter().all(|r| r.0 >= heading.0 + heading.2),
            "no count at zero"
        );
    }

    // tier: synthetic; layer: GUI view
    #[test]
    fn toast_sits_bottom_left_of_the_canvas() {
        for (width, height) in [(1280u32, 800u32), (1200, 760)] {
            for (action, toast_height) in [("", 60.0), ("folder", 98.0)] {
                let case = format!("{width}x{height}, {action:?}");
                let name = format!("shell_toast_place_{width}_{action}");
                let controller = controller_with_toast(action, &name);
                let rig = rig(controller, width, height);
                let shell = rig.app.global::<Shell>();
                shell.set_show_empty_state(false);
                shell.set_project_loaded(true);

                let (_, pane_y, _, pane_height) = rect(&rig.app, "FFCanvas::pane-left");
                let (x, y, w, h) = rect(&rig.app, "FFToast::card");
                assert_eq!((x, w, h), (68.0, 320.0, toast_height), "{case}");
                assert_eq!(y + h, pane_y + pane_height - 12.0, "{case}");

                shell.set_live_stack_selected(true);
                let (_, bar_y, ..) = rect(&rig.app, "FFJogBar::bar");
                let (x, y, _, h) = rect(&rig.app, "FFToast::card");
                assert_eq!((x, y + h), (68.0, bar_y - 10.0), "{case}, Live");
            }
        }
    }

    // tier: synthetic; layer: GUI view
    #[test]
    fn bell_count_is_neutral() {
        for refusals in [2, 12] {
            let name = format!("shell_bell_count_{refusals}");
            let rig = rig(controller_with_refusals(&name, refusals), 1440, 900);
            assert_eq!(count_badge(&rig.app), Some(refusals.to_string()));
            let (x, y, width, height) = rect(&rig.app, "FFIconButton::count");
            assert_eq!(height, 16.0);
            if refusals < 10 {
                assert_eq!((x, y, width), (25.0, 900.0 - 82.0, 16.0), "a disc");
            } else {
                assert!(width > 16.0, "two digits widen it to a pill: {width}");
            }
        }
        let none = rig(AppController::new(), 1440, 900);
        assert_eq!(count_badge(&none.app), None);

        let source = ui_source("components/ff_icon_button.slint");
        let (_, badge) = source
            .split_once("if root.badge > 0:")
            .expect("the badge block");
        for token in ["Theme.text-primary", "Theme.surface-window"] {
            assert!(badge.contains(token), "the badge paints {token}");
        }
        assert!(!badge.contains("Theme.accent-"), "no accent on the badge");
    }

    // tier: synthetic; layer: GUI view
    #[test]
    fn toast_card_opens_the_centre_at_its_record() {
        for action in ["", "download", "folder", "diagnostics"] {
            for keyboard in [false, true] {
                let case = format!("{action:?}, keyboard {keyboard}");
                let name = format!("shell_card_{action}_{keyboard}");
                let rig = rig(controller_with_toast(action, &name), 1440, 900);
                let opened = record_pages(&rig);
                let shell = rig.app.global::<Shell>();
                let id = shell.get_toast_id() as u64;
                assert!(label_rects(&rig.app, "Open notification").is_empty());

                if keyboard {
                    rig.tab_to_toast();
                    // Held until the center is in, as a finger holds a key;
                    // focus on a panel still wholly off screen is dropped.
                    let text: slint::SharedString = Key::Return.into();
                    rig.event(WindowEvent::KeyPressed { text: text.clone() });
                    rig.settle_slide();
                    rig.event(WindowEvent::KeyReleased { text });
                } else {
                    rig.click_toast_card();
                }

                assert!(!shell.get_toast_open(), "{case}");
                assert!(rig.center_open(), "{case}");
                assert_eq!(rig.selection(), (Some(id), true), "{case}");
                assert!(!shell.get_settings_open(), "{case}");
                assert!(opened.lock().unwrap().is_empty(), "{case}");
                assert!(!crash_acknowledged(&rig), "{case}");
                assert_eq!(rings(&rig.app), usize::from(keyboard), "{case}");
            }
        }

        // The oldest of more records than the list shows: it scrolls into view.
        let rig = rig(controller_with_refusals("shell_card_scroll", 20), 1200, 760);
        assert_eq!(
            rig.app.global::<Shell>().get_toast_id() as u64,
            rig.ids()[0]
        );
        rig.click_toast_card();
        rig.settle_slide();
        let (_, list_y, _, list_height) = rect(&rig.app, "FFNotificationCenter::scroller");
        let selected = ElementQuery::from_root(&rig.app)
            .match_id("FFNotificationRow::card")
            .find_all()
            .into_iter()
            .find(|row| row.accessible_checked() == Some(true))
            .expect("the selected row is in view");
        let (_, y, _, height) = bounds(&selected);
        assert!(
            y >= list_y && y + height <= list_y + list_height,
            "the row at {y} + {height} lies outside the list {list_y} + {list_height}"
        );
    }

    // tier: synthetic; layer: GUI view
    #[test]
    fn toast_button_runs_the_record_action() {
        let labels = [
            ("folder", "Change folder", Some("storage")),
            ("working-folder", "Change working folder", Some("storage")),
            ("download", "Open download page", None),
            ("diagnostics", "Diagnostics", Some("diagnostics")),
        ];
        for (action, label, section) in labels {
            let name = format!("shell_button_{action}");
            let rig = rig(controller_with_toast(action, &name), 1440, 900);
            let opened = record_pages(&rig);
            let shell = rig.app.global::<Shell>();
            let (x, y, width, height) = button_rect(&rig.app, label);

            rig.click(x + width / 2.0, y + height / 2.0);

            assert!(!shell.get_toast_open(), "{action}");
            assert!(!rig.center_open(), "{action}");
            assert_eq!(shell.get_settings_open(), section.is_some(), "{action}");
            if let Some(section) = section {
                assert_eq!(shell.get_settings_section().as_str(), section, "{action}");
            }
            let pages: &[&str] = if action == "download" { &[PAGE] } else { &[] };
            assert_eq!(*opened.lock().unwrap(), pages, "{action}");
            assert_eq!(
                crash_acknowledged(&rig),
                action == "diagnostics",
                "{action}"
            );
        }

        let plain = rig(controller_with_refusals("shell_button_none", 1), 1440, 900);
        assert!(plain.app.global::<Shell>().get_toast_open());
        for (_, label, _) in labels {
            assert!(label_rects(&plain.app, label).is_empty(), "{label:?}");
        }

        for key in [Key::Return, Key::Space] {
            let name = "shell_button_keys";
            let rig = rig(controller_with_toast("download", name), 1440, 900);
            let opened = record_pages(&rig);
            rig.tab_to_toast();
            rig.key(Key::Tab);
            rig.key(key);
            assert_eq!(*opened.lock().unwrap(), [PAGE], "{key:?}");
            assert!(!rig.center_open(), "{key:?}: Tab left the card");
        }
    }

    // tier: synthetic; layer: GUI view
    #[test]
    fn notification_text_stays_inside_row_and_toast() {
        let version = format!("999.0.0-{}", "a".repeat(120));
        let path = format!("/home/{}", "frames".repeat(40));
        let title = format!("FocusForge {version} is available");
        let mut controller = AppController::new();
        newer_release(&mut controller, &version, &path);
        let rig = rig(controller, 1200, 760);
        // The title's own text inside `within`: too long for one `line`, it
        // wraps and the card grows to hold it.
        let title_text = |within: (f32, f32, f32, f32), line: f32| {
            let text = label_rects_in(&rig.app, &title, within)
                .into_iter()
                .find(|r| *r != within)
                .expect("the title is drawn");
            assert!(text.3 > line, "the title wraps: {}", text.3);
            assert!(
                text.1 + text.3 <= within.1 + within.3,
                "the title leaves its card"
            );
            text
        };

        let toast = rect(&rig.app, "FFToast::card");
        let (x, _, width, _) = title_text(toast, 18.0);
        let (close_x, ..) = button_rect(&rig.app, "Dismiss notification");
        assert!(x + width <= close_x, "toast title ends at {}", x + width);

        rig.click_toast_card();
        rig.settle_slide();
        let row = row_cards(&rig.app)[0];
        let (x, _, width, _) = title_text(row, 20.0);
        assert!(
            x + width <= row.0 + 307.0,
            "a marked title ends at {}, past the mark column",
            x + width
        );
        let (x, _, width, height) = label_rects_in(&rig.app, &path, row)[0];
        assert!(x + width <= row.0 + row.2, "the path leaves the row");
        assert!(height > 20.0, "the path breaks: {height}");

        rig.key(Key::Escape);
        rig.settle_slide();
        open_by_bell(&rig);
        let row = row_cards(&rig.app)[0];
        let at = rig.controller.lock().unwrap().notifications()[0].at.clone();
        let (time_x, ..) = label_rects_in(&rig.app, &at, row)[0];
        let (x, _, width, _) = title_text(row, 20.0);
        assert!(x + width <= time_x, "an unmarked title runs into the time");
    }

    // tier: synthetic; layer: GUI view
    #[test]
    fn the_row_ring_follows_the_keyboard() {
        let rig = rig(controller_with_refusals("shell_row_ring", 2), 1440, 900);
        open_by_bell(&rig);
        assert_eq!(rings(&rig.app), 0, "opened by the bell");
        click_row(&rig, 0);
        assert_eq!(rings(&rig.app), 0, "a mouse click");
        rig.key(Key::DownArrow);
        assert_eq!(rings(&rig.app), 1, "an arrow key");
        click_row(&rig, 0);
        assert_eq!(rings(&rig.app), 0, "a mouse click after the keyboard");
        rig.key(Key::Return);
        assert_eq!(rings(&rig.app), 1, "Return");
        click_row(&rig, 0);
        rig.key(Key::Tab);
        assert_eq!(rings(&rig.app), 0, "the keyboard left the list");
        rig.key(Key::Backtab);
        assert_eq!(rings(&rig.app), 1, "Tab back into the list");
    }

    // tier: synthetic; layer: GUI view
    #[test]
    fn a_row_folds_over_the_motion_time() {
        let rig = rig(controller_with_refusals("shell_row_fold", 1), 1440, 900);
        open_by_bell(&rig);
        let height = || row_cards(&rig.app)[0].3;
        let step = || {
            i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(60));
            slint::platform::update_timers_and_animations();
        };
        assert_eq!(height(), 52.0);

        click_row(&rig, 0);
        let started = height();
        step();
        let part_way = height();
        rig.settle_slide();
        let open = height();
        assert!(
            started < part_way && part_way < open,
            "opening: {started}, {part_way}, {open}"
        );

        rig.key(Key::Return);
        step();
        let part_way = height();
        rig.settle_slide();
        assert!(52.0 < part_way && part_way < open, "closing: {part_way}");
        assert_eq!(height(), 52.0);
    }

    // tier: synthetic; layer: GUI view
    #[test]
    fn a_newer_record_goes_in_above_the_open_row() {
        let rig = rig(controller_with_refusals("shell_row_newer", 1), 1440, 900);
        open_by_bell(&rig);
        click_row(&rig, 0);
        rig.settle_slide();
        let open = row_cards(&rig.app)[0].3;
        assert!(open > 52.0);

        newer_release(&mut rig.controller.lock().unwrap(), "999.0.0", PAGE);
        focusforge_gui::bridge::push_toast(&rig.app, &rig.controller, &rig.slot);

        let heights: Vec<f32> = row_cards(&rig.app).iter().map(|card| card.3).collect();
        assert_eq!(
            heights,
            [52.0, open],
            "the new row comes in closed and the open one keeps its height"
        );
    }
}

// --- Escape in the Settings modal -------------------------------------------

mod settings_escape {
    use super::*;
    use focusforge_gui::SettingsSection;
    use slint::platform::{Key, PointerEventButton, WindowEvent};
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::{Arc, Mutex};

    pub(super) struct Rig {
        pub(super) app: AppWindow,
        pub(super) controller: SharedController,
        _installed: focusforge_gui::bridge::Installed,
    }

    pub(super) fn rig() -> Rig {
        rig_with(Arc::new(Mutex::new(AppController::new())))
    }

    pub(super) fn rig_with(controller: SharedController) -> Rig {
        let app = app_at(1440, 900);
        app.window()
            .dispatch_event(WindowEvent::WindowActiveChanged(true));
        let installed = focusforge_gui::bridge::install(
            &app,
            controller.clone(),
            common::empty_canvas(),
            Rc::new(RefCell::new(None)),
        );
        Rig {
            app,
            controller,
            _installed: installed,
        }
    }

    impl Rig {
        fn event(&self, event: WindowEvent) {
            self.app.window().dispatch_event(event);
            slint::platform::update_timers_and_animations();
        }

        pub(super) fn open_settings(&self, section: SettingsSection) {
            self.app.global::<Shell>().invoke_settings_open_requested();
            self.app
                .global::<Shell>()
                .invoke_settings_section_selected(section.slug().into());
            slint::platform::update_timers_and_animations();
            assert!(self.app.global::<Shell>().get_settings_open());
        }

        fn escape(&self) {
            let text: slint::SharedString = Key::Escape.into();
            self.event(WindowEvent::KeyPressed { text: text.clone() });
            self.event(WindowEvent::KeyReleased { text });
        }

        pub(super) fn click_element(&self, id: &str) {
            let (x, y, w, h) = rect(&self.app, id);
            let position = slint::LogicalPosition::new(x + w / 2.0, y + h / 2.0);
            self.event(WindowEvent::PointerMoved { position });
            self.event(WindowEvent::PointerPressed {
                position,
                button: PointerEventButton::Left,
            });
            self.event(WindowEvent::PointerReleased {
                position,
                button: PointerEventButton::Left,
            });
        }

        pub(super) fn overlay_open(&self) -> bool {
            self.controller.lock().unwrap().projects_overlay_open()
        }
    }

    #[test]
    fn escape_closes_settings_from_each_section() {
        let rig = rig();
        for section in SettingsSection::ALL {
            rig.open_settings(section);
            rig.escape();
            assert!(
                !rig.app.global::<Shell>().get_settings_open(),
                "Escape closes Settings from {}",
                section.slug()
            );
        }
    }

    #[test]
    fn escape_closes_settings_after_a_text_field_held_focus() {
        let rig = rig();
        rig.open_settings(SettingsSection::Diagnostics);
        rig.click_element("FFDiagnosticsPanel::dest-field");
        rig.app
            .global::<Shell>()
            .invoke_settings_section_selected(SettingsSection::About.slug().into());
        slint::platform::update_timers_and_animations();
        rig.escape();
        assert!(
            !rig.app.global::<Shell>().get_settings_open(),
            "Escape closes Settings after the Save to field held focus and About was selected"
        );
    }

    #[test]
    fn escape_from_a_cap_field_closes_settings_and_commits_it() {
        let rig = rig();
        rig.controller.lock().unwrap().set_host_cap_unit("MiB");
        rig.open_settings(SettingsSection::Performance);
        focusforge_gui::bridge::push_performance_view(&rig.app, &rig.controller);
        let tab = performance_tab(&rig.app);
        let host = performance_cap_inputs(&tab).remove(0);

        host.mock_single_click(PointerEventButton::Left);
        for _ in 0..12 {
            press_key(&rig.app, Key::Backspace);
            press_key(&rig.app, Key::Delete);
        }
        type_into(&rig.app, "200");
        assert!(rig.app.global::<Shell>().get_settings_open());
        rig.escape();

        assert!(
            !rig.app.global::<Shell>().get_settings_open(),
            "Escape closes Settings while a number holds focus"
        );
        let row = rig.controller.lock().unwrap().performance_view().host_cap;
        assert_eq!(
            (row.text.as_str(), row.unit.label(), row.invalid),
            ("200", "MiB", false)
        );
    }

    #[test]
    fn escape_closes_an_open_unit_list_before_settings() {
        let rig = rig();
        rig.open_settings(SettingsSection::Performance);
        focusforge_gui::bridge::push_performance_view(&rig.app, &rig.controller);
        let tab = performance_tab(&rig.app);
        performance_unit_menus(&tab)[0].invoke_accessible_default_action();
        assert!(rig.controller.lock().unwrap().unit_list_open());
        assert!(
            rig.app
                .global::<Shell>()
                .get_performance()
                .host_cap
                .unit_open,
            "the list is drawn open"
        );

        rig.escape();
        assert!(
            rig.app.global::<Shell>().get_settings_open(),
            "the first Escape keeps Settings"
        );
        assert!(!rig.controller.lock().unwrap().unit_list_open());
        assert!(
            !rig.app
                .global::<Shell>()
                .get_performance()
                .host_cap
                .unit_open
        );

        rig.escape();
        assert!(
            !rig.app.global::<Shell>().get_settings_open(),
            "the second Escape closes Settings"
        );
    }

    /// Every list in Settings.
    #[derive(Clone, Copy, Debug)]
    enum List {
        Language,
        Images,
        HostUnit,
        VramUnit,
    }

    const LISTS: [List; 4] = [List::Language, List::Images, List::HostUnit, List::VramUnit];

    impl List {
        fn section(self) -> SettingsSection {
            match self {
                List::Language | List::Images => SettingsSection::Appearance,
                List::HostUnit | List::VramUnit => SettingsSection::Performance,
            }
        }
    }

    impl Rig {
        /// Opens `list` the way a click on its field does, leaving the focus
        /// on the modal.
        fn open_list(&self, list: List) {
            let shell = self.app.global::<Shell>();
            match list {
                List::Language => shell.invoke_appearance_language_menu_toggled(),
                List::Images => shell.invoke_appearance_menu_toggled(),
                List::HostUnit => shell.invoke_performance_host_unit_toggled(),
                List::VramUnit => shell.invoke_performance_vram_unit_toggled(),
            }
            slint::platform::update_timers_and_animations();
            assert!(self.list_drawn_open(list), "{list:?} opens");
        }

        fn list_drawn_open(&self, list: List) -> bool {
            let shell = self.app.global::<Shell>();
            match list {
                List::Language => shell.get_appearance_language_menu_open(),
                List::Images => shell.get_appearance_menu_open(),
                List::HostUnit => shell.get_performance().host_cap.unit_open,
                List::VramUnit => shell.get_performance().vram_cap.unit_open,
            }
        }

        fn assert_list_closed(&self, list: List, after: &str) {
            let controller = self.controller.lock().unwrap();
            let held_open = match list {
                List::Language => controller.appearance_language_menu_open(),
                List::Images => controller.appearance_menu_open(),
                List::HostUnit | List::VramUnit => controller.unit_list_open(),
            };
            assert!(!held_open, "{list:?} is held closed {after}");
            drop(controller);
            assert!(
                !self.list_drawn_open(list),
                "{list:?} is drawn closed {after}"
            );
        }
    }

    // tier: synthetic; layer: GUI view
    #[test]
    fn closing_settings_closes_every_list() {
        let rig = rig();
        for list in LISTS {
            rig.open_settings(list.section());
            rig.open_list(list);
            rig.app.global::<Shell>().invoke_settings_close_requested();
            rig.open_settings(list.section());
            rig.assert_list_closed(list, "when Settings opens again");
        }
    }

    // tier: synthetic; layer: GUI view
    #[test]
    fn switching_section_closes_every_list() {
        let rig = rig();
        for list in LISTS {
            rig.open_settings(list.section());
            rig.open_list(list);
            rig.open_settings(SettingsSection::About);
            rig.open_settings(list.section());
            rig.assert_list_closed(list, "after another section");
        }
    }

    // tier: synthetic; layer: GUI view
    #[test]
    fn escape_closes_every_open_list_before_settings() {
        let rig = rig();
        let opened: [&[List]; 5] = [
            &[List::Language],
            &[List::Images],
            &[List::HostUnit],
            &[List::VramUnit],
            &[List::Images, List::Language],
        ];
        for lists in opened {
            rig.open_settings(lists[0].section());
            for &list in lists {
                rig.open_list(list);
            }
            rig.escape();
            assert!(
                rig.app.global::<Shell>().get_settings_open(),
                "the first Escape keeps Settings with {lists:?} open"
            );
            for &list in lists {
                rig.assert_list_closed(list, "after Escape");
            }
            rig.escape();
            assert!(
                !rig.app.global::<Shell>().get_settings_open(),
                "the second Escape closes Settings after {lists:?}"
            );
        }
    }

    #[test]
    fn escape_closes_settings_and_leaves_the_overlay_to_the_next_escape() {
        let rig = rig();
        rig.controller.lock().unwrap().toggle_projects_overlay();
        rig.open_settings(SettingsSection::Performance);
        rig.escape();
        assert!(
            !rig.app.global::<Shell>().get_settings_open(),
            "the first Escape closes Settings"
        );
        assert!(
            rig.overlay_open(),
            "the projects overlay underneath stays open"
        );
        rig.escape();
        assert!(!rig.overlay_open(), "the second Escape closes the overlay");
    }
}

// --- The focus ring on selectors and fields ---------------------------------

mod focus_ring {
    use super::*;
    use focusforge_gui::{SettingsRow, SettingsSection};
    use slint::Model as _;
    use slint::platform::{Key, PointerEventButton};
    use std::sync::{Arc, Mutex};

    fn rings(app: &AppWindow) -> usize {
        ElementQuery::from_root(app)
            .match_id("FFFocusOutline::ring")
            .find_all()
            .len()
    }

    fn selector(app: &AppWindow, name: &str) -> ElementHandle {
        ElementQuery::from_root(app)
            .match_descendants()
            .match_accessible_role(AccessibleRole::Combobox)
            .match_accessible_label(name)
            .find_first()
            .unwrap_or_else(|| panic!("no selector {name:?}"))
    }

    /// The settings panel's selector of `row`; several share one name.
    fn row_selector(app: &AppWindow, row: &SettingsRow) -> ElementHandle {
        ElementQuery::from_root(app)
            .match_descendants()
            .match_accessible_role(AccessibleRole::Combobox)
            .match_accessible_label(row.label.as_str())
            .find_all()
            .into_iter()
            .find(|found| found.accessible_value().as_ref() == Some(&row.value_text))
            .unwrap_or_else(|| panic!("no selector {:?}", row.label))
    }

    fn ringed(selector: &ElementHandle) -> bool {
        selector
            .query_descendants()
            .match_id("FFFocusOutline::ring")
            .find_first()
            .is_some()
    }

    fn tab_to(app: &AppWindow, selector: &dyn Fn() -> ElementHandle) {
        for _ in 0..60 {
            press_key(app, Key::Tab);
            if ringed(&selector()) {
                return;
            }
        }
        panic!("Tab never reached the selector");
    }

    fn click(element: &ElementHandle) {
        element.mock_single_click(PointerEventButton::Left);
        slint::platform::update_timers_and_animations();
    }

    /// The window on the stacking settings, the align section unfolded.
    fn stacking_settings(name: &str) -> settings_escape::Rig {
        let mut controller = common::controller_with_frames(name, 2);
        controller.set_align_algorithm("pyramidal-ecc");
        controller.toggle_section_more("align");
        let rig = settings_escape::rig_with(Arc::new(Mutex::new(controller)));
        // Tall enough to mount every row, the fuse method included.
        rig.app
            .window()
            .set_size(slint::PhysicalSize::new(1440, 1600));
        rig.app.global::<Shell>().set_project_loaded(true);
        rig.app.global::<Shell>().set_dock_tab("settings".into());
        push(&rig);
        rig
    }

    fn push(rig: &settings_escape::Rig) {
        focusforge_gui::bridge::push_settings_panel(&rig.app, &rig.controller.lock().unwrap());
        common::settle_slide();
    }

    /// The first `kind` row that offers more than one choice.
    fn row(rig: &settings_escape::Rig, kind: &str) -> SettingsRow {
        rig.app
            .global::<Shell>()
            .get_settings_rows()
            .iter()
            .find(|row| row.kind == kind && row.choice_ids.row_count() > 1)
            .unwrap_or_else(|| panic!("no {kind} row"))
    }

    /// Every parameter of the panel with the value it shows.
    fn values(rig: &settings_escape::Rig) -> Vec<(String, String)> {
        rig.app
            .global::<Shell>()
            .get_settings_rows()
            .iter()
            .map(|row| (row.id.to_string(), row.value_text.to_string()))
            .collect()
    }

    /// The choice next to the selected one, and the arrows leading there and
    /// back.
    fn neighbour(row: &SettingsRow) -> (usize, Key, Key) {
        let at = row
            .choice_ids
            .iter()
            .position(|id| id == row.selected)
            .expect("the selected choice is listed");
        if at + 1 < row.choice_ids.row_count() {
            (at + 1, Key::DownArrow, Key::UpArrow)
        } else {
            (at - 1, Key::UpArrow, Key::DownArrow)
        }
    }

    fn pick_by_mouse(rig: &settings_escape::Rig, kind: &str, choice: usize) {
        let row = row(rig, kind);
        click(&row_selector(&rig.app, &row));
        push(rig);
        let label = row.choices.row_data(choice).expect("the choice exists");
        let option = ElementQuery::from_root(&rig.app)
            .match_id("FFMenuList::option-row")
            .find_all()
            .into_iter()
            .find(|option| option.accessible_label().as_ref() == Some(&label))
            .unwrap_or_else(|| panic!("no option {label:?}"));
        click(&option);
        push(rig);
    }

    // tier: mantis-64; layer: GUI view
    #[test]
    fn the_highlighted_menu_entry_is_visible() {
        let rig = stacking_settings("menu_tint_settings");
        let start = row(&rig, "enum");
        let (other, there, back) = neighbour(&start);
        let chosen = start
            .choice_ids
            .iter()
            .position(|id| id == start.selected)
            .expect("the selected choice is listed");
        let label = |at: usize| start.choices.row_data(at).expect("the choice exists");
        let press = |key: Key| {
            press_key(&rig.app, key);
            push(&rig);
        };
        let options = || all(&rig.app, "FFMenuList::option-row");
        // The labels of the entries that draw a tint.
        let tinted = || -> Vec<slint::SharedString> {
            options()
                .iter()
                .filter(|option| {
                    option
                        .query_descendants()
                        .match_id("FFMenuList::tint")
                        .find_first()
                        .is_some()
                })
                .filter_map(|option| option.accessible_label())
                .collect()
        };

        tab_to(&rig.app, &|| row_selector(&rig.app, &start));
        press(Key::Return);
        assert_eq!(tinted(), [label(chosen)], "opened on the chosen entry");
        press(there);
        assert_eq!(tinted(), [label(other)], "an arrow moves the tint");
        press(back);
        assert_eq!(tinted(), [label(chosen)], "and back");

        let at = options()
            .iter()
            .position(|option| option.accessible_label() == Some(label(other)))
            .expect("the other entry is listed");
        hover(&rig.app, "FFMenuList::option-row", at);
        let mut both = [chosen, other];
        both.sort_unstable();
        assert_eq!(
            tinted(),
            both.map(label),
            "the entry under the pointer has its own"
        );
        move_pointer(&rig.app, slint::LogicalPosition::new(0.0, 0.0));
        assert_eq!(tinted(), [label(chosen)], "gone with the pointer");
    }

    // tier: mantis-64; layer: GUI view
    #[test]
    fn a_mouse_opened_selector_draws_no_ring() {
        let rig = stacking_settings("mouse_ring_settings");
        let start = row(&rig, "enum");
        click(&row_selector(&rig.app, &row(&rig, "enum")));
        push(&rig);
        assert!(row(&rig, "enum").menu_open);
        assert_eq!(rings(&rig.app), 0, "an open settings selector");
        click(&row_selector(&rig.app, &row(&rig, "enum")));
        push(&rig);
        pick_by_mouse(&rig, "enum", neighbour(&start).0);
        assert!(!row(&rig, "enum").menu_open);
        assert_eq!(rings(&rig.app), 0, "a picked settings selector");

        let rig = settings_escape::rig();
        rig.open_settings(SettingsSection::Appearance);
        let open = || {
            rig.app
                .global::<Shell>()
                .get_appearance_language_menu_open()
        };
        click(&selector(&rig.app, "Language"));
        assert!(open());
        assert_eq!(rings(&rig.app), 0, "the open language selector");
        click(&selector(&rig.app, "Language"));
        assert!(!open());
        assert_eq!(rings(&rig.app), 0, "the closed language selector");

        rig.open_settings(SettingsSection::Performance);
        focusforge_gui::bridge::push_performance_view(&rig.app, &rig.controller);
        let tab = performance_tab(&rig.app);
        click(&performance_unit_menus(&tab)[0]);
        focusforge_gui::bridge::push_performance_view(&rig.app, &rig.controller);
        assert!(rig.controller.lock().unwrap().unit_list_open());
        assert_eq!(rings(&rig.app), 0, "an open unit selector");
        click(&open_unit_option(&tab, "MiB"));
        focusforge_gui::bridge::push_performance_view(&rig.app, &rig.controller);
        assert!(!rig.controller.lock().unwrap().unit_list_open());
        assert_eq!(rings(&rig.app), 0, "a picked unit selector");

        rig.open_settings(SettingsSection::Appearance);
        let language = || selector(&rig.app, "Language");
        tab_to(&rig.app, &language);
        for key in [Key::Return, Key::Space] {
            press_key(&rig.app, key);
            common::settle_slide();
            assert!(
                rig.app
                    .global::<Shell>()
                    .get_appearance_language_menu_open()
            );
            assert!(ringed(&language()), "opened from the keyboard");
            press_key(&rig.app, Key::Escape);
            assert!(ringed(&language()), "closed from the keyboard");
        }
    }

    /// The text field inside the element `id`.
    fn text_field(app: &AppWindow, id: &str) -> ElementHandle {
        ElementQuery::from_root(app)
            .match_id(id)
            .find_first()
            .unwrap_or_else(|| panic!("no {id}"))
            .query_descendants()
            .match_type_name("FFTextField")
            .find_first()
            .unwrap_or_else(|| panic!("no text field in {id}"))
    }

    fn typed(field: &ElementHandle) -> String {
        field
            .query_descendants()
            .match_id("FFTextField::input")
            .find_first()
            .expect("its text input")
            .accessible_value()
            .unwrap_or_default()
            .to_string()
    }

    /// Clicks `field` and types `key`: the field has the cursor and nothing
    /// draws an outline.
    fn click_and_type(app: &AppWindow, field: &dyn Fn() -> ElementHandle, key: &str) {
        let before = typed(&field());
        click(&field());
        assert_eq!(rings(app), 0, "clicked, showing {before:?}");
        common::type_into(app, key);
        let after = typed(&field());
        assert_eq!(after.len(), before.len() + 1, "{before:?} -> {after:?}");
        assert!(after.contains(key), "{after:?}");
        assert_eq!(rings(app), 0, "typing into {after:?}");
    }

    // tier: synthetic; layer: GUI view
    #[test]
    fn a_click_into_a_text_field_draws_no_focus_outline() {
        let rig = settings_escape::rig();
        rig.open_settings(SettingsSection::Performance);
        click_and_type(
            &rig.app,
            &|| text_field(&rig.app, "FFPerformanceTab::host-size"),
            "5",
        );

        for (section, id) in [
            (
                SettingsSection::Diagnostics,
                "FFDiagnosticsPanel::dest-field",
            ),
            (SettingsSection::Storage, "FFStorageTab::log-folder"),
        ] {
            rig.open_settings(section);
            click_and_type(&rig.app, &|| text_field(&rig.app, id), "x");
        }

        let config = tempfile::tempdir().expect("temporary folder");
        let live = common::headless(AppController::with_capture_config_dir(Some(
            config.path().to_path_buf(),
        )));
        live.controller.lock().unwrap().take_live_stack();
        live.pump();
        live.app
            .window()
            .dispatch_event(slint::platform::WindowEvent::WindowActiveChanged(true));
        live.app
            .global::<Shell>()
            .invoke_rig_new_profile_requested();
        live.pump();
        common::settle_slide();
        // The name is the overlay's topmost text field.
        let name = || {
            let overlay = ElementQuery::from_root(&live.app)
                .match_id("AppWindow::rig-overlay")
                .find_first()
                .expect("the rig settings");
            by_position(overlay.query_descendants().match_type_name("FFTextField")).remove(0)
        };
        click_and_type(&live.app, &name, "x");

        rig.open_settings(SettingsSection::Appearance);
        assert_eq!(rings(&rig.app), 0);
        let shell = rig.app.global::<Shell>();
        shell.set_appearance_menu_focused(true);
        assert!(
            ringed(&selector(&rig.app, "Show images as")),
            "focused by its caller"
        );
        shell.set_appearance_menu_open(true);
        common::settle_slide();
        assert!(
            ringed(&selector(&rig.app, "Show images as")),
            "and while open"
        );
    }

    // tier: synthetic; layer: GUI view
    #[test]
    fn tab_into_a_text_field_draws_the_focus_outline() {
        use slint::platform::WindowEvent;

        let rig = settings_escape::rig();
        let send = |event: WindowEvent| {
            rig.app.window().dispatch_event(event);
            slint::platform::update_timers_and_animations();
        };
        let press = |key: Key| {
            press_key(&rig.app, key);
            slint::platform::update_timers_and_animations();
        };
        let reactivate = || {
            send(WindowEvent::WindowActiveChanged(false));
            send(WindowEvent::WindowActiveChanged(true));
        };
        rig.open_settings(SettingsSection::Storage);
        let field = || text_field(&rig.app, "FFStorageTab::log-folder");
        let (at, size) = (field().absolute_position(), field().size());
        move_pointer(
            &rig.app,
            slint::LogicalPosition::new(at.x + size.width / 2.0, at.y + size.height / 2.0),
        );
        assert_eq!(rings(&rig.app), 0);
        tab_to(&rig.app, &field);
        assert_eq!(rings(&rig.app), 1, "with the pointer resting on it");

        press(Key::Backtab);
        assert!(!ringed(&field()), "one press leaves the field");
        assert_eq!(rings(&rig.app), 1, "and reaches the stop before it");
        let tab: slint::SharedString = Key::Tab.into();
        send(WindowEvent::KeyPressed { text: tab.clone() });
        assert!(!ringed(&field()), "not yet while Tab is held");
        send(WindowEvent::KeyReleased { text: tab });
        assert!(ringed(&field()), "from the release");

        reactivate();
        assert!(!ringed(&field()), "focus without a Tab");
        press(Key::Backtab);
        press(Key::Tab);
        assert!(ringed(&field()));

        let before = typed(&field());
        click(&field());
        assert_eq!(rings(&rig.app), 0, "a click into the ringed field");
        common::type_into(&rig.app, "x");
        // One more character, not a replaced selection: the click placed the
        // cursor.
        assert_eq!(typed(&field()).len(), before.len() + 1);
        reactivate();
        assert_eq!(rings(&rig.app), 0, "a clicked field, reactivated");

        rig.open_settings(SettingsSection::Diagnostics);
        let dest = || text_field(&rig.app, "FFDiagnosticsPanel::dest-field");
        rig.app.global::<Shell>().set_diagnostics_busy(true);
        let before = typed(&dest());
        click(&dest());
        common::type_into(&rig.app, "x");
        assert_eq!(typed(&dest()), before, "a disabled field takes no click");
        for _ in 0..60 {
            press(Key::Tab);
            assert!(!ringed(&dest()), "a disabled field takes no Tab");
        }
        rig.app.global::<Shell>().set_diagnostics_busy(false);
        tab_to(&rig.app, &dest);
    }

    // tier: mantis-64; layer: GUI view
    #[test]
    fn settings_selector_works_from_the_keyboard() {
        let rig = stacking_settings("keyboard_ring_settings");
        let start = row(&rig, "enum");
        let (other, there, back) = neighbour(&start);
        let other_id = start.choice_ids.row_data(other).expect("the choice exists");
        let shown = || {
            let row = row(&rig, "enum");
            (row.menu_open, row.selected)
        };
        let press = |key: Key| {
            press_key(&rig.app, key);
            push(&rig);
        };
        let initial = values(&rig);

        tab_to(&rig.app, &|| row_selector(&rig.app, &start));
        press(Key::Return);
        assert_eq!(shown(), (true, start.selected.clone()), "Return opens");
        press(there);
        assert_eq!(shown(), (true, start.selected.clone()), "an arrow moves");
        press(Key::Return);
        assert_eq!(shown(), (false, other_id.clone()), "Return accepts");
        let by_keyboard = values(&rig);

        press(Key::Space);
        assert_eq!(shown(), (true, other_id.clone()), "Space opens");
        press(back);
        press(Key::Space);
        assert_eq!(shown(), (false, start.selected.clone()), "Space accepts");

        press(Key::Return);
        press(there);
        press(Key::Escape);
        assert_eq!(shown(), (false, start.selected.clone()), "Escape");
        assert_eq!(values(&rig), initial);

        pick_by_mouse(&rig, "enum", other);
        assert_eq!(values(&rig), by_keyboard, "a mouse pick sets the same");

        let algorithm = row(&rig, "picker");
        let (other, there, _) = neighbour(&algorithm);
        let other_id = algorithm
            .choice_ids
            .row_data(other)
            .expect("the choice exists");
        tab_to(&rig.app, &|| row_selector(&rig.app, &algorithm));
        press(Key::Return);
        press(there);
        press(Key::Return);
        assert_eq!(row(&rig, "picker").selected, other_id, "the algorithm");
    }
}

pub(crate) mod dialog_close {
    use std::cell::Cell;
    use std::rc::Rc;

    use super::*;

    pub(crate) type Counts = Vec<(&'static str, Rc<Cell<u32>>)>;

    /// Counts every argument-free callback the modal dialogs raise.
    macro_rules! count_callbacks {
        ($app:expr, $($on:ident => $name:literal),* $(,)?) => {{
            let mut counts: Counts = Vec::new();
            $({
                let count = Rc::new(Cell::new(0u32));
                let hit = count.clone();
                $app.global::<Shell>().$on(move || hit.set(hit.get() + 1));
                counts.push(($name, count));
            })*
            counts
        }};
    }

    pub(crate) fn count_dialog_callbacks(app: &AppWindow) -> Counts {
        count_callbacks!(app,
            on_question_open_as_one => "question-open-as-one",
            on_question_open_as_many => "question-open-as-many",
            on_question_cancelled => "question-cancelled",
            on_refusal_dismissed => "refusal-dismissed",
            on_refusal_confirmed => "refusal-confirmed",
            on_mismatch_open_anyway => "mismatch-open-anyway",
            on_mismatch_locate_frames => "mismatch-locate-frames",
            on_mismatch_cancelled => "mismatch-cancelled",
            on_sources_missing_locate_frames => "sources-missing-locate-frames",
            on_sources_missing_closed => "sources-missing-closed",
            on_export_confirmed => "export-confirmed",
            on_export_cancelled => "export-cancelled",
            on_frame_warning_cancelled => "frame-warning-cancelled",
            on_frame_warning_secondary_pressed => "frame-warning-secondary-pressed",
            on_frame_warning_tertiary_pressed => "frame-warning-tertiary-pressed",
            on_frame_warning_confirmed => "frame-warning-confirmed",
            on_divergence_discarded => "divergence-discarded",
            on_divergence_kept => "divergence-kept",
            on_close_guard_cancelled => "close-guard-cancelled",
            on_close_guard_secondary_pressed => "close-guard-secondary-pressed",
            on_close_guard_confirmed => "close-guard-confirmed",
            on_checkpoint_delete_cancelled => "checkpoint-delete-cancelled",
            on_checkpoint_delete_confirmed => "checkpoint-delete-confirmed",
        )
    }

    pub(crate) fn fired(counts: &Counts) -> Vec<(&'static str, u32)> {
        counts
            .iter()
            .map(|(name, count)| (*name, count.get()))
            .filter(|(_, count)| *count > 0)
            .collect()
    }

    /// A dialog: how to open it, the `AppWindow` callback its own cancel
    /// raises, and its panel size. `INCLUDED` lists those that carry the
    /// close control.
    pub(crate) struct Dialog {
        pub(crate) type_name: &'static str,
        pub(crate) label: &'static str,
        pub(crate) cancel: &'static str,
        pub(crate) panel: (f32, f32),
        pub(crate) open: fn(&AppWindow),
    }

    pub(crate) const INCLUDED: [Dialog; 7] = [
        Dialog {
            type_name: "FFFrameSetWarning",
            label: "frame-set warning",
            cancel: "frame-warning-cancelled",
            panel: (480.0, 300.0),
            open: |app| app.global::<Shell>().set_frame_warning_open(true),
        },
        Dialog {
            type_name: "FFCloseGuard",
            label: "close guard",
            cancel: "close-guard-cancelled",
            panel: (480.0, 300.0),
            open: |app| app.global::<Shell>().set_close_guard_open(true),
        },
        Dialog {
            type_name: "FFCheckpointDelete",
            label: "checkpoint delete",
            cancel: "checkpoint-delete-cancelled",
            panel: (560.0, 316.0),
            open: |app| app.global::<Shell>().set_checkpoint_delete_open(true),
        },
        Dialog {
            type_name: "FFFingerprintMismatch",
            label: "fingerprint mismatch",
            cancel: "mismatch-cancelled",
            panel: (600.0, 362.0),
            open: |app| app.global::<Shell>().set_mismatch_open(true),
        },
        Dialog {
            type_name: "FFSourcesMissing",
            label: "sources missing",
            cancel: "sources-missing-closed",
            panel: (540.0, 330.0),
            open: |app| app.global::<Shell>().set_sources_missing_open(true),
        },
        Dialog {
            type_name: "FFExportDialog",
            label: "export, ready",
            cancel: "export-cancelled",
            panel: (560.0, 325.0),
            open: |app| {
                app.global::<Shell>().set_export_stage("ready".into());
                app.global::<Shell>().set_export_open(true);
            },
        },
        Dialog {
            type_name: "FFExportDialog",
            label: "export, refused",
            cancel: "export-cancelled",
            panel: (560.0, 325.0),
            open: |app| {
                app.global::<Shell>().set_export_stage("refused".into());
                app.global::<Shell>().set_export_open(true);
            },
        },
    ];

    /// The grouping question: Cancel, Escape and the footer's two choices,
    /// no close control.
    pub(crate) const GROUPING: Dialog = Dialog {
        type_name: "FFGroupingQuestion",
        label: "grouping question",
        cancel: "question-cancelled",
        panel: (480.0, 224.0),
        open: |app| app.global::<Shell>().set_question_open(true),
    };

    fn dialog_root(app: &AppWindow, type_name: &str) -> ElementHandle {
        ElementQuery::from_root(app)
            .match_descendants()
            .match_type_name(type_name)
            .find_first()
            .unwrap_or_else(|| panic!("no {type_name} in the window"))
    }

    fn close_buttons(root: &ElementHandle) -> Vec<ElementHandle> {
        root.query_descendants()
            .match_type_name("FFIconButton")
            .match_predicate(|e| e.accessible_label().as_deref() == Some("Close dialog"))
            .find_all()
    }

    fn close_button(app: &AppWindow, dialog: &Dialog) -> ElementHandle {
        let mut found = close_buttons(&dialog_root(app, dialog.type_name));
        assert_eq!(
            found.len(),
            1,
            "{}: exactly one Close dialog control",
            dialog.label
        );
        found.remove(0)
    }

    fn panel_of(root: &ElementHandle) -> ElementHandle {
        root.query_descendants()
            .match_id("FFModalPanel::panel")
            .find_first()
            .expect("the dialog's own panel")
    }

    fn click(handle: &ElementHandle) {
        handle.mock_single_click(slint::platform::PointerEventButton::Left);
    }

    #[test]
    fn dialog_close_button_acts_as_cancel() {
        for dialog in &INCLUDED {
            let app = app_at(1440, 900);
            let counts = count_dialog_callbacks(&app);
            (dialog.open)(&app);
            let button = close_button(&app, dialog);
            assert_eq!(button.accessible_role(), Some(AccessibleRole::Button));
            if matches!(dialog.label, "sources missing" | "export, refused") {
                let footer = dialog_root(&app, dialog.type_name)
                    .query_descendants()
                    .match_type_name("FFButton")
                    .match_predicate(|e| e.accessible_label().as_deref() == Some("Close"))
                    .find_all();
                assert_eq!(footer.len(), 1, "{}: one footer Close", dialog.label);
                assert_ne!(
                    footer[0].absolute_position(),
                    button.absolute_position(),
                    "{}: the footer Close is a different element",
                    dialog.label
                );
            }
            click(&button);
            assert_eq!(
                fired(&counts),
                [(dialog.cancel, 1)],
                "{}: the Close dialog control raises its own cancel once and nothing else",
                dialog.label
            );
        }
    }

    /// The refused export stage's rows as `(top, bottom)`, top to bottom,
    /// and the footer's top (the bottom of the 184 px content area).
    fn refusal_rows(lines: Vec<String>) -> (Vec<(f32, f32)>, f32) {
        let app = app_at(1440, 900);
        app.global::<Shell>()
            .set_export_refusal_lines(slint::ModelRc::new(slint::VecModel::from(
                lines.into_iter().map(Into::into).collect::<Vec<_>>(),
            )));
        (INCLUDED[6].open)(&app);
        let root = dialog_root(&app, "FFExportDialog");
        let rows = by_position(root.query_descendants().match_type_name("FFErrorRow"))
            .iter()
            .map(|row| {
                let top = row.absolute_position().y;
                (top, top + row.size().height)
            })
            .collect();
        let footer = dialog_root(&app, "FFDialogFooter").absolute_position().y;
        (rows, footer)
    }

    #[test]
    fn export_refusal_lines_wrap_and_stack_by_height() {
        use focusforge_core::project::ProjectError;
        use focusforge_gui::job::{ExportError, export_refusal_lines};

        let dng: Vec<String> =
            export_refusal_lines(&ExportError::Project(ProjectError::ExportDngNeedsRaw {
                path: "mantis.ffp".into(),
            }))
            .iter()
            .map(focusforge_gui::texts::english)
            .collect();
        assert_eq!(dng.len(), 1, "the DNG refusal is one line");
        let short = "mantis_014.tif — missing".to_string();

        let (rows, footer) = refusal_rows(dng.clone());
        assert_eq!(rows.len(), 1, "one row for the DNG line");
        let (top, bottom) = rows[0];
        assert!(
            bottom - top > 16.0 + EPS,
            "the long DNG line wraps: row is {} px tall, one row is 16",
            bottom - top
        );
        assert!(
            bottom <= footer,
            "the wrapped row ends at {bottom}, inside the content area above the footer at {footer}"
        );

        let mut lines = dng;
        lines.push(short.clone());
        let (rows, footer) = refusal_rows(lines);
        assert_eq!(rows.len(), 2, "one row per line");
        assert!(
            rows[1].0 >= rows[0].1 - EPS,
            "the second row starts at {}, below the wrapped first row's bottom {}",
            rows[1].0,
            rows[0].1
        );
        assert!(
            rows[1].1 <= footer,
            "the second row ends at {}, above the footer at {footer}",
            rows[1].1
        );

        let (rows, footer) = refusal_rows(vec![short]);
        assert_eq!(rows.len(), 1, "one row for the short line");
        let (top, bottom) = rows[0];
        assert!(
            (bottom - top - 16.0).abs() < EPS,
            "a short line keeps its 16 px row, got {}",
            bottom - top
        );
        // Heading (18 px) plus 8 px of space below the content area's top.
        let expected_top = footer - 184.0 + 18.0 + 8.0;
        assert!(
            (top - expected_top).abs() < EPS,
            "the short row sits at {top}, directly under the heading at {expected_top}"
        );
    }

    // tier: synthetic; layer: GUI view
    #[test]
    fn grouping_question_footer_raises_each_choice() {
        let labels = ["Cancel", "Open as one project", "Open as 2 projects"];
        let raised = [
            "question-cancelled",
            "question-open-as-one",
            "question-open-as-many",
        ];
        for (index, name) in raised.into_iter().enumerate() {
            let app = app_at(1440, 900);
            app.global::<Shell>().set_question_project_count(2);
            let counts = count_dialog_callbacks(&app);
            (GROUPING.open)(&app);
            let root = dialog_root(&app, GROUPING.type_name);
            assert_eq!(
                (panel_of(&root).size().width, panel_of(&root).size().height),
                GROUPING.panel
            );
            let footer = root
                .query_descendants()
                .match_type_name("FFDialogFooter")
                .find_first()
                .expect("the question draws the standard footer");
            let mut buttons = footer
                .query_descendants()
                .match_type_name("FFButton")
                .find_all();
            buttons.sort_by(|a, b| a.absolute_position().x.total_cmp(&b.absolute_position().x));
            let found: Vec<_> = buttons
                .iter()
                .map(|b| b.accessible_label().unwrap_or_default().to_string())
                .collect();
            assert_eq!(found, labels, "Cancel left, the two choices right");
            click(&buttons[index]);
            assert_eq!(
                fired(&counts),
                [(name, 1)],
                "{}: pressing {} raises {name} once and nothing else",
                GROUPING.label,
                labels[index]
            );
        }
    }

    // tier: synthetic; layer: GUI view
    #[test]
    fn grouping_question_over_mixed_file_kinds_offers_only_the_split() {
        let app = app_at(1440, 900);
        app.global::<Shell>().set_question_project_count(2);
        app.global::<Shell>().set_question_mixed_kinds(true);
        let counts = count_dialog_callbacks(&app);
        (GROUPING.open)(&app);
        let found: Vec<_> = dialog_root(&app, GROUPING.type_name)
            .query_descendants()
            .match_type_name("FFButton")
            .find_all()
            .iter()
            .map(|b| b.accessible_label().unwrap_or_default().to_string())
            .collect();
        assert_eq!(found, ["Cancel", "Open as 2 projects"]);

        press_key(&app, slint::platform::Key::Return);
        assert_eq!(fired(&counts), [], "Enter answers nothing");
    }

    #[test]
    fn dialog_close_button_acts_as_cancel_leaves_excluded_dialogs_bare() {
        let app = app_at(1440, 900);
        app.global::<Shell>().set_refusal_open(true);
        app.global::<Shell>().set_divergence_open(true);
        (GROUPING.open)(&app);
        for type_name in ["FFRefusalDialog", "FFDivergenceWarning", GROUPING.type_name] {
            let root = dialog_root(&app, type_name);
            assert!(
                close_buttons(&root).is_empty(),
                "{type_name} shows no Close dialog control"
            );
        }

        app.global::<Shell>().set_settings_open(true);
        let settings = dialog_root(&app, "FFSettingsModal");
        let own: Vec<_> = settings
            .query_descendants()
            .match_type_name("FFIconButton")
            .match_predicate(|e| {
                e.accessible_label()
                    .is_some_and(|label| label.starts_with("Close"))
            })
            .find_all();
        assert_eq!(own.len(), 1, "the settings modal keeps exactly one");
        assert_eq!(own[0].accessible_label().as_deref(), Some("Close settings"));
    }

    #[test]
    fn export_close_button_cancels_a_running_write() {
        let app = app_at(1440, 900);
        let mut fused = common::controller_with_frames("export_close_writing", 2);
        assert!(fused.start_fuse());
        while common::wait_for_settle(&mut fused, std::time::Duration::from_secs(60)).is_some() {}
        assert_eq!(fused.checkpoint_count(), Some(1), "the fixture fuses");
        let controller: SharedController = std::sync::Arc::new(std::sync::Mutex::new(fused));
        controller.lock().unwrap().checkpoint_export_requested();
        assert!(
            controller.lock().unwrap().export_view().is_some(),
            "the export modal is open"
        );
        let _installed = focusforge_gui::bridge::install(
            &app,
            controller.clone(),
            common::empty_canvas(),
            Rc::new(std::cell::RefCell::new(None)),
        );
        let export = &INCLUDED[5];

        (export.open)(&app);
        assert_eq!(close_button(&app, export).computed_opacity(), 1.0);

        app.global::<Shell>().set_export_stage("writing".into());
        let button = close_button(&app, export);
        assert_eq!(button.computed_opacity(), 0.5, "dimmed like the footer");
        click(&button);
        assert!(
            controller.lock().unwrap().export_view().is_none(),
            "the click reaches AppController::cancel_export"
        );
    }

    // tier: synthetic; layer: GUI view
    #[test]
    fn export_footer_buttons_dim_to_half_opacity_while_writing() {
        let app = app_at(1440, 900);
        let export = &INCLUDED[5];
        (export.open)(&app);
        // A button's computed opacity includes the footer's own dimming.
        let opacities = |stage: &str| {
            app.global::<Shell>().set_export_stage(stage.into());
            let footer = dialog_root(&app, export.type_name)
                .query_descendants()
                .match_type_name("FFDialogFooter")
                .find_first()
                .expect("the export dialog shows its footer");
            footer
                .query_descendants()
                .match_type_name("FFButton")
                .find_all()
                .iter()
                .map(|button| button.computed_opacity())
                .collect::<Vec<_>>()
        };
        assert_eq!(opacities("ready"), [1.0, 1.0], "cancel and export at ready");
        assert_eq!(
            opacities("writing"),
            [0.5, 0.5],
            "cancel and export at writing"
        );
    }

    #[test]
    fn dialog_close_button_sits_in_the_panel_corner() {
        const INSET: f32 = 16.0;
        const GLYPH: f32 = 16.0;
        for (width, height) in [(1440, 900), (1200, 760)] {
            for dialog in &INCLUDED {
                let app = app_at(width, height);
                (dialog.open)(&app);
                let root = dialog_root(&app, dialog.type_name);
                let panel = panel_of(&root);
                let (px, py) = (panel.absolute_position().x, panel.absolute_position().y);
                let (pw, ph) = (panel.size().width, panel.size().height);
                let at = format!("{} at {width}x{height}", dialog.label);

                assert_eq!((pw, ph), dialog.panel, "{at}: the panel keeps its size");

                let button = close_button(&app, dialog);
                let (bx, by) = (button.absolute_position().x, button.absolute_position().y);
                let (bw, bh) = (button.size().width, button.size().height);
                let pad = (bw - GLYPH) / 2.0;
                assert!(
                    bx >= px && by >= py && bx + bw <= px + pw && by + bh <= py + ph,
                    "{at}: the control lies inside the panel"
                );
                assert!(
                    (bx + bw - pad - (px + pw - INSET)).abs() < EPS,
                    "{at}: the glyph's right edge is on the content inset"
                );
                assert!(
                    (by + bh / 2.0 - (py + INSET + 10.0)).abs() < EPS,
                    "{at}: the control is centred on the first row at the top inset"
                );

                if let Some(footer) = root
                    .query_descendants()
                    .match_type_name("FFDialogFooter")
                    .find_first()
                {
                    let footer_bottom = footer.absolute_position().y + footer.size().height;
                    assert!(
                        (py + ph - footer_bottom - INSET).abs() < EPS,
                        "{at}: footer stays `space-4` above the panel bottom"
                    );
                }
            }
        }
    }

    #[test]
    fn the_longest_dialog_title_stops_before_the_close_control() {
        for (width, height) in [(1440, 900), (1200, 760)] {
            let app = app_at(width, height);
            let mismatch = &INCLUDED[3];
            (mismatch.open)(&app);
            let title = dialog_root(&app, mismatch.type_name)
                .query_descendants()
                .match_predicate(|e| {
                    e.accessible_label().as_deref() == Some("These frames have changed")
                })
                .find_first()
                .expect("the title text");
            let button = close_button(&app, mismatch);
            assert!(
                title.absolute_position().x + title.size().width
                    <= button.absolute_position().x + EPS,
                "{width}x{height}: the title ends left of the control"
            );
        }
    }
}

mod dialog_escape {
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use focusforge_gui::{OpenOutcome, SettingsSection};
    use slint::platform::{Key, WindowEvent};

    use super::dialog_close::{Dialog, GROUPING, INCLUDED, count_dialog_callbacks, fired};
    use super::settings_escape::{Rig, rig, rig_with};
    use super::*;

    fn active_app(width: u32, height: u32) -> AppWindow {
        let app = app_at(width, height);
        app.window()
            .dispatch_event(WindowEvent::WindowActiveChanged(true));
        app
    }

    /// Runs the `changed` handlers a property write queued.
    fn settle_properties() {
        slint::platform::update_timers_and_animations();
    }

    fn event(app: &AppWindow, event: WindowEvent) {
        app.window().dispatch_event(event);
        settle_properties();
    }

    fn key(app: &AppWindow, text: impl Into<slint::SharedString>) {
        let text = text.into();
        event(app, WindowEvent::KeyPressed { text: text.clone() });
        event(app, WindowEvent::KeyReleased { text });
    }

    fn escape(app: &AppWindow) {
        key(app, Key::Escape);
    }

    fn open(app: &AppWindow, dialog: &Dialog) {
        (dialog.open)(app);
        settle_properties();
    }

    fn close(app: &AppWindow, dialog: &Dialog) {
        match dialog.cancel {
            "frame-warning-cancelled" => app.global::<Shell>().set_frame_warning_open(false),
            "close-guard-cancelled" => app.global::<Shell>().set_close_guard_open(false),
            "checkpoint-delete-cancelled" => {
                app.global::<Shell>().set_checkpoint_delete_open(false)
            }
            "mismatch-cancelled" => app.global::<Shell>().set_mismatch_open(false),
            "sources-missing-closed" => app.global::<Shell>().set_sources_missing_open(false),
            "export-cancelled" => app.global::<Shell>().set_export_open(false),
            "question-cancelled" => app.global::<Shell>().set_question_open(false),
            other => panic!("no open property known for {other}"),
        }
        settle_properties();
    }

    /// Records `(text, ctrl)` of every `canvas-key-pressed`, replacing any
    /// handler already installed.
    fn record_canvas_keys(app: &AppWindow) -> Rc<RefCell<Vec<(String, bool)>>> {
        let seen = Rc::new(RefCell::new(Vec::new()));
        app.on_canvas_key_pressed({
            let seen = seen.clone();
            move |text, ctrl, _, _| seen.borrow_mut().push((text.to_string(), ctrl))
        });
        seen
    }

    fn push_export(rig: &Rig) {
        focusforge_gui::bridge::push_export_dialog(&rig.app, &rig.controller.lock().unwrap());
        settle_properties();
    }

    /// A bridged window over a fused two-frame project whose export modal is
    /// open in the controller and pushed to the window.
    fn fused_export_rig(name: &str) -> Rig {
        let mut fused = common::controller_with_frames(name, 2);
        assert!(fused.start_fuse());
        while common::wait_for_settle(&mut fused, Duration::from_secs(60)).is_some() {}
        assert_eq!(fused.checkpoint_count(), Some(1), "the fixture fuses");
        fused.checkpoint_export_requested();
        let rig = rig_with(Arc::new(Mutex::new(fused)));
        push_export(&rig);
        assert!(
            rig.app.global::<Shell>().get_export_open(),
            "the export modal is open"
        );
        rig
    }

    #[test]
    fn escape_dismisses_a_dialog_as_its_cancel() {
        for (width, height) in [(1440, 900), (1200, 760)] {
            for dialog in INCLUDED.iter().chain([&GROUPING]) {
                let app = active_app(width, height);
                let counts = count_dialog_callbacks(&app);
                open(&app, dialog);
                escape(&app);
                assert_eq!(
                    fired(&counts),
                    [(dialog.cancel, 1)],
                    "{} at {width}x{height}: Escape raises its own cancel once and nothing else",
                    dialog.label
                );
            }
        }
    }

    #[test]
    fn escape_reaches_a_dialog_opened_over_a_focused_text_field() {
        for dialog in [&INCLUDED[2], &INCLUDED[5]] {
            let rig = rig();
            let counts = count_dialog_callbacks(&rig.app);
            let seen = record_canvas_keys(&rig.app);
            rig.open_settings(SettingsSection::Diagnostics);
            rig.click_element("FFDiagnosticsPanel::dest-field");

            open(&rig.app, dialog);
            escape(&rig.app);
            assert_eq!(
                fired(&counts),
                [(dialog.cancel, 1)],
                "{}: Escape reaches the dialog over the focused field",
                dialog.label
            );
            assert!(
                rig.app.global::<Shell>().get_settings_open(),
                "Settings stays open"
            );

            close(&rig.app, dialog);
            escape(&rig.app);
            assert!(
                !rig.app.global::<Shell>().get_settings_open(),
                "{}: focus went back to Settings, so the next Escape closes it",
                dialog.label
            );
            key(&rig.app, "x");
            assert_eq!(*seen.borrow(), [("x".to_string(), false)]);
        }

        let app = active_app(1440, 900);
        let seen = record_canvas_keys(&app);
        open(&app, &INCLUDED[2]);
        close(&app, &INCLUDED[2]);
        key(&app, "x");
        assert_eq!(
            *seen.borrow(),
            [("x".to_string(), false)],
            "without Settings, a key after a dialog closes reaches the canvas"
        );
    }

    #[test]
    fn escape_closes_only_the_front_most_dialog() {
        let app = active_app(1440, 900);
        let counts = count_dialog_callbacks(&app);
        app.global::<Shell>().set_question_open(true);
        app.global::<Shell>().set_checkpoint_delete_open(true);
        settle_properties();
        escape(&app);
        assert_eq!(fired(&counts), [("checkpoint-delete-cancelled", 1)]);
        app.global::<Shell>().set_checkpoint_delete_open(false);
        settle_properties();
        escape(&app);
        assert_eq!(
            fired(&counts),
            [
                ("question-cancelled", 1),
                ("checkpoint-delete-cancelled", 1)
            ]
        );

        for dialog in [&INCLUDED[5], &INCLUDED[3], &INCLUDED[4], &GROUPING] {
            let rig = rig();
            let counts = count_dialog_callbacks(&rig.app);
            rig.controller.lock().unwrap().toggle_projects_overlay();
            open(&rig.app, dialog);
            escape(&rig.app);
            assert_eq!(fired(&counts), [(dialog.cancel, 1)], "{}", dialog.label);
            assert!(
                rig.overlay_open(),
                "{}: the hidden overlay stays open",
                dialog.label
            );
            close(&rig.app, dialog);
            escape(&rig.app);
            assert!(
                !rig.overlay_open(),
                "{}: the next Escape closes the overlay",
                dialog.label
            );
        }

        let rig = fused_export_rig("escape_refusal_over_export");
        let counts = count_dialog_callbacks(&rig.app);
        let empty = common::tree("escape_refusal_over_export_empty");
        assert!(matches!(
            common::open_and_settle(&mut rig.controller.lock().unwrap(), &[empty]),
            OpenOutcome::Refused(_)
        ));
        rig.app.global::<Shell>().set_refusal_open(true);
        settle_properties();
        escape(&rig.app);
        assert!(
            !rig.app.global::<Shell>().get_refusal_open(),
            "the first Escape closes the refusal"
        );
        assert!(
            rig.app.global::<Shell>().get_export_open(),
            "the export modal beneath stays open"
        );
        assert!(fired(&counts).is_empty(), "export-cancelled is not raised");
        escape(&rig.app);
        assert_eq!(fired(&counts), [("export-cancelled", 1)]);
    }

    #[test]
    fn escape_closes_an_open_export_menu_before_the_dialog() {
        for format in ["TIFF", "JPEG"] {
            let rig = fused_export_rig(&format!("escape_menu_{format}"));
            rig.controller.lock().unwrap().export_select_format(format);
            let menu = {
                let view = rig.controller.lock().unwrap().export_view().unwrap();
                view.rows
                    .iter()
                    .find(|row| !row.choices.is_empty())
                    .unwrap_or_else(|| panic!("{format} has a menu row"))
                    .id
                    .clone()
            };
            rig.controller.lock().unwrap().export_toggle_menu(&menu);
            push_export(&rig);
            let view = || rig.controller.lock().unwrap().export_view();
            assert!(view().unwrap().rows.iter().any(|row| row.menu_open));
            assert_eq!(
                rig.app.global::<Shell>().get_export_open_menu(),
                menu.as_str()
            );

            escape(&rig.app);
            let after_first = view().expect("the first Escape leaves the modal open");
            assert!(
                after_first.rows.iter().all(|row| !row.menu_open),
                "{format}: the first Escape closes the list"
            );
            assert_eq!(rig.app.global::<Shell>().get_export_open_menu(), "");
            assert_eq!(rig.controller.lock().unwrap().export_stage(), "ready");

            escape(&rig.app);
            assert!(
                view().is_none(),
                "{format}: the second Escape closes the modal"
            );
        }
    }

    /// A press-drag-release on the JPEG Quality slider leaves Escape working:
    /// it raises the export's cancel once and closes the modal.
    #[test]
    fn export_slider_drag_leaves_escape_working() {
        let rig = fused_export_rig("export_slider_escape");
        rig.controller.lock().unwrap().export_select_format("JPEG");
        push_export(&rig);
        let counts = count_dialog_callbacks(&rig.app);
        // Counting replaced the bridge's cancel; count it and still cancel.
        let cancels = counts
            .iter()
            .find(|(name, _)| *name == "export-cancelled")
            .expect("the export cancel is counted")
            .1
            .clone();
        rig.app.global::<Shell>().on_export_cancelled({
            let controller = rig.controller.clone();
            move || {
                cancels.set(cancels.get() + 1);
                controller.lock().unwrap().cancel_export();
            }
        });
        let view = || rig.controller.lock().unwrap().export_view();
        let quality = || {
            view().expect("the modal is open").rows[0]
                .value_text
                .clone()
        };
        assert_eq!(quality(), "95", "JPEG opens at its default quality");

        let track = one(&rig.app, "AppWindow::export-dialog")
            .query_descendants()
            .match_id("FFSlider::drag-area")
            .find_first()
            .expect("the JPEG group has a Quality slider");
        let (origin, size) = (track.absolute_position(), track.size());
        let y = origin.y + size.height / 2.0;
        let button = slint::platform::PointerEventButton::Left;
        let at = |fraction: f32| slint::LogicalPosition::new(origin.x + size.width * fraction, y);
        for pointer in [
            WindowEvent::PointerMoved { position: at(0.25) },
            WindowEvent::PointerPressed {
                position: at(0.25),
                button,
            },
            WindowEvent::PointerMoved { position: at(0.5) },
            WindowEvent::PointerMoved { position: at(0.75) },
            WindowEvent::PointerReleased {
                position: at(0.75),
                button,
            },
        ] {
            event(&rig.app, pointer);
        }
        push_export(&rig);
        assert_ne!(quality(), "95", "the drag moved the quality");

        escape(&rig.app);
        assert_eq!(fired(&counts), [("export-cancelled", 1)]);
        assert!(view().is_none(), "Escape closed the modal");
    }

    #[test]
    fn escape_during_an_export_write() {
        let rig = fused_export_rig("escape_during_write");
        let written = common::tree("escape_during_write_out").join("written.tif");
        {
            let mut controller = rig.controller.lock().unwrap();
            let (tab_id, format, _) = controller
                .export_destination_request()
                .expect("a ready modal proposes a destination");
            controller.export_destination_chosen(tab_id, format, written.clone());
            assert!(controller.take_export_started());
        }
        push_export(&rig);
        assert_eq!(rig.app.global::<Shell>().get_export_stage(), "writing");

        escape(&rig.app);
        assert!(
            rig.controller.lock().unwrap().export_view().is_none(),
            "Escape closes the modal as the x does"
        );
        let start = Instant::now();
        while !rig.controller.lock().unwrap().settle_export() {
            assert!(
                start.elapsed() < Duration::from_secs(60),
                "the write settles"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            written.is_file(),
            "the write finished after the modal closed"
        );
    }

    #[test]
    fn escape_leaves_the_divergence_warning_open() {
        let rig = rig();
        let counts = count_dialog_callbacks(&rig.app);
        rig.controller.lock().unwrap().toggle_projects_overlay();
        rig.app.global::<Shell>().set_divergence_open(true);
        settle_properties();
        escape(&rig.app);
        assert!(fired(&counts).is_empty(), "neither answer is raised");
        assert!(rig.app.global::<Shell>().get_divergence_open());
        assert!(rig.overlay_open(), "the key does not reach the overlay");

        rig.app.global::<Shell>().set_frame_warning_open(true);
        settle_properties();
        escape(&rig.app);
        assert!(
            fired(&counts).is_empty(),
            "the frame-set warning beneath is not cancelled"
        );
        assert!(rig.app.global::<Shell>().get_frame_warning_open());
    }

    #[test]
    fn ctrl_chords_still_reach_the_canvas_under_a_dialog() {
        let opens: [fn(&AppWindow); 2] = [
            |app| app.global::<Shell>().set_export_open(true),
            |app| app.global::<Shell>().set_mismatch_open(true),
        ];
        for open in opens {
            let app = active_app(1440, 900);
            let seen = record_canvas_keys(&app);
            open(&app);
            settle_properties();
            event(
                &app,
                WindowEvent::KeyPressed {
                    text: Key::Control.into(),
                },
            );
            key(&app, "s");
            event(
                &app,
                WindowEvent::KeyReleased {
                    text: Key::Control.into(),
                },
            );
            assert!(
                seen.borrow().contains(&("s".to_string(), true)),
                "Ctrl+S reaches canvas-key-pressed, saw {:?}",
                seen.borrow()
            );
        }
    }
}

mod fading_overlays {
    use focusforge_gui::Shell;
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;
    use std::time::Duration;

    use focusforge_gui::{AppWindow, JogBarView, ProjectCardView, RigProfileRow, RigView, Theme};
    use i_slint_backend_testing::{AccessibleRole, ElementHandle, ElementQuery};
    use slint::platform::{Key, WindowEvent};
    use slint::{ComponentHandle, Global};

    use super::{app_at, common};

    pub(super) fn advance(ms: u64) {
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(ms));
    }

    fn click(app: &AppWindow, element: &ElementHandle) {
        click_at(app, element.absolute_position(), element.size());
    }

    /// Clicks the centre of a `size` box at `at`.
    fn click_at(app: &AppWindow, at: slint::LogicalPosition, size: slint::LogicalSize) {
        let position =
            slint::LogicalPosition::new(at.x + size.width / 2.0, at.y + size.height / 2.0);
        for event in [
            slint::platform::WindowEvent::PointerPressed {
                position,
                button: slint::platform::PointerEventButton::Left,
            },
            slint::platform::WindowEvent::PointerReleased {
                position,
                button: slint::platform::PointerEventButton::Left,
            },
        ] {
            app.window().dispatch_event(event);
        }
    }

    /// One overlay under test: how it opens, the elements a click would
    /// trigger, the count of callbacks those clicks fire, the fade length,
    /// the element id of a panel that slides in from the icon bar and where
    /// the first target sits once the overlay is open and settled.
    struct Overlay {
        name: &'static str,
        set_open: Box<dyn Fn(bool)>,
        targets: Vec<ElementHandle>,
        fired: Rc<Cell<u32>>,
        fade_ms: u64,
        slides: Option<&'static str>,
        settled: slint::LogicalPosition,
    }

    impl Overlay {
        /// What a user sees of the overlay: the opacity its first target
        /// renders with, the product of its parents' fades.
        fn opacity(&self) -> f32 {
            self.targets[0].computed_opacity()
        }

        fn position(&self) -> slint::LogicalPosition {
            self.targets[0].absolute_position()
        }

        /// Opens or closes. The position and the opacity are read before
        /// the change and at it, as drawn frames read them, so the fade and
        /// the slide start at the current tick from where the last one
        /// ended: an animated property this headless window never reads
        /// keeps its last read value.
        fn set(&self, open: bool) -> f32 {
            self.position();
            self.opacity();
            (self.set_open)(open);
            self.position();
            self.opacity()
        }

        /// The panel's own element, found only while it is drawn.
        fn panel(&self, app: &AppWindow) -> Option<ElementHandle> {
            let id = self.slides.expect("a panel that slides");
            ElementQuery::from_root(app).match_id(id).find_first()
        }

        /// Clicks every target and returns how many callbacks fired. A
        /// sliding panel's target is clicked at its settled place: once the
        /// panel has slid out, the target itself sits over the icon bar.
        fn click_all(&self, app: &AppWindow) -> u32 {
            let before = self.fired.get();
            for target in &self.targets {
                if self.slides.is_some() {
                    click_at(app, self.settled, target.size());
                } else {
                    click(app, target);
                }
            }
            self.fired.get() - before
        }
    }

    fn dialog(app: &AppWindow) -> Overlay {
        let fired = Rc::new(Cell::new(0));
        app.global::<Shell>().on_checkpoint_delete_confirmed({
            let fired = fired.clone();
            move || fired.set(fired.get() + 1)
        });
        app.global::<Shell>().set_checkpoint_delete_open(true);
        let confirm = ElementHandle::find_by_accessible_label(app, "Delete")
            .next()
            .expect("the checkpoint delete dialog has a Delete button");
        let settled = confirm.absolute_position();
        app.global::<Shell>().set_checkpoint_delete_open(false);
        advance(1000);
        let weak = app.as_weak();
        Overlay {
            name: "checkpoint delete dialog",
            set_open: Box::new(move |open| {
                weak.unwrap()
                    .global::<Shell>()
                    .set_checkpoint_delete_open(open)
            }),
            targets: vec![confirm],
            fired,
            fade_ms: 150,
            slides: None,
            settled,
        }
    }

    fn toast(app: &AppWindow) -> Overlay {
        let fired = Rc::new(Cell::new(0));
        app.global::<Shell>().on_toast_activated({
            let fired = fired.clone();
            move |_| fired.set(fired.get() + 1)
        });
        app.global::<Shell>().on_toast_dismissed({
            let fired = fired.clone();
            move || fired.set(fired.get() + 1)
        });
        app.global::<Shell>().set_toast_open(true);
        let link = ElementQuery::from_root(app)
            .match_id("FFToast::card")
            .find_first()
            .expect("the toast has a card");
        let settled = link.absolute_position();
        let close = ElementHandle::find_by_accessible_label(app, "Dismiss notification")
            .next()
            .expect("the toast has a close control");
        app.global::<Shell>().set_toast_open(false);
        advance(1000);
        let weak = app.as_weak();
        Overlay {
            name: "toast",
            set_open: Box::new(move |open| weak.unwrap().global::<Shell>().set_toast_open(open)),
            targets: vec![link, close],
            fired,
            fade_ms: 400,
            slides: None,
            settled,
        }
    }

    fn overview(app: &AppWindow) -> Overlay {
        let card = ProjectCardView {
            kind: "open".into(),
            opened: true,
            current: false,
            unsaved: false,
            fusing: false,
            fusing_fraction: 0.0,
            project_name: "demo".into(),
            meta_text: "".into(),
            headline: "".into(),
            stage: "".into(),
            reason: "".into(),
            badge_text: "".into(),
            badge_unsure: false,
            time_span: "".into(),
            action_label: "".into(),
            has_picture: false,
            picture: slint::Image::default(),
            x: 0.0,
            y: 0.0,
        };
        app.global::<Shell>()
            .set_project_cards(Rc::new(slint::VecModel::from(vec![card])).into());
        app.global::<Shell>().set_gallery_content_height(300.0);
        let fired = Rc::new(Cell::new(0));
        app.global::<Shell>().on_projects_card_clicked({
            let fired = fired.clone();
            move |_| fired.set(fired.get() + 1)
        });
        app.global::<Shell>().set_projects_overlay_open(true);
        super::common::settle_slide();
        let card = ElementQuery::from_root(app)
            .match_inherits("FFProjectCard")
            .find_first()
            .expect("the gallery draws the card");
        let settled = card.absolute_position();
        app.global::<Shell>().set_projects_overlay_open(false);
        advance(1000);
        let weak = app.as_weak();
        Overlay {
            name: "projects overview",
            set_open: Box::new(move |open| {
                weak.unwrap()
                    .global::<Shell>()
                    .set_projects_overlay_open(open)
            }),
            targets: vec![card],
            fired,
            fade_ms: 150,
            slides: Some("AppWindow::projects-overlay"),
            settled,
        }
    }

    fn settings(app: &AppWindow) -> Overlay {
        let fired = Rc::new(Cell::new(0));
        app.global::<Shell>().on_settings_close_requested({
            let fired = fired.clone();
            move || fired.set(fired.get() + 1)
        });
        app.global::<Shell>().set_settings_open(true);
        let close = ElementHandle::find_by_accessible_label(app, "Close settings")
            .next()
            .expect("the settings modal has a close control");
        let settled = close.absolute_position();
        app.global::<Shell>().set_settings_open(false);
        advance(1000);
        let weak = app.as_weak();
        Overlay {
            name: "settings",
            set_open: Box::new(move |open| weak.unwrap().global::<Shell>().set_settings_open(open)),
            targets: vec![close],
            fired,
            fade_ms: 150,
            slides: None,
            settled,
        }
    }

    /// An icon-bar panel whose **Close** button fires the toggle callback
    /// `on_toggled` installs.
    fn icon_bar_panel(
        app: &AppWindow,
        name: &'static str,
        id: &'static str,
        set_open: fn(&AppWindow, bool),
        on_toggled: fn(&AppWindow, Box<dyn Fn()>),
    ) -> Overlay {
        let fired = Rc::new(Cell::new(0));
        on_toggled(app, {
            let fired = fired.clone();
            Box::new(move || fired.set(fired.get() + 1))
        });
        set_open(app, true);
        super::common::settle_slide();
        let close = ElementHandle::find_by_element_id(app, id)
            .next()
            .unwrap_or_else(|| panic!("the window draws the open {name}"))
            .query_descendants()
            .match_accessible_label("Close")
            .find_first()
            .unwrap_or_else(|| panic!("the {name} has a Close button"));
        let settled = close.absolute_position();
        let weak = app.as_weak();
        let overlay = Overlay {
            name,
            set_open: Box::new(move |open| set_open(&weak.unwrap(), open)),
            targets: vec![close],
            fired,
            fade_ms: 150,
            slides: Some(id),
            settled,
        };
        overlay.set(false);
        advance(1000);
        overlay
    }

    fn calculator(app: &AppWindow) -> Overlay {
        icon_bar_panel(
            app,
            "step calculator",
            "AppWindow::calculator-overlay",
            |app, open| app.global::<Shell>().set_calculator_open(open),
            |app, fire| app.global::<Shell>().on_calculator_toggled(fire),
        )
    }

    fn analytics(app: &AppWindow) -> Overlay {
        icon_bar_panel(
            app,
            "analytics",
            "AppWindow::analytics-overlay",
            |app, open| app.global::<Shell>().set_analytics_open(open),
            |app, fire| app.global::<Shell>().on_analytics_toggled(fire),
        )
    }

    /// The three panels that slide in from the icon bar.
    fn panels(app: &AppWindow) -> [Overlay; 3] {
        [overview(app), calculator(app), analytics(app)]
    }

    fn icon_bar_edge(app: &AppWindow) -> f32 {
        let (x, _, width, _) = super::rect(app, "AppWindow::icon-bar");
        x + width
    }

    /// A panel mid-slide is drawn with its own element at the icon bar's
    /// edge, its target left of the settled place by less than the panel's
    /// width, and part of its opacity.
    fn assert_mid_slide(app: &AppWindow, overlay: &Overlay, when: &str) {
        let name = overlay.name;
        let panel = overlay
            .panel(app)
            .unwrap_or_else(|| panic!("{name} {when}: drawn"));
        assert_eq!(
            panel.absolute_position().x,
            icon_bar_edge(app),
            "{name} {when}: the panel itself stays at the icon bar's edge"
        );
        let (x, settled, width) = (overlay.position().x, overlay.settled.x, panel.size().width);
        assert!(
            x < settled && x > settled - width,
            "{name} {when}: target at {x}, resting place {settled}, panel {width} wide"
        );
        let opacity = overlay.opacity();
        assert!(
            opacity > 0.0 && opacity < 1.0,
            "{name} {when}: opacity {opacity}"
        );
    }

    fn assert_settled(overlay: &Overlay, when: &str) {
        let name = overlay.name;
        assert_eq!(
            overlay.position(),
            overlay.settled,
            "{name} {when}: settled"
        );
        assert_eq!(overlay.opacity(), 1.0, "{name} {when}: fully shown");
    }

    /// Each panel opens one width left of its settled place, fully
    /// transparent, and is settled and opaque when the fade ends.
    #[test]
    fn overlays_slide_in_from_the_icon_bar() {
        let app = app_at(1440, 900);
        app.global::<Shell>().set_show_empty_state(false);
        for overlay in &panels(&app) {
            let name = overlay.name;
            assert_eq!(overlay.set(true), 0.0, "{name}: transparent at 0 ms");
            let width = overlay
                .panel(&app)
                .unwrap_or_else(|| panic!("{name}: drawn once opened"))
                .size()
                .width;
            let x = overlay.position().x;
            assert!(
                (x - (overlay.settled.x - width)).abs() < 0.01,
                "{name}: one width left at 0 ms, at {x}"
            );
            advance(overlay.fade_ms / 3);
            assert_mid_slide(&app, overlay, "a third into the entry");
            advance(overlay.fade_ms - overlay.fade_ms / 3);
            assert_settled(overlay, "at the end of the entry");
            overlay.set(false);
            advance(1000);
        }
    }

    /// Each panel slides back out drawn and faded part-way a third into
    /// the exit, takes no click on the way, and is gone when the fade ends.
    #[test]
    fn overlays_slide_out_to_the_icon_bar() {
        let app = app_at(1440, 900);
        app.global::<Shell>().set_show_empty_state(false);
        for overlay in &panels(&app) {
            let name = overlay.name;
            overlay.set(true);
            advance(overlay.fade_ms);
            assert_settled(overlay, "before the close");

            assert_eq!(overlay.set(false), 1.0, "{name}: opaque at 0 ms");
            assert_eq!(
                overlay.position(),
                overlay.settled,
                "{name}: in place at 0 ms"
            );
            assert_eq!(overlay.click_all(&app), 0, "{name}: no click at 0 ms");
            advance(overlay.fade_ms / 3);
            assert_mid_slide(&app, overlay, "a third into the exit");
            assert_eq!(
                overlay.click_all(&app),
                0,
                "{name}: no click a third into the exit"
            );
            advance(overlay.fade_ms - overlay.fade_ms / 3);
            assert_eq!(
                overlay.opacity(),
                0.0,
                "{name}: gone at the end of the exit"
            );
            assert_eq!(overlay.click_all(&app), 0, "{name}: no click once gone");
        }
    }

    /// The panels clip at the icon bar's edge, so their content, sliding
    /// over the icon bar's place, never takes the icon bar's clicks.
    #[test]
    fn a_sliding_overlay_leaves_the_icon_bar_clickable() {
        for (width, height) in [(1440, 900), (1280, 800)] {
            let app = app_at(width, height);
            app.global::<Shell>().set_show_empty_state(false);
            let panels = panels(&app);
            let icon_bar = ElementHandle::find_by_element_id(&app, "AppWindow::icon-bar")
                .next()
                .expect("the window has the icon bar");
            let button = |label: &str| {
                icon_bar
                    .query_descendants()
                    .match_accessible_label(label)
                    .find_first()
                    .unwrap_or_else(|| panic!("the icon bar has a {label} button"))
            };
            let buttons = [
                (
                    "Step calculator",
                    button("Step calculator"),
                    &panels[1].fired,
                ),
                ("Analytics", button("Analytics"), &panels[2].fired),
            ];
            for overlay in &panels {
                for open in [true, false] {
                    let when = format!(
                        "{width}x{height}, {} sliding {}",
                        overlay.name,
                        if open { "in" } else { "out" }
                    );
                    overlay.set(!open);
                    advance(overlay.fade_ms);
                    overlay.set(open);
                    advance(overlay.fade_ms / 3);
                    assert_mid_slide(&app, overlay, &when);
                    for (label, button, fired) in &buttons {
                        let before = fired.get();
                        click(&app, button);
                        assert_eq!(fired.get(), before + 1, "{when}: {label} fires");
                    }
                }
                advance(1000);
            }
        }
    }

    /// Opening and closing within one fade ends in the last request: shown,
    /// settled and taking clicks, or gone and taking none. Switching between
    /// the step calculator and Analytics leaves only the last one shown.
    #[test]
    fn rapid_toggles_end_in_the_last_requested_state() {
        let app = app_at(1440, 900);
        app.global::<Shell>().set_show_empty_state(false);
        let panels = panels(&app);
        for overlay in &panels {
            let name = overlay.name;
            let third = || advance(overlay.fade_ms / 3);
            overlay.set(true);
            third();
            overlay.set(false);
            third();
            overlay.set(true);
            advance(overlay.fade_ms);
            assert_settled(overlay, "after open, close, open");
            assert_eq!(
                overlay.click_all(&app),
                overlay.targets.len() as u32,
                "{name}: open, close, open takes clicks"
            );

            overlay.set(false);
            third();
            overlay.set(true);
            third();
            overlay.set(false);
            advance(overlay.fade_ms);
            assert_eq!(overlay.opacity(), 0.0, "{name}: close, open, close is gone");
            assert_eq!(overlay.click_all(&app), 0, "{name}: gone takes no click");
        }

        let [_, calculator, analytics] = &panels;
        for (first, last) in [(calculator, analytics), (analytics, calculator)] {
            let third = || advance(first.fade_ms / 3);
            first.set(true);
            third();
            first.set(false);
            last.set(true);
            third();
            last.set(false);
            first.set(true);
            third();
            first.set(false);
            last.set(true);
            advance(last.fade_ms);
            let at = format!("{} then {}", first.name, last.name);
            assert_settled(last, &at);
            assert_eq!(last.click_all(&app), 1, "{at}: the last one takes clicks");
            assert_eq!(first.opacity(), 0.0, "{at}: the first one is gone");
            assert_eq!(first.click_all(&app), 0, "{at}: the first one takes none");
            last.set(false);
            advance(1000);
        }
    }

    /// A modal panel, the toast and the settings modal fade in place: their
    /// targets do not move through the fade in or out.
    #[test]
    fn a_plain_fade_does_not_move() {
        let app = app_at(1440, 900);
        app.global::<Shell>().set_show_empty_state(false);
        for overlay in &[dialog(&app), toast(&app), settings(&app)] {
            let name = overlay.name;
            assert!(overlay.slides.is_none(), "{name} does not slide");
            for open in [true, false] {
                overlay.set(open);
                for step in [
                    0,
                    overlay.fade_ms / 3,
                    overlay.fade_ms - overlay.fade_ms / 3,
                ] {
                    advance(step);
                    assert_eq!(
                        overlay.position(),
                        overlay.settled,
                        "{name}: in place {step} ms into the fade (open: {open})"
                    );
                }
            }
        }
    }

    /// Records the text of every `canvas-key-pressed`.
    fn record_canvas_keys(app: &AppWindow) -> Rc<RefCell<Vec<slint::SharedString>>> {
        let seen = Rc::new(RefCell::new(Vec::new()));
        app.on_canvas_key_pressed({
            let seen = seen.clone();
            move |text, _, _, _| seen.borrow_mut().push(text)
        });
        seen
    }

    /// Presses and releases `key`, running the `changed` handlers first as
    /// the event loop does before an event.
    fn press(app: &AppWindow, key: Key) {
        slint::platform::update_timers_and_animations();
        let text: slint::SharedString = key.into();
        app.window()
            .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
        app.window()
            .dispatch_event(WindowEvent::KeyReleased { text });
    }

    /// A toast reopened while it fades out turns back to fully shown and
    /// takes clicks from that moment.
    #[test]
    fn a_toast_reopened_mid_fade_out_is_fully_shown() {
        let app = app_at(1440, 900);
        app.global::<Shell>().set_show_empty_state(false);
        let toast = toast(&app);

        toast.set(true);
        advance(toast.fade_ms);
        assert_eq!(toast.opacity(), 1.0, "fully shown before it closes");
        toast.set(false);
        advance(toast.fade_ms / 3);
        let closing = toast.opacity();
        assert!(closing > 0.0 && closing < 1.0, "fading out: {closing}");

        toast.set(true);
        assert_eq!(
            toast.click_all(&app),
            toast.targets.len() as u32,
            "a click right after the reopen fires"
        );
        advance(toast.fade_ms);
        assert_eq!(toast.opacity(), 1.0, "fully shown after the fade");
    }

    /// A settings close set from Rust hands keyboard focus to the canvas at
    /// once, though the content stays drawn while it fades out.
    #[test]
    fn a_settings_close_set_from_rust_moves_focus_to_the_canvas() {
        let app = app_at(1440, 900);
        app.window()
            .dispatch_event(WindowEvent::WindowActiveChanged(true));
        app.global::<Shell>().set_show_empty_state(false);
        let settings = settings(&app);
        let keys = record_canvas_keys(&app);

        settings.set(true);
        advance(settings.fade_ms);
        assert_eq!(settings.opacity(), 1.0, "fully shown before it closes");

        settings.set(false);
        assert!(settings.opacity() > 0.0, "the content is still drawn");
        press(&app, Key::Escape);
        assert_eq!(*keys.borrow(), [slint::SharedString::from(Key::Escape)]);
        assert_eq!(settings.fired.get(), 0, "closing settings take no key");
    }

    /// Right after a close, and while the fade runs, Escape and Return reach
    /// the window and the overlay takes neither them nor a click on its
    /// button.
    #[test]
    fn a_closed_overlay_takes_no_key_or_click() {
        let app = app_at(1440, 900);
        app.window()
            .dispatch_event(WindowEvent::WindowActiveChanged(true));
        app.global::<Shell>().set_show_empty_state(false);
        let overlays = [
            dialog(&app),
            toast(&app),
            overview(&app),
            settings(&app),
            calculator(&app),
            analytics(&app),
        ];
        let keys = record_canvas_keys(&app);

        for overlay in &overlays {
            let name = overlay.name;
            overlay.set(true);
            advance(overlay.fade_ms);
            assert_eq!(
                overlay.opacity(),
                1.0,
                "{name} fully shown before it closes"
            );
            overlay.set(false);
            for step in [0, overlay.fade_ms / 3, overlay.fade_ms] {
                advance(step);
                let before = (keys.borrow().len(), overlay.fired.get());
                press(&app, Key::Escape);
                press(&app, Key::Return);
                assert_eq!(
                    (keys.borrow().len(), overlay.fired.get()),
                    (before.0 + 2, before.1),
                    "{name}: Escape and Return reach the window ({step} ms after the close)"
                );
                assert_eq!(
                    overlay.click_all(&app),
                    0,
                    "{name}: a click on its button fires nothing ({step} ms after the close)"
                );
            }
        }
    }

    /// A dialog and the toast fade in taking clicks at once, the sliding
    /// panels once settled; every one fades out taking none from the first
    /// frame, and under reduced motion each is settled on the open and gone
    /// on the close, at 0 ms.
    #[test]
    fn closing_overlays_take_no_input_while_they_fade() {
        let app = app_at(1440, 900);
        app.global::<Shell>().set_show_empty_state(false);
        let overlays = [
            dialog(&app),
            toast(&app),
            overview(&app),
            calculator(&app),
            analytics(&app),
        ];

        for overlay in &overlays {
            let name = overlay.name;
            assert_eq!(overlay.set(false), 0.0, "{name} starts closed");
            assert_eq!(overlay.click_all(&app), 0, "{name}: closed takes no click");

            overlay.set(true);
            advance(overlay.fade_ms / 3);
            let opening = overlay.opacity();
            assert!(
                opening > 0.0 && opening < 1.0,
                "{name} fading in: {opening}"
            );
            if overlay.slides.is_none() {
                assert_eq!(
                    overlay.click_all(&app),
                    overlay.targets.len() as u32,
                    "{name}: a click mid-fade-in fires"
                );
            }
            advance(overlay.fade_ms);
            assert_eq!(overlay.opacity(), 1.0, "{name} fully shown");
            assert_eq!(
                overlay.click_all(&app),
                overlay.targets.len() as u32,
                "{name}: a click once shown fires"
            );

            overlay.set(false);
            advance(overlay.fade_ms / 3);
            let closing = overlay.opacity();
            assert!(
                closing > 0.0 && closing < 1.0,
                "{name} fading out: {closing}"
            );
            assert_eq!(
                overlay.click_all(&app),
                0,
                "{name}: a click mid-fade-out fires nothing"
            );
            advance(overlay.fade_ms);
            assert_eq!(overlay.opacity(), 0.0, "{name} gone after the fade");

            Theme::get(&app).set_reduce_motion(true);
            assert_eq!(
                overlay.set(true),
                1.0,
                "{name}: instant in under reduced motion"
            );
            assert_eq!(
                overlay.position(),
                overlay.settled,
                "{name}: in place at once under reduced motion"
            );
            assert_eq!(
                overlay.set(false),
                0.0,
                "{name}: instant out under reduced motion"
            );
            assert_eq!(overlay.click_all(&app), 0, "{name}: gone takes no click");
            Theme::get(&app).set_reduce_motion(false);
        }
    }

    /// The boxes the visible `FFUnfold`s draw their menus in; a settled,
    /// closed menu has none.
    fn folds(app: &AppWindow) -> Vec<(slint::LogicalPosition, slint::LogicalSize)> {
        ElementQuery::from_root(app)
            .match_id("FFUnfold::fold")
            .find_all()
            .into_iter()
            .map(|fold| (fold.absolute_position(), fold.size()))
            .filter(|(_, size)| size.height > 0.0)
            .collect()
    }

    /// The box of the only menu showing.
    fn fold(app: &AppWindow) -> Option<(slint::LogicalPosition, slint::LogicalSize)> {
        let mut folds = folds(app);
        assert!(folds.len() <= 1, "one menu at a time: {folds:?}");
        folds.pop()
    }

    fn drawn_height(app: &AppWindow) -> f32 {
        fold(app).map_or(0.0, |(_, size)| size.height)
    }

    fn elements_of(app: &AppWindow, type_name: &str) -> Vec<ElementHandle> {
        ElementQuery::from_root(app)
            .match_type_name(type_name)
            .find_all()
    }

    fn scroll_at(app: &AppWindow, position: slint::LogicalPosition) {
        app.window().dispatch_event(WindowEvent::PointerScrolled {
            position,
            delta_x: 0.0,
            delta_y: -40.0,
        });
    }

    /// One menu that unfolds: its window, how it opens, the type it draws, a
    /// row next to its anchor edge with the count of choices made on it, and
    /// where that edge sits (its top, or its bottom when it opens upward).
    struct Menu {
        name: &'static str,
        app: AppWindow,
        set_open: fn(&AppWindow, bool),
        content: &'static str,
        row: &'static str,
        picked: Rc<Cell<u32>>,
        upward: bool,
        edge: fn(&AppWindow) -> f32,
    }

    impl Menu {
        fn motion(&self) -> u64 {
            u64::try_from(Theme::get(&self.app).get_motion_menu()).expect("a positive duration")
        }

        /// Opens or closes and returns the height drawn in that same frame.
        fn set(&self, open: bool) -> f32 {
            (self.set_open)(&self.app, open);
            drawn_height(&self.app)
        }

        /// Moves time on and draws the frame, which an animation steps from.
        fn frame(&self, ms: u64) -> f32 {
            advance(ms);
            drawn_height(&self.app)
        }

        fn rows(&self) -> Vec<ElementHandle> {
            ElementHandle::find_by_accessible_label(&self.app, self.row).collect()
        }

        fn anchor(&self) -> f32 {
            let (at, size) = fold(&self.app).expect("the menu shows");
            if self.upward {
                at.y + size.height
            } else {
                at.y
            }
        }
    }

    fn one_of(app: &AppWindow, type_name: &str) -> ElementHandle {
        let mut found = elements_of(app, type_name);
        assert_eq!(found.len(), 1, "one {type_name}");
        found.remove(0)
    }

    /// The Appearance menu (a field's own list), the jog bar's mode list
    /// (upward) and the rig popover.
    fn menus() -> [Menu; 3] {
        let appearance = {
            let app = app_at(1440, 900);
            app.global::<Shell>().set_settings_open(true);
            app.global::<Shell>()
                .set_settings_section("appearance".into());
            app.global::<Shell>()
                .set_appearance_presentation("image-list".into());
            let picked = Rc::new(Cell::new(0));
            app.global::<Shell>().on_appearance_presentation_selected({
                let picked = picked.clone();
                move |_| picked.set(picked.get() + 1)
            });
            Menu {
                name: "the Appearance menu",
                app,
                set_open: |app, open| app.global::<Shell>().set_appearance_menu_open(open),
                content: "FFMenuList",
                row: "Compact",
                picked,
                upward: false,
                edge: |app| {
                    let field = ElementHandle::find_by_accessible_label(app, "Show images as")
                        .find(|e| e.accessible_role() == Some(AccessibleRole::Combobox))
                        .expect("the Show images as field");
                    field.absolute_position().y + field.size().height
                },
            }
        };
        let jog = {
            let app = app_at(1440, 900);
            app.global::<Shell>().set_show_empty_state(false);
            app.global::<Shell>().set_live_stack_selected(true);
            app.global::<Shell>().set_jog_bar(JogBarView {
                idle: true,
                goto_available: true,
                ..Default::default()
            });
            let picked = Rc::new(Cell::new(0));
            app.global::<Shell>().on_jog_mode_chosen({
                let picked = picked.clone();
                move |_| picked.set(picked.get() + 1)
            });
            Menu {
                name: "the jog bar's list",
                app,
                set_open: |app, open| {
                    let mut view = app.global::<Shell>().get_jog_bar();
                    view.menu_open = open;
                    app.global::<Shell>().set_jog_bar(view);
                },
                content: "FFMenuList",
                row: "Go to",
                picked,
                upward: true,
                edge: |app| one_of(app, "FFFloatingBar").absolute_position().y - 4.0,
            }
        };
        let rig = {
            let app = app_at(1440, 900);
            app.global::<Shell>().set_show_empty_state(false);
            app.global::<Shell>().set_live_stack_selected(true);
            app.global::<Shell>().set_rig(RigView {
                chosen: true,
                profiles: slint::ModelRc::new(slint::VecModel::from(vec![RigProfileRow {
                    name: "bench".into(),
                    dot: "idle".into(),
                    chosen: false,
                }])),
                ..Default::default()
            });
            let picked = Rc::new(Cell::new(0));
            app.global::<Shell>().on_rig_profile_chosen({
                let picked = picked.clone();
                move |_| picked.set(picked.get() + 1)
            });
            Menu {
                name: "the rig popover",
                app,
                set_open: |app, open| {
                    let mut view = app.global::<Shell>().get_rig();
                    view.menu_open = open;
                    app.global::<Shell>().set_rig(view);
                },
                content: "FFPopover",
                row: "bench",
                picked,
                upward: false,
                edge: |app| {
                    let header = one_of(app, "FFRigHeader");
                    header.absolute_position().y + header.size().height + 3.0
                },
            }
        };
        let menus = [appearance, jog, rig];
        // The panels around the menus slide in first.
        for menu in &menus {
            menu.set(false);
        }
        advance(1000);
        menus
    }

    /// A menu unfolds from its anchor edge to its full geometry and then
    /// takes clicks; closing folds it back, taking none and passing none to
    /// what lies beneath, until nothing of it is left.
    #[test]
    fn menu_motion_unfolds_open_and_closed() {
        for menu in menus() {
            let (name, app, motion) = (menu.name, &menu.app, menu.motion());
            let beneath = Rc::new(Cell::new(0));
            app.global::<Shell>().on_canvas_pointer({
                let beneath = beneath.clone();
                move |_, _, _, _, _, _, _| beneath.set(beneath.get() + 1)
            });
            app.global::<Shell>().on_canvas_scrolled({
                let beneath = beneath.clone();
                move |_, _, _, _, _, _, _| beneath.set(beneath.get() + 1)
            });
            assert!(menu.rows().is_empty(), "{name} starts closed");

            assert_eq!(menu.set(true), 0.0, "{name}: nothing drawn yet");
            let half = menu.frame(motion / 2);
            let half_edge = menu.anchor();
            menu.frame(motion);
            let (at, full) = fold(app).expect("the open menu shows");
            assert!(
                half > 0.0 && half < full.height,
                "{name} half unfolded: {half} of {}",
                full.height
            );
            let edge = (menu.edge)(app);
            assert!(
                (half_edge - edge).abs() < 0.5 && (menu.anchor() - edge).abs() < 0.5,
                "{name}: the anchor edge stays at {edge}, was {half_edge} then {}",
                menu.anchor()
            );
            let content = one_of(app, menu.content);
            assert_eq!(
                (content.absolute_position(), content.size()),
                (at, full),
                "{name}: once open the box is its content"
            );
            let row = menu.rows().remove(0);
            let centre = common::element_center(&row);
            click(app, &row);
            assert_eq!(menu.picked.get(), 1, "{name}: an open row takes the click");

            menu.set(false);
            menu.frame(motion / 3);
            let (at, closing) = fold(app).expect("still drawn mid-close");
            assert!(
                closing.height < full.height,
                "{name} folding back: {} of {}",
                closing.height,
                full.height
            );
            assert!(
                centre.y > at.y && centre.y < at.y + closing.height,
                "{name}: the row is still drawn at {centre:?}"
            );
            let reached = beneath.get();
            click(app, &row);
            scroll_at(app, centre);
            assert_eq!(menu.picked.get(), 1, "{name}: a closing row fires nothing");
            assert_eq!(beneath.get(), reached, "{name}: nothing reaches beneath");

            menu.frame(motion);
            assert_eq!(fold(app), None, "{name} folded away");
            assert!(menu.rows().is_empty(), "{name}: its rows are gone");
            assert!(
                elements_of(app, menu.content).is_empty(),
                "{name}: its list is gone"
            );
            if menu.upward {
                click_at(app, centre, slint::LogicalSize::default());
                scroll_at(app, centre);
                assert!(
                    beneath.get() > reached + 1,
                    "{name}: once folded the canvas beneath answers"
                );
            }
        }
    }

    /// `accessible-expanded` follows a menu's open state at once, ahead of
    /// the fold.
    #[test]
    fn menu_motion_leaves_expanded_following_open() {
        let [appearance, ..] = menus();
        let expanded = || {
            ElementHandle::find_by_accessible_label(&appearance.app, "Show images as")
                .find_map(|e| e.accessible_expanded())
        };
        appearance.set(true);
        assert_eq!(expanded(), Some(true));
        appearance.frame(appearance.motion());
        appearance.set(false);
        assert_eq!(expanded(), Some(false));
        assert!(!appearance.rows().is_empty(), "the list still folds");
    }

    /// Under reduced motion a menu is open and gone in the same frame;
    /// otherwise a reopen mid-close carries on from the height it reached.
    #[test]
    fn menu_motion_reduce_motion_and_reopen() {
        for menu in menus() {
            let (name, app) = (menu.name, &menu.app);
            let motion = menu.motion();
            menu.set(true);
            let full = menu.frame(motion);
            menu.set(false);
            menu.frame(motion);

            Theme::get(app).set_reduce_motion(true);
            assert_eq!(menu.set(true), full, "{name}: open at once");
            assert_eq!(menu.set(false), 0.0, "{name}: gone at once");
            assert!(menu.rows().is_empty(), "{name}: its rows are gone");
            Theme::get(app).set_reduce_motion(false);

            menu.set(true);
            menu.frame(motion);
            menu.set(false);
            let folding = menu.frame(motion / 3);
            assert!(folding > 0.0 && folding < full, "{name}: {folding}");
            let reopened = menu.set(true);
            assert!(
                (reopened - folding).abs() < 0.5,
                "{name} reverses from {folding}, jumped to {reopened}"
            );
            let growing = menu.frame(motion / 3);
            assert!(
                growing > folding && growing < full,
                "{name} unfolding again: {folding} then {growing} of {full}"
            );
            assert_eq!(menu.frame(motion), full, "{name} open again");
        }
    }

    /// Opening another function's flyout cuts the open or folding one at
    /// once; a plain close folds the whole flyout back, and a folded one
    /// keeps no control.
    #[test]
    fn menu_motion_flyout_switch_cuts_the_old_one() {
        let rig = super::bar_rig(common::editor_controller("menu_motion_flyout"), 1440);
        let app = &rig.app;
        app.global::<Shell>().set_project_loaded(true);
        let motion = u64::try_from(Theme::get(app).get_motion_menu()).expect("a positive duration");
        // The left edge of every flyout drawn, which names its chip.
        let drawn_at = || -> Vec<f32> { folds(app).iter().map(|(at, _)| at.x).collect() };
        // A click on a chip's chevron and the frame it draws.
        let toggle = |label: &str| {
            super::left_click(&super::chip_chevron(app, label));
            rig.push();
            drawn_at()
        };
        let frame = |ms: u64| {
            advance(ms);
            drawn_at()
        };

        toggle("Brush");
        frame(motion);
        let brush = drawn_at();
        assert_eq!(brush.len(), 1, "the Brush flyout is open");

        toggle("Pipette");
        assert!(
            !drawn_at().contains(&brush[0]),
            "a switch cuts the old flyout in the same frame"
        );
        // Early enough that the next click still falls inside the old fold.
        let pipette = frame(motion / 6);
        assert!(
            pipette.len() == 1 && pipette != brush,
            "only the new flyout unfolds: {pipette:?}"
        );

        assert_eq!(
            toggle("Pipette"),
            pipette,
            "a close right after the switch folds the new flyout alone"
        );
        assert_eq!(frame(motion), Vec::<f32>::new());

        toggle("Brush");
        frame(motion);
        let full = fold(app).expect("the open flyout").1.height;
        assert_eq!(super::flyout_tracks(&rig).len(), 3, "its sliders");
        toggle("Brush");
        frame(motion / 2);
        let closing = drawn_height(app);
        assert!(
            closing > 0.0 && closing < full,
            "folding: {closing} of {full}"
        );
        assert_eq!(
            one_of(app, "FFFunctionFlyout").size().height,
            full,
            "the whole flyout folds back, rows included"
        );
        assert_eq!(frame(motion), Vec::<f32>::new());
        assert!(super::flyout_tracks(&rig).is_empty());

        // A folded or cut flyout destroys its controls, so none of them can
        // hold the keyboard.
        let keys = record_canvas_keys(app);
        for (leave, chip) in [("a close", "Brush"), ("a switch", "Pipette")] {
            toggle("Brush");
            frame(motion);
            super::drag_flyout_slider(&rig, 0);
            let slider = super::flyout_tracks(&rig).remove(0);
            let before = keys.borrow().len();
            press(app, Key::RightArrow);
            assert_eq!(keys.borrow().len(), before, "the slider holds arrows");
            toggle(chip);
            frame(motion);
            assert!(!slider.is_valid(), "after {leave} the slider is gone");
            if chip == "Brush" {
                press(app, Key::RightArrow);
                assert_eq!(keys.borrow().len(), before + 1, "after {leave}");
            } else {
                toggle(chip);
                frame(motion);
            }
        }

        toggle("Brush");
        frame(motion);
        assert_eq!(toggle("Brush"), brush, "the Brush flyout starts to fold");
        toggle("Pipette");
        assert!(
            !drawn_at().contains(&brush[0]),
            "opening another flyout cuts the folding one"
        );
    }
}

/// The "Save to" field keeps showing the controller's destination after
/// the user has typed into it: the fresh name after a write and the
/// re-derived default after the data folder changes.
#[test]
fn diagnostics_destination_field_follows_the_controller_after_an_edit() {
    use focusforge_gui::SettingsSection;
    use focusforge_gui::diagnostics::DiagnosticsStatus;
    use i_slint_backend_testing::mock_elapsed_time;
    use std::time::Duration;

    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    let rig = settings_escape::rig();
    rig.controller
        .lock()
        .unwrap()
        .set_diagnostics_dirs(Some(first.path().to_path_buf()));
    rig.open_settings(SettingsSection::Diagnostics);
    focusforge_gui::bridge::push_diagnostics_view(&rig.app, &rig.controller);

    let field_text = |rig: &settings_escape::Rig| {
        mock_elapsed_time(Duration::from_millis(50));
        ElementQuery::from_root(&rig.app)
            .match_id("FFDiagnosticsPanel::dest-field")
            .find_first()
            .expect("the Save to field")
            .query_descendants()
            .match_id("FFTextField::input")
            .find_first()
            .expect("the field's input")
            .accessible_value()
            .unwrap_or_default()
            .to_string()
    };
    let destination = |rig: &settings_escape::Rig| {
        rig.controller
            .lock()
            .unwrap()
            .diagnostics_view()
            .destination
    };

    rig.click_element("FFDiagnosticsPanel::dest-field");
    type_into(&rig.app, "-first");
    assert_eq!(
        field_text(&rig),
        destination(&rig),
        "typing edits the field"
    );
    let typed = destination(&rig);
    assert!(typed.contains("-first"), "{typed}");

    rig.controller
        .lock()
        .unwrap()
        .finish_bundle_write(DiagnosticsStatus::Written);
    focusforge_gui::bridge::push_diagnostics_view(&rig.app, &rig.controller);
    let fresh = destination(&rig);
    assert_ne!(fresh, typed, "a write moves the destination on");
    assert_eq!(field_text(&rig), fresh, "the field shows the fresh name");

    rig.click_element("FFDiagnosticsPanel::dest-field");
    type_into(&rig.app, "-second");
    assert_eq!(field_text(&rig), destination(&rig));
    let typed_again = destination(&rig);

    rig.controller
        .lock()
        .unwrap()
        .set_diagnostics_dirs(Some(second.path().to_path_buf()));
    focusforge_gui::bridge::push_diagnostics_view(&rig.app, &rig.controller);
    let rederived = destination(&rig);
    assert_ne!(rederived, typed_again);
    assert!(rederived.starts_with(second.path().to_str().unwrap()));
    assert_eq!(
        field_text(&rig),
        rederived,
        "the field shows the new default"
    );

    type_into(&rig.app, "x");
    assert_eq!(
        field_text(&rig),
        destination(&rig),
        "typing after a push still edits the field"
    );
}

/// A keystroke in the "Save to" field pushes the destination fields only: the
/// manifest rows model is the one pushed before, while the field's text
/// follows the controller.
#[test]
fn diagnostics_keystroke_keeps_the_manifest_rows_model() {
    use focusforge_gui::SettingsSection;

    let data = tempfile::tempdir().unwrap();
    let rig = settings_escape::rig();
    rig.controller
        .lock()
        .unwrap()
        .set_diagnostics_dirs(Some(data.path().to_path_buf()));
    rig.open_settings(SettingsSection::Diagnostics);
    focusforge_gui::bridge::push_diagnostics_view(&rig.app, &rig.controller);
    let rows = rig.app.global::<Shell>().get_diagnostics_rows();

    rig.click_element("FFDiagnosticsPanel::dest-field");
    type_into(&rig.app, "-typed");
    let typed = rig
        .controller
        .lock()
        .unwrap()
        .diagnostics_view()
        .destination;
    assert!(typed.contains("-typed"), "{typed}");
    assert_eq!(
        rig.app.global::<Shell>().get_diagnostics_destination(),
        typed.as_str()
    );
    assert!(
        rig.app.global::<Shell>().get_diagnostics_rows() == rows,
        "a keystroke keeps the manifest rows model"
    );
}

/// What `push_editor_toolbar` shows of the bar's right end: the toolbar's
/// left edge and width, the search field and separator when drawn, and the
/// x extents of Undo and Redo.
struct BarTail {
    bar_x: f32,
    bar_width: f32,
    field: Option<(f32, f32)>,
    dividers: Vec<f32>,
    undo: (f32, f32),
    redo: (f32, f32),
}

fn bar_tail(app: &AppWindow) -> BarTail {
    let (bar_x, _, bar_width, _) = rect(app, "AppWindow::editor-toolbar");
    let bar = one(app, "AppWindow::editor-toolbar");
    let field = ElementQuery::from_root(app)
        .match_id("FFSearchField::root")
        .find_first()
        .map(|f| (f.absolute_position().x, f.size().width));
    let dividers = bar
        .query_descendants()
        .match_type_name("FFDivider")
        .find_all()
        .iter()
        .map(|d| d.absolute_position().x)
        .collect();
    let span = |id: &str| {
        let (x, _, w, _) = rect(app, id);
        (x, w)
    };
    BarTail {
        bar_x,
        bar_width,
        field,
        dividers,
        undo: span("FFEditorToolbar::undo"),
        redo: span("FFEditorToolbar::redo"),
    }
}

/// While every registered function fits the bar the field and the separator
/// are not drawn and the chips reclaim their width; Undo and Redo keep their
/// places. Lowering the capacity brings the field and separator back
/// where they stood, ending 17 px before Undo.
#[test]
fn function_bar_hides_search_while_every_function_fits() {
    let right_inset = common::geometry_px("editor-toolbar-right-inset");
    for window in [1200, 1440] {
        let rig = bar_rig(common::editor_controller("bar_hides_search"), window);
        let case = format!("window {window}");
        let labels = || -> Vec<String> {
            all(&rig.app, "FFFunctionChip::body-area")
                .iter()
                .map(|body| body.accessible_label().unwrap().to_string())
                .collect()
        };
        assert_eq!(labels(), ["Brush", "Pipette"], "{case}");
        let tail = bar_tail(&rig.app);
        assert!(tail.field.is_none(), "{case}: no search field");
        assert!(tail.dividers.is_empty(), "{case}: no separator");
        assert!(
            (tail.bar_x + tail.bar_width - (tail.redo.0 + tail.redo.1) - right_inset).abs() < EPS,
            "{case}: Redo's right inset"
        );
        assert!((tail.redo.0 - (tail.undo.0 + tail.undo.1) - 5.0).abs() < EPS);

        rig.controller.lock().unwrap().set_function_bar_capacity(1);
        rig.push();
        let shown = bar_tail(&rig.app);
        let (field_x, field_w) = shown.field.expect("the field is drawn");
        assert_eq!(shown.dividers.len(), 1, "{case}: one separator");
        assert!(
            (shown.undo.0 - (field_x + field_w) - 17.0).abs() < EPS,
            "{case}: field ends {} px before Undo",
            shown.undo.0 - (field_x + field_w)
        );
        assert_eq!(shown.undo, tail.undo, "{case}: Undo stays put");
        assert_eq!(shown.redo, tail.redo, "{case}: Redo stays put");
    }
}

/// Chip rows as the bar's model would carry them: label, value text and
/// whether the chip is the temporary one.
fn pinned_chip_views(rows: &[(&str, &str, bool)]) -> Vec<focusforge_gui::FunctionChipView> {
    rows.iter()
        .enumerate()
        .map(
            |(i, (label, value, temporary))| focusforge_gui::FunctionChipView {
                temporary: *temporary,
                ..chip_view(label, value, i == 0, i == 0)
            },
        )
        .collect()
}

/// The chips, the field, the separator, Undo and Redo follow each other left
/// to right inside the toolbar without overlap: the chips are 28 px high pills
/// 10 px apart and the field is 210 px wide. Redo ends
/// `editor-toolbar-right-inset` before the bar's end. Returns where the chips
/// end and where the field starts, from the bar's left edge.
fn assert_bar_does_not_overlap(app: &AppWindow, case: &str) -> (f32, f32) {
    let tail = bar_tail(app);
    let bar_end = tail.bar_x + tail.bar_width;
    let (field_x, field_w) = tail.field.expect("the field is drawn");
    let mut chips = all(app, "FFEditorToolbar::chip");
    chips.sort_by(|a, b| a.absolute_position().x.total_cmp(&b.absolute_position().x));
    let spans: Vec<(f32, f32)> = chips
        .iter()
        .map(|chip| (chip.absolute_position().x, chip.size().width))
        .collect();
    let chips_end = spans.last().map(|(x, w)| x + w).expect("chips are shown");
    let measured = format!(
        "bar {}..{bar_end}, chips {spans:?}, field {field_x}+{field_w}, dividers {:?}, \
         undo {:?}, redo {:?}",
        tail.bar_x, tail.dividers, tail.undo, tail.redo
    );
    for chip in &chips {
        assert_eq!(chip.size().height, 28.0, "{case}: chip height; {measured}");
    }
    assert!(
        spans[0].0 >= tail.bar_x,
        "{case}: chips start inside the bar; {measured}"
    );
    for pair in spans.windows(2) {
        assert!(
            (pair[1].0 - (pair[0].0 + pair[0].1) - 10.0).abs() < EPS,
            "{case}: chips 10 px apart; {measured}"
        );
    }
    assert!(
        chips_end <= field_x,
        "{case}: chips end before the field; {measured}"
    );
    assert_eq!(field_w, 210.0, "{case}: field width; {measured}");
    assert_eq!(tail.dividers.len(), 1, "{case}: one separator; {measured}");
    assert!(
        field_x + field_w <= tail.dividers[0],
        "{case}: field before separator; {measured}"
    );
    assert!(
        tail.dividers[0] + 1.0 <= tail.undo.0,
        "{case}: separator before Undo; {measured}"
    );
    assert!(
        tail.undo.0 + tail.undo.1 <= tail.redo.0,
        "{case}: Undo before Redo; {measured}"
    );
    assert!(
        (bar_end - (tail.redo.0 + tail.redo.1) - common::geometry_px("editor-toolbar-right-inset"))
            .abs()
            < EPS,
        "{case}: Redo ends the toolbar's right inset before the bar end; {measured}"
    );
    (chips_end - tail.bar_x, field_x - tail.bar_x)
}

/// Three pinned chips with their value text, the search field, Undo and Redo
/// fit the minimum window side by side inside the toolbar.
#[test]
fn function_bar_fits_min_window_with_three_pins() {
    let app = app_at(1200, 760);
    app.global::<Shell>().set_show_empty_state(false);
    app.global::<Shell>().set_mode("editor".into());
    app.global::<Shell>().set_function_search_available(true);
    set_chips(
        &app,
        pinned_chip_views(&[
            ("Brush", "Lighten", false),
            ("Pipette", "", false),
            ("Function", "Detail", false),
        ]),
    );
    let (chips_end, field_x) = assert_bar_does_not_overlap(&app, "three pins");
    assert!(
        chips_end <= field_x,
        "chips end at {chips_end}, field at {field_x}"
    );
}

/// Beside a temporary chip, three pinned chips drop their value text: the
/// four chips lie inside the toolbar, end before the field, and a full
/// palette's footer text sits inside its panel.
#[test]
fn function_bar_drops_value_text_beside_temporary_chip() {
    let app = app_at(1200, 760);
    app.global::<Shell>().set_show_empty_state(false);
    app.global::<Shell>().set_mode("editor".into());
    app.global::<Shell>().set_function_search_available(true);
    set_chips(
        &app,
        pinned_chip_views(&[
            ("Brush", "", false),
            ("Pipette", "", false),
            ("Function", "", false),
            ("Function 2", "", true),
        ]),
    );
    assert_eq!(all(&app, "FFEditorToolbar::chip").len(), 4);
    let (chips_end, field_x) = assert_bar_does_not_overlap(&app, "four chips");
    assert!(
        chips_end <= field_x,
        "chips end at {chips_end}, field at {field_x}"
    );

    app.global::<Shell>().set_function_search_open(true);
    app.global::<Shell>()
        .set_function_search_footer_text("3 of 3 pinned".into());
    let (px, _, pw, _) = rect(&app, "FFSearchPalette::panel");
    let (tx, _, tw, _) = rect(&app, "FFSearchPalette::footer-line");
    assert!(tx >= px && tx + tw <= px + pw, "footer inside the panel");
    assert_eq!(
        one(&app, "FFSearchPalette::footer-line")
            .accessible_label()
            .as_deref(),
        Some("3 of 3 pinned")
    );
}

/// Every row of the open palette carries one pin button, and nothing else in
/// the window does. A click on a pin button toggles that pin, keeps the
/// palette open and neither chooses the row nor opens a flyout.
#[test]
fn pin_controls_live_only_in_search_list() {
    let pins = |app: &AppWindow| {
        ElementQuery::from_root(app)
            .match_type_name("FFPinButton")
            .find_all()
    };

    let hidden = bar_rig(common::editor_controller("pins_hidden"), 1440);
    open_search(&hidden);
    assert!(
        pins(&hidden.app).is_empty(),
        "no pin button while the search is hidden"
    );

    let rig = bar_rig(common::searchable_editor_controller("pins_in_list"), 1440);
    let app = &rig.app;
    assert!(pins(app).is_empty(), "the bar has no pin control");
    open_search(&rig);
    let rows = ElementQuery::from_root(app)
        .match_type_name("FFFunctionSearchRow")
        .find_all();
    assert_eq!(rows.len(), 2);
    for row in &rows {
        let own = row
            .query_descendants()
            .match_type_name("FFPinButton")
            .find_all();
        assert_eq!(own.len(), 1, "one pin button per row");
    }
    assert_eq!(pins(app).len(), 2, "no pin button outside the rows");
    let footer = || {
        one(app, "FFSearchPalette::footer-line")
            .accessible_label()
            .unwrap()
            .to_string()
    };
    assert_eq!(footer(), "2 of 3 pinned");

    // Pipette's key caps end 10 px before its pin button.
    let pipette_pin = pins(app).remove(1);
    let caps = rows[1]
        .query_descendants()
        .match_type_name("FFKeyCap")
        .find_all();
    let last = caps.last().unwrap();
    let caps_end = last.absolute_position().x + last.size().width;
    assert!((pipette_pin.absolute_position().x - caps_end - 10.0).abs() < EPS);
    assert_eq!(
        pipette_pin.accessible_label().as_deref(),
        Some("Unpin from bar")
    );

    rig.click(&pipette_pin);
    assert_eq!(footer(), "1 of 3 pinned");
    assert_eq!(
        pins(app).remove(1).accessible_label().as_deref(),
        Some("Pin to bar")
    );
    assert_eq!(
        search_row_labels(app),
        ["Brush", "Pipette"],
        "the palette stays open"
    );
    let chips: Vec<_> = all(app, "FFFunctionChip::body-area")
        .iter()
        .map(|body| body.accessible_label().unwrap().to_string())
        .collect();
    assert_eq!(chips, ["Brush"], "Pipette left the bar");
    assert!(rig.open_flyout_title().is_none(), "no flyout opened");
    assert!(!rig.picking(), "Pipette was not chosen");

    rig.click(&pins(app).remove(1));
    assert_eq!(footer(), "2 of 3 pinned");
}

/// The bridge maps each row's pinned and enabled flags and the pin footer
/// into the window's search properties.
#[test]
fn function_search_pushes_pins_and_footer() {
    use focusforge_gui::function_registry::FunctionId;
    use slint::Model;

    let rig = bar_rig(common::searchable_editor_controller("pins_pushed"), 1440);
    let flags = || -> Vec<(bool, bool)> {
        let group = rig
            .app
            .global::<Shell>()
            .get_function_search_groups()
            .row_data(0)
            .unwrap();
        group
            .rows
            .iter()
            .map(|row| (row.pinned, row.pin_enabled))
            .collect()
    };
    assert!(rig.app.global::<Shell>().get_function_search_available());
    assert_eq!(flags(), [(true, true), (true, true)]);
    assert_eq!(
        rig.app.global::<Shell>().get_function_search_footer_text(),
        "2 of 3 pinned"
    );

    rig.controller
        .lock()
        .unwrap()
        .toggle_function_pin(FunctionId::Pipette);
    rig.push();
    assert_eq!(flags(), [(true, true), (false, true)]);
    assert_eq!(
        rig.app.global::<Shell>().get_function_search_footer_text(),
        "1 of 3 pinned"
    );

    let default_rig = bar_rig(common::editor_controller("pins_not_available"), 1440);
    assert!(
        !default_rig
            .app
            .global::<Shell>()
            .get_function_search_available()
    );
}

// --- Native close request --------------------------------------------------

mod native_close {
    use super::*;
    use slint::platform::WindowEvent;
    use std::sync::{Arc, Mutex};

    /// A shown window over `controller`, wired the way the application runs
    /// it.
    fn shown(controller: AppController) -> (AppWindow, SharedController, impl Sized) {
        let controller: SharedController = Arc::new(Mutex::new(controller));
        let app = app_at(1440, 900);
        let installed = focusforge_gui::bridge::install(
            &app,
            controller.clone(),
            common::empty_canvas(),
            Default::default(),
        );
        app.show().unwrap();
        assert!(app.window().is_visible());
        (app, controller, installed)
    }

    /// The close request a native close (Alt+F4, taskbar, `WM_CLOSE`)
    /// produces; whether the window is still shown afterwards.
    fn close_natively(app: &AppWindow) -> bool {
        app.window().dispatch_event(WindowEvent::CloseRequested);
        app.window().is_visible()
    }

    #[test]
    fn native_close_keeps_the_window_only_while_a_guard_is_pending() {
        let (app, _controller, _installed) = shown(common::scratch_controller("native_close_idle"));
        assert!(!close_natively(&app), "nothing pending: the window hides");

        let (app, controller, _installed) = shown(common::fused_tab("native_close_held", 1));
        assert!(close_natively(&app), "a held checkpoint keeps the window");
        assert!(
            controller.lock().unwrap().pending_quit_copy().is_some(),
            "the held checkpoint is asked about"
        );

        // The export starts after the window is wired: wiring settles whatever
        // a worker parked before it.
        let out = common::tree("native_close_export_out");
        let mut saved = common::fused_tab("native_close_export", 1);
        common::save_to_proposed(&mut saved);
        let (app, controller, _installed) = shown(saved);
        {
            let mut controller = controller.lock().unwrap();
            controller.checkpoint_export_requested();
            controller.export_select_format("PNG");
            controller.export_confirmed(|_| Some(out.join("waited.png")));
            assert!(controller.take_export_started(), "the export must start");
        }
        assert!(close_natively(&app), "a running export keeps the window");
        assert!(
            controller.lock().unwrap().close_waits_for_export(),
            "the close waits for the export"
        );
    }
}

// tier: synthetic; layer: GUI view
#[test]
fn choice_selection_reports_the_variant_id_in_the_export_dialog() {
    use focusforge_gui::ParamTexts;
    use focusforge_gui::export_settings::ExportChoice;
    use focusforge_gui::job::ExportFormat;
    use slint::platform::{PointerEventButton, WindowEvent};

    let app = app_at(1440, 900);
    focusforge_gui::window_language::apply(Some("qps"));
    let chosen = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let record = chosen.clone();
    app.global::<Shell>()
        .on_export_option_chosen(move |id, variant| {
            record
                .borrow_mut()
                .push((id.to_string(), variant.to_string()));
        });
    let view = ExportChoice {
        format: ExportFormat::Jpeg,
        ..ExportChoice::default()
    }
    .view(None);
    focusforge_gui::bridge::push_export_view(&app, &view);
    app.global::<Shell>().set_export_stage("ready".into());
    app.global::<Shell>().set_export_open(true);

    let texts = app.global::<ParamTexts>();
    for (variant, english) in [("444", "4:4:4"), ("420", "4:2:0")] {
        let label = texts.invoke_choice(
            "export/jpeg".into(),
            "jpeg-subsampling".into(),
            variant.into(),
            english.into(),
        );
        assert_ne!(label, english);
        let segment = ElementHandle::find_by_accessible_label(&app, &label)
            .find(|e| e.accessible_role() == Some(AccessibleRole::Button))
            .unwrap_or_else(|| panic!("no segment {label:?}"));
        let selected = view.rows[1].selected == variant;
        assert_eq!(segment.accessible_checked(), Some(selected), "{variant}");
        let position = common::element_center(&segment);
        let button = PointerEventButton::Left;
        for event in [
            WindowEvent::PointerMoved { position },
            WindowEvent::PointerPressed { position, button },
            WindowEvent::PointerReleased { position, button },
        ] {
            app.window().dispatch_event(event);
        }
        assert_eq!(
            chosen.borrow_mut().pop(),
            Some(("jpeg-subsampling".to_string(), variant.to_string()))
        );
    }
}

/// A one-value export edit keeps the row model, the format segments and every
/// row's choice models and notifies one row; a format switch shows the new
/// format's rows and its open menu.
#[test]
fn export_edit_keeps_unchanged_rows() {
    use focusforge_gui::export_settings::ExportChoice;
    use focusforge_gui::job::ExportFormat;
    use slint::Model;
    if common::ran_in_child("shell::export_edit_keeps_unchanged_rows") {
        return;
    }
    focusforge_core::timing::enable_trace_accounting();
    let notified = || {
        focusforge_core::timing::timing_snapshot()
            .expect("trace accounting is enabled")
            .row_updates
    };
    let nested = |app: &AppWindow| {
        app.global::<Shell>()
            .get_export_rows()
            .iter()
            .map(|row| (row.choices, row.choice_ids))
            .collect::<Vec<_>>()
    };
    for format in [ExportFormat::Tiff, ExportFormat::Jpeg] {
        let at = format!("{format:?}");
        let app = app_at(1440, 900);
        let choice = ExportChoice {
            format,
            ..ExportChoice::default()
        };
        let mut view = choice.view(None);
        focusforge_gui::bridge::push_export_view(&app, &view);
        let rows = app.global::<Shell>().get_export_rows();
        let segments = app.global::<Shell>().get_export_format_segments();
        let kept = nested(&app);

        view.rows[0].value_text.push('0');
        let start = notified();
        focusforge_gui::bridge::push_export_view(&app, &view);
        assert_eq!(notified() - start, 1, "{at}: the edited row alone");
        assert!(
            app.global::<Shell>().get_export_rows() == rows,
            "{at}: rows model kept"
        );
        assert!(
            app.global::<Shell>().get_export_format_segments() == segments,
            "{at}: segments kept"
        );
        assert!(nested(&app) == kept, "{at}: every row's choices kept");

        let other = ExportChoice {
            format: ExportFormat::Png,
            ..ExportChoice::default()
        };
        let menu = other
            .view(None)
            .rows
            .iter()
            .find(|row| !row.choices.is_empty())
            .map(|row| row.id.clone())
            .expect("a menu row");
        let switched = other.view(Some(&menu));
        focusforge_gui::bridge::push_export_view(&app, &switched);
        let shown: Vec<(String, Vec<String>)> = app
            .global::<Shell>()
            .get_export_rows()
            .iter()
            .map(|row| {
                let choices = row.choices.iter().map(|c| c.to_string()).collect();
                (row.label.to_string(), choices)
            })
            .collect();
        let expected: Vec<(String, Vec<String>)> = switched
            .rows
            .iter()
            .map(|row| (row.label.clone(), row.choices.clone()))
            .collect();
        assert_eq!(shown, expected, "{at}: the switched format's rows");
        assert_eq!(
            app.global::<Shell>().get_export_open_menu(),
            menu.as_str(),
            "{at}: menu"
        );
    }
}

// --- Press ripple ------------------------------------------------------------

mod press_ripple {
    use focusforge_gui::Shell;
    use std::rc::Rc;

    use focusforge_gui::{AppWindow, ComparisonWindow, Theme, comparison};
    use i_slint_backend_testing::{AccessibleRole, ElementHandle, ElementQuery};
    use slint::platform::{PointerEventButton, WindowEvent};
    use slint::{ComponentHandle, Global, LogicalPosition};

    use super::fading_overlays::advance;
    use super::{
        BarRig, EPS, all, app_at, bar_rig, chip_body, chip_chevron, chip_view, common, one,
        open_search, set_chips, string_model,
    };

    /// `Theme.motion-press` in milliseconds.
    const MOTION: u64 = 250;

    /// A window that holds ripple hosts.
    trait Ui {
        fn native(&self) -> &slint::Window;
        fn query(&self) -> ElementQuery;
        fn set_reduce_motion(&self, on: bool);
    }

    impl Ui for AppWindow {
        fn native(&self) -> &slint::Window {
            self.window()
        }
        fn query(&self) -> ElementQuery {
            ElementQuery::from_root(self)
        }
        fn set_reduce_motion(&self, on: bool) {
            Theme::get(self).set_reduce_motion(on);
        }
    }

    impl Ui for ComparisonWindow {
        fn native(&self) -> &slint::Window {
            self.window()
        }
        fn query(&self) -> ElementQuery {
            ElementQuery::from_root(self)
        }
        fn set_reduce_motion(&self, on: bool) {
            comparison::Theme::get(self).set_reduce_motion(on);
        }
    }

    impl Ui for BarRig {
        fn native(&self) -> &slint::Window {
            self.app.native()
        }
        fn query(&self) -> ElementQuery {
            self.app.query()
        }
        fn set_reduce_motion(&self, on: bool) {
            self.app.set_reduce_motion(on);
        }
    }

    /// `(x, y, width, height)` in logical pixels.
    fn bounds(element: &ElementHandle) -> [f32; 4] {
        let (at, size) = (element.absolute_position(), element.size());
        [at.x, at.y, size.width, size.height]
    }

    fn assert_near(got: [f32; 4], expected: [f32; 4], case: &str) {
        assert!(
            got.iter().zip(expected).all(|(g, e)| (g - e).abs() < EPS),
            "{case}: got {got:?}, expected {expected:?}"
        );
    }

    fn is_circle(id: slint::SharedString) -> bool {
        id == "FFPressRipple::circle"
    }

    /// The centre and diameter of every ripple circle drawn in `ui`.
    fn circles(ui: &dyn Ui) -> Vec<((f32, f32), f32)> {
        ui.query()
            .match_id("FFPressRipple::circle")
            .find_all()
            .iter()
            .map(|circle| {
                let [x, y, w, h] = bounds(circle);
                assert!((w - h).abs() < EPS, "a circle: {w} x {h}");
                ((x + w / 2.0, y + h / 2.0), w)
            })
            .collect()
    }

    /// The diameter of the one circle drawn, which sits at `centre`.
    fn diameter_at(ui: &dyn Ui, centre: (f32, f32), case: &str) -> f32 {
        let drawn = circles(ui);
        assert_eq!(drawn.len(), 1, "{case}: one circle, got {drawn:?}");
        let ((x, y), diameter) = drawn[0];
        assert!(
            (x - centre.0).abs() < EPS && (y - centre.1).abs() < EPS,
            "{case}: centred at ({x}, {y}), pressed at {centre:?}"
        );
        diameter
    }

    fn assert_none(ui: &dyn Ui, case: &str) {
        assert_eq!(circles(ui), [], "{case}: no circle");
    }

    fn pointer(ui: &dyn Ui, (x, y): (f32, f32), down: bool) {
        let position = LogicalPosition::new(x, y);
        let button = PointerEventButton::Left;
        let window = ui.native();
        if down {
            window.dispatch_event(WindowEvent::PointerMoved { position });
            window.dispatch_event(WindowEvent::PointerPressed { position, button });
        } else {
            window.dispatch_event(WindowEvent::PointerReleased { position, button });
        }
        advance(0);
    }

    fn press(ui: &dyn Ui, at: (f32, f32)) {
        pointer(ui, at, true);
    }

    fn release(ui: &dyn Ui, at: (f32, f32)) {
        pointer(ui, at, false);
    }

    /// Points just inside the top-left and the bottom-right corner.
    fn corners([x, y, w, h]: [f32; 4]) -> [(f32, f32); 2] {
        [(x + 2.0, y + 2.0), (x + w - 2.0, y + h - 2.0)]
    }

    struct Host {
        name: &'static str,
        ui: Rc<dyn Ui>,
        element: ElementHandle,
    }

    fn host(name: &'static str, ui: Rc<dyn Ui>, element: ElementHandle) -> Host {
        // Lets a dialog or panel that opened finish moving.
        advance(500);
        Host { name, ui, element }
    }

    fn button(app: &AppWindow, label: &str) -> ElementHandle {
        let mut found: Vec<_> = ElementHandle::find_by_accessible_label(app, label)
            .filter(|e| e.accessible_role() == Some(AccessibleRole::Button))
            .collect();
        assert_eq!(found.len(), 1, "exactly one button named {label:?}");
        found.remove(0)
    }

    fn window_with(set_up: impl FnOnce(&AppWindow)) -> Rc<AppWindow> {
        let app = app_at(1440, 900);
        set_up(&app);
        advance(500);
        Rc::new(app)
    }

    /// The shell with a project open.
    fn loaded() -> Rc<AppWindow> {
        window_with(|app| {
            app.global::<Shell>().set_show_empty_state(false);
            app.global::<Shell>().set_project_loaded(true);
        })
    }

    fn export_dialog() -> Rc<AppWindow> {
        window_with(|app| {
            app.global::<Shell>().set_export_stage("ready".into());
            app.global::<Shell>()
                .set_export_format_segments(string_model(&["TIFF", "PNG"]));
            app.global::<Shell>()
                .set_export_format_selected("PNG".into());
            app.global::<Shell>().set_export_open(true);
        })
    }

    /// The About tab in a window too short for it, so it scrolls.
    fn short_about_tab(check_enabled: bool) -> Rc<AppWindow> {
        window_with(|app| {
            app.window().set_size(slint::PhysicalSize::new(1440, 330));
            focusforge_gui::bridge::push_about_view(app);
            app.global::<Shell>()
                .set_update_controls(focusforge_gui::UpdateControlsState {
                    check_enabled,
                    result_text: "A newer version is available".into(),
                    ..Default::default()
                });
            app.global::<Shell>().set_settings_open(true);
            app.global::<Shell>().set_settings_section("about".into());
        })
    }

    fn settings_rows(reset_enabled: bool, more_disabled: bool) -> Rc<AppWindow> {
        window_with(|app| {
            app.global::<Shell>().set_show_empty_state(false);
            app.global::<Shell>().set_project_loaded(true);
            app.global::<Shell>().set_dock_tab("settings".into());
            let rows = vec![
                focusforge_gui::SettingsRow {
                    kind: "reset-all".into(),
                    selected: reset_enabled.to_string().into(),
                    ..Default::default()
                },
                focusforge_gui::SettingsRow {
                    kind: "more".into(),
                    disabled: more_disabled,
                    top: 100.0,
                    extent: 32.0,
                    ..Default::default()
                },
            ];
            app.global::<Shell>()
                .set_settings_rows(Rc::new(slint::VecModel::from(rows)).into());
            app.global::<Shell>().set_settings_content_height(200.0);
        })
    }

    fn chip_bar(muted: bool) -> Rc<AppWindow> {
        window_with(|app| {
            app.global::<Shell>().set_show_empty_state(false);
            app.global::<Shell>().set_mode("editor".into());
            let mut view = chip_view("Brush", "40", false, false);
            view.muted = muted;
            set_chips(app, vec![view]);
        })
    }

    /// One enabled host of every kind that animates a press, over a project
    /// named `project`.
    fn hosts(project: &str) -> Vec<Host> {
        let mut hosts = Vec::new();
        let mut add = |name, ui: Rc<AppWindow>, element: fn(&AppWindow) -> ElementHandle| {
            let element = element(&ui);
            hosts.push(host(name, ui, element));
        };

        add("primary button", export_dialog(), |app| {
            button(app, "Export")
        });
        add("quiet button", export_dialog(), |app| button(app, "Cancel"));
        add("segment", export_dialog(), |app| {
            // The mode switch's two segments come first in tree order.
            all(app, "FFSegmented::segment").remove(2)
        });
        add("icon button", loaded(), |app| {
            one(app, "FFZoomCluster::zoom-in")
        });
        add("zoom fit", loaded(), |app| {
            one(app, "FFZoomCluster::zoom-fit")
        });
        add("undock control", loaded(), |app| {
            all(app, "FFPane::pane-undock").remove(0)
        });
        add("tab strip button", loaded(), |app| {
            one(app, "FFTabStrip::plus-button")
        });
        let rail = window_with(|app| app.global::<Shell>().set_projects_overlay_open(true));
        add("rail action", rail, |app| {
            one(app, "FFProjectsRail::new-project")
        });
        add("reset all", settings_rows(true, false), |app| {
            one(app, "FFResetAll::area")
        });
        add("more toggle", settings_rows(true, false), |app| {
            one(app, "FFMoreToggle::header-area")
        });
        add("chip body", chip_bar(false), |app| chip_body(app, "Brush"));
        add("chip chevron", chip_bar(false), |app| {
            chip_chevron(app, "Brush")
        });

        // A compact button inside a scrolling panel.
        add("compact button", short_about_tab(true), |app| {
            button(app, "Check now")
        });

        let rig = bar_rig(common::searchable_editor_controller(project), 1440);
        open_search(&rig);
        advance(500);
        let pin = ElementQuery::from_root(&rig.app)
            .match_type_name("FFPinButton")
            .find_all()
            .remove(0);
        hosts.push(host("pin button", Rc::new(rig), pin));

        let comparison = ComparisonWindow::new().unwrap();
        comparison
            .window()
            .set_size(slint::PhysicalSize::new(820, 600));
        let control = ElementQuery::from_root(&comparison)
            .match_id("FFWindowBar::minimize")
            .find_first()
            .expect("the minimize control");
        hosts.push(host("window control", Rc::new(comparison), control));
        hosts
    }

    #[test]
    fn button_ripple_follows_the_press_point() {
        for Host { name, ui, element } in hosts("ripple_follows") {
            let ui = ui.as_ref();
            let host_box = bounds(&element);
            let [first, second] = corners(host_box);
            let far = (host_box[2] - 2.0).hypot(host_box[3] - 2.0);
            // A scrolling panel holds a press back, so it draws on release.
            let held_back = name == "compact button";

            for at in [first, second] {
                let case = format!("{name} at {at:?}");
                assert_none(ui, &case);
                press(ui, at);
                if held_back {
                    assert_none(ui, &format!("{case}: the press is held back"));
                }
                release(ui, at);
                assert!(
                    diameter_at(ui, at, &case) < EPS,
                    "{case}: starts as a point"
                );

                // The ripple and its clip cover exactly the host.
                let running: Vec<(ElementHandle, Vec<ElementHandle>)> = ui
                    .query()
                    .match_type_name("FFPressRipple")
                    .find_all()
                    .into_iter()
                    .filter_map(|ripple| {
                        // What it draws; the timer among its children has no size.
                        let drawn: Vec<_> = ripple
                            .query_descendants()
                            .find_all()
                            .into_iter()
                            .filter(|e| e.size().width > 0.0 || e.id().is_some_and(is_circle))
                            .collect();
                        (!drawn.is_empty()).then_some((ripple, drawn))
                    })
                    .collect();
                assert_eq!(running.len(), 1, "{case}: one ripple runs");
                let (ripple, drawn) = &running[0];
                assert_near(bounds(ripple), host_box, &case);
                let (circle, clip): (Vec<_>, Vec<_>) =
                    drawn.iter().partition(|e| e.id().is_some_and(is_circle));
                assert!(
                    circle.len() == 1 && !clip.is_empty(),
                    "{case}: clip, circle"
                );
                for element in clip {
                    assert_near(bounds(element), host_box, &format!("{case}: clip"));
                }

                let mut last = 0.0;
                for step in [60, 60, 60, MOTION - 181] {
                    advance(step);
                    let grown = diameter_at(ui, at, &case);
                    assert!(grown > last, "{case}: grows, {last} then {grown}");
                    last = grown;
                }
                assert!(
                    (last - 2.0 * far).abs() < 1.0,
                    "{case}: ends over the farthest corner, {last} for {far}"
                );
                advance(2);
                assert_none(ui, &format!("{case}: after the end"));
            }

            // A second press mid-way starts again from its own point.
            press(ui, first);
            release(ui, first);
            advance(150);
            let before = diameter_at(ui, first, name);
            press(ui, second);
            release(ui, second);
            let restarted = diameter_at(ui, second, name);
            assert!(restarted < before, "{name}: restarts, {restarted}");
            advance(150);
            diameter_at(ui, second, &format!("{name}: runs its full time again"));
            advance(MOTION);
            assert_none(ui, name);

            if held_back {
                continue;
            }
            // The release of a press that already draws starts nothing.
            press(ui, first);
            advance(100);
            let drawn = diameter_at(ui, first, name);
            release(ui, first);
            assert_eq!(diameter_at(ui, first, name), drawn, "{name}: no restart");
            advance(MOTION);
            press(ui, first);
            advance(MOTION + 50);
            assert_none(ui, &format!("{name}: held past the end"));
            release(ui, first);
            assert_none(ui, &format!("{name}: released past the end"));
        }

        // A host in a scrolling panel draws only if its `clicked` says so.
        for path in common::find_slint_files(&common::ui_dir()) {
            let code = common::strip_line_comments(&std::fs::read_to_string(&path).unwrap());
            assert_eq!(
                code.matches("FFPressRipple {").count(),
                code.matches("ripple.click();").count(),
                "{}: every ripple is started from its host's `clicked`",
                path.display()
            );
        }
    }

    #[test]
    fn button_ripple_none_when_disabled_or_reduced_motion() {
        for Host { name, ui, element } in hosts("ripple_none") {
            let ui = ui.as_ref();
            let [at, _] = corners(bounds(&element));
            ui.set_reduce_motion(true);
            press(ui, at);
            assert_none(ui, &format!("{name}, reduced motion, pressed"));
            advance(50);
            release(ui, at);
            assert_none(ui, &format!("{name}, reduced motion, released"));

            ui.set_reduce_motion(false);
            press(ui, at);
            release(ui, at);
            diameter_at(ui, at, &format!("{name}: motion back on"));
            ui.set_reduce_motion(true);
            advance(0);
            assert_none(ui, &format!("{name}: reduced motion cuts a running ripple"));
            ui.set_reduce_motion(false);
            advance(MOTION);
        }

        let idle = window_with(|app| app.global::<Shell>().set_show_empty_state(false));
        let rail = window_with(|app| {
            app.global::<Shell>().set_projects_overlay_open(true);
            app.global::<Shell>().set_projects_save_enabled(false);
        });
        let (about, settings) = (short_about_tab(false), settings_rows(false, true));
        let muted = chip_bar(true);
        for (name, app, element) in [
            ("icon button", &idle, one(&idle, "FFZoomCluster::zoom-in")),
            ("zoom fit", &idle, one(&idle, "FFZoomCluster::zoom-fit")),
            (
                "rail action",
                &rail,
                one(&rail, "FFProjectsRail::save-project"),
            ),
            ("button", &about, button(&about, "Check now")),
            ("reset all", &settings, one(&settings, "FFResetAll::area")),
            (
                "more toggle",
                &settings,
                one(&settings, "FFMoreToggle::header-area"),
            ),
            ("muted chip body", &muted, chip_body(&muted, "Brush")),
        ] {
            let ui: &AppWindow = app;
            if name != "muted chip body" {
                assert_eq!(element.accessible_enabled(), Some(false), "{name}");
            }
            let [at, _] = corners(bounds(&element));
            press(ui, at);
            assert_none(ui, &format!("disabled {name}, pressed"));
            release(ui, at);
            assert_none(ui, &format!("disabled {name}, released"));
        }

        // The chevron of a muted chip still opens its settings.
        let [at, _] = corners(bounds(&chip_chevron(&muted, "Brush")));
        press(muted.as_ref(), at);
        release(muted.as_ref(), at);
        diameter_at(muted.as_ref(), at, "muted chip chevron");
        advance(MOTION);

        // A host disabled mid-way drops its ripple.
        let app = loaded();
        let [at, _] = corners(bounds(&one(&app, "FFZoomCluster::zoom-fit")));
        press(app.as_ref(), at);
        diameter_at(app.as_ref(), at, "zoom fit");
        app.global::<Shell>().set_project_loaded(false);
        advance(0);
        assert_none(app.as_ref(), "disabled mid-way");
        release(app.as_ref(), at);
    }
}

// ---- Live stack ------------------------------------------------------------

/// A headless window on the Live stack tab.
fn live_app(width: u32, height: u32) -> AppWindow {
    let app = app_at(width, height);
    let shell = app.global::<Shell>();
    shell.set_show_empty_state(false);
    shell.set_live_stack_selected(true);
    app
}

/// `count` Live frame rows at the Live row slot, as the bridge pushes them.
fn set_live_frames(app: &AppWindow, count: usize) {
    let slot = common::geometry_px("live-row-height");
    let rows: Vec<_> = (0..count)
        .map(|i| focusforge_gui::ImageRowView {
            kind: "frame".into(),
            index: i as i32,
            top: slot * i as f32,
            height: slot,
            name: format!("{i:04}.tif").into(),
            full_name: format!("{i:04}.tif").into(),
            ..Default::default()
        })
        .collect();
    let shell = app.global::<Shell>();
    shell.set_live_frames(std::rc::Rc::new(slint::VecModel::from(rows)).into());
    shell.set_live_frames_content_height(slot * count as f32);
}

/// `(x, y, width, height)` of every element whose accessible label is `text`.
fn label_rects(app: &AppWindow, text: &str) -> Vec<(f32, f32, f32, f32)> {
    ElementHandle::find_by_accessible_label(app, text)
        .map(|e| {
            let (p, s) = (e.absolute_position(), e.size());
            (p.x, p.y, s.width, s.height)
        })
        .collect()
}

/// The labels `text` matches whose top lies inside `within`.
fn label_rects_in(
    app: &AppWindow,
    text: &str,
    within: (f32, f32, f32, f32),
) -> Vec<(f32, f32, f32, f32)> {
    label_rects(app, text)
        .into_iter()
        .filter(|r| r.1 >= within.1 && r.1 < within.1 + within.3)
        .collect()
}

fn theme_px(name: &str) -> f32 {
    let source = fs::read_to_string(common::ui_dir().join("theme.slint")).unwrap();
    common::geometry_px_in(&source, name)
}

/// Connection block, tab row, content and rig status follow each other down
/// the Live dock, the status block's bottom is the dock's, the Next run card
/// sits under the tab row, and the rig popover is drawn over the tab row and
/// after it. Draw order is not in the element tree, so the last-child rule is
/// read from `dock.slint`.
#[test]
fn live_stack_dock_orders_connection_tabs_list_rig_status() {
    let g = common::geometry_px;
    for (width, height) in [(1440u32, 900u32), (1200, 760)] {
        for tab in ["images", "settings"] {
            for frames in [0usize, 80] {
                let case = format!("{width}x{height} {tab} {frames} frames");
                let app = live_app(width, height);
                app.global::<Shell>().set_dock_tab(tab.into());
                set_live_frames(&app, frames);

                let dock = rect(&app, "FFDock::root");
                let header = rect(&app, "FFDock::rig-header");
                let tabs = rect(&app, "FFDock::dock-tabs");
                let status = rect(&app, "FFDock::rig-status");
                assert_eq!(
                    header,
                    (dock.0, dock.1, dock.2, g("connection-height")),
                    "{case}: the connection block tops the dock"
                );
                assert!(
                    tabs.1 >= header.1 + header.3,
                    "{case}: tabs under the connection"
                );
                assert_eq!(
                    status,
                    (
                        dock.0,
                        dock.1 + dock.3 - g("rig-status-height"),
                        dock.2,
                        g("rig-status-height")
                    ),
                    "{case}: the rig status ends at the dock's bottom"
                );
                let tabs_bottom = tabs.1 + tabs.3;

                if tab == "settings" {
                    assert!(label_rects(&app, "Next run").is_empty(), "{case}: no card");
                    assert!(label_rects(&app, "No frames yet").is_empty(), "{case}");
                    assert!(
                        ElementQuery::from_root(&app)
                            .match_id("FFDock::live-list")
                            .find_first()
                            .is_none(),
                        "{case}: no frame list on Settings"
                    );
                    continue;
                }
                let card = label_rects(&app, "Next run");
                assert_eq!(card.len(), 1, "{case}: one Next run heading");
                assert!(
                    card[0].1 >= tabs_bottom,
                    "{case}: the card sits under the tab row"
                );
                if frames == 0 {
                    let empty = label_rects(&app, "No frames yet");
                    assert_eq!(empty.len(), 1, "{case}");
                    assert!(
                        empty[0].1 > card[0].1,
                        "{case}: the placeholder follows the card"
                    );
                    assert!(
                        empty[0].1 + empty[0].3 <= status.1,
                        "{case}: above the rig status"
                    );
                } else {
                    let list = rect(&app, "FFDock::live-list");
                    assert!(
                        list.1 >= card[0].1 + card[0].3,
                        "{case}: the list follows the card"
                    );
                    assert_eq!(
                        list.1 + list.3,
                        status.1,
                        "{case}: the list ends at the rig status"
                    );
                    assert!(
                        frames as f32 * g("live-row-height") > list.3,
                        "{case}: the list has to scroll"
                    );
                }
            }
        }
    }

    // The popover covers the tab row, and the header is the dock's last child.
    let app = live_app(1440, 900);
    app.global::<Shell>().set_rig(focusforge_gui::RigView {
        name: "Simulator".into(),
        status: "Not connected".into(),
        action: "Connect".into(),
        menu_open: true,
        chosen: true,
        ..Default::default()
    });
    i_slint_backend_testing::mock_elapsed_time(std::time::Duration::from_secs(1));
    let tabs = rect(&app, "FFDock::dock-tabs");
    let header = rect(&app, "FFDock::rig-header");
    assert!(
        !label_rects(&app, "Profiles").is_empty(),
        "the popover is open"
    );
    let popover = ElementQuery::from_root(&app)
        .match_descendants()
        .match_type_name("FFPopover")
        .find_first()
        .expect("the open popover");
    let (at, size) = (popover.absolute_position(), popover.size());
    assert!(
        at.y >= header.1 + header.3 && at.y < tabs.1 + tabs.3 && at.y + size.height > tabs.1,
        "the popover starts under the connection block and reaches over the tab row"
    );
    let dock = fs::read_to_string(common::ui_dir().join("shell/dock.slint")).unwrap();
    let last_child = dock.rsplit(" := ").next().unwrap();
    assert!(
        last_child.starts_with("FFRigHeader"),
        "the connection block is declared last, so it draws over the tabs"
    );
}

/// A status or failure line wider than the header's text column wraps, the
/// header grows by the lines it adds, the pill stays centred on it and the tab
/// row follows its bottom edge.
// tier: synthetic; layer: GUI view
#[test]
fn live_stack_rig_header_grows_with_a_long_status_line() {
    let g = common::geometry_px;
    let long = "The camera and the rail cannot be reached over the network connection";
    for failed in [false, true] {
        let app = live_app(1200, 760);
        let case = format!("failed {failed}");
        let set = |status: &str| {
            app.global::<Shell>().set_rig(focusforge_gui::RigView {
                name: "Simulator".into(),
                status: status.into(),
                failed,
                action: "Connect".into(),
                action_enabled: true,
                chosen: true,
                ..Default::default()
            });
        };
        set("Not connected");
        let one_line = rect(&app, "FFDock::rig-header");
        assert_eq!(one_line.3, g("connection-height"), "{case}: a short status");

        set(long);
        let header = rect(&app, "FFDock::rig-header");
        assert!(header.3 > one_line.3, "{case}: the header grows");
        let tabs = rect(&app, "FFDock::dock-tabs");
        assert_eq!(
            tabs.1,
            header.1 + header.3 + theme_px("space-1"),
            "{case}: the tab row follows"
        );
        let text = label_rects_in(&app, long, header);
        assert_eq!(text.len(), 1, "{case}");
        assert!(
            text[0].1 + text[0].3 <= header.1 + header.3,
            "{case}: inside the header"
        );
        let button = label_rects_in(&app, "Connect", header)
            .into_iter()
            .find(|r| r.3 == g("connection-button-height"))
            .expect("the pill");
        assert_eq!(
            button.1 + button.3 / 2.0,
            header.1 + header.3 / 2.0,
            "{case}: the pill is centred"
        );
    }
}

/// Pills hugging their labels from the left, one per transport state, and the
/// line after the last one; no pill is outlined or transparent. Element kinds
/// are not in the element tree, so they are read from `toolbar.slint`.
#[test]
fn live_stack_toolbar_holds_only_its_transport() {
    let g = common::geometry_px;
    let (inset, gap) = (theme_px("space-3"), theme_px("space-2"));
    let ids = [
        "capture-pause-button",
        "capture-resume-button",
        "start-capture-button",
        "capture-stop-button",
        "capture-stopping-button",
    ];
    for (state, shown) in [
        ("idle", vec!["start-capture-button"]),
        (
            "running",
            vec!["capture-pause-button", "capture-stop-button"],
        ),
        (
            "paused",
            vec!["capture-resume-button", "capture-stop-button"],
        ),
        ("stopping", vec!["capture-stopping-button"]),
        (
            "resumable",
            vec!["capture-resume-button", "start-capture-button"],
        ),
    ] {
        for line in ["", "Connect the rig", "Camera busy"] {
            let case = format!("{state} line {line:?}");
            let app = live_app(1440, 900);
            let shell = app.global::<Shell>();
            shell.set_toolbar_run_state(state.into());
            // A greyed reason, or a refused start's error.
            if line == "Camera busy" {
                shell.set_capture_error(line.into());
            } else {
                shell.set_start_capture_reason(line.into());
            }
            let toolbar = rect(&app, "FFToolbar::root");
            let pill_y = toolbar.1 + (g("toolbar-height") - 1.0 - g("button-height")) / 2.0;

            let present = ids
                .into_iter()
                .filter(|id| !all(&app, &format!("FFToolbar::{id}")).is_empty())
                .count();
            assert_eq!(present, shown.len(), "{case}: only the state's pills");
            let mut right = toolbar.0 + inset - gap;
            for id in &shown {
                let pill = rect(&app, &format!("FFToolbar::{id}"));
                assert_eq!(pill.0, right + gap, "{case}: {id} follows the last pill");
                assert_eq!(
                    (pill.1, pill.3),
                    (pill_y, g("button-height")),
                    "{case}: {id}"
                );
                right = pill.0 + pill.2;
            }
            let first = rect(&app, &format!("FFToolbar::{}", shown[0]));
            assert_eq!(first.0, toolbar.0 + inset, "{case}: from the left");

            let line_shown = !line.is_empty() && (state == "idle" || state == "resumable");
            for text in ["Connect the rig", "Camera busy"] {
                let found = label_rects(&app, text);
                if line_shown && line == text {
                    assert_eq!(found.len(), 1, "{case}: the line shows");
                    assert!(
                        found[0].0 >= right,
                        "{case}: the line starts after the last pill"
                    );
                } else {
                    assert!(found.is_empty(), "{case}: no {text:?}");
                }
            }
            // Idle with a reason: Start capture is greyed; else enabled.
            if state == "idle" {
                let start = one(&app, "FFToolbar::start-capture-button");
                assert_eq!(
                    start.accessible_enabled(),
                    Some(line != "Connect the rig"),
                    "{case}"
                );
            }
        }
    }

    let source = fs::read_to_string(common::ui_dir().join("shell/toolbar.slint")).unwrap();
    let capture = source
        .split("// The capture transport")
        .nth(1)
        .and_then(|rest| rest.split("bottom-rule").next())
        .expect("the capture branch");
    assert!(
        capture
            .contains(r#"kind: root.capture-resumable && self.enabled ? "primary" : "default";"#)
    );
    assert!(
        capture
            .contains(r#"kind: !root.capture-resumable && self.enabled ? "primary" : "default";"#)
    );
    assert!(
        capture.contains("failure-icon: true;"),
        "Stop keeps its failure square"
    );
    for kind in ["outlined", "quiet", "secondary", "danger"] {
        assert!(
            !capture.contains(&format!("\"{kind}\"")),
            "no {kind} pill in the transport"
        );
    }
    assert_eq!(capture.matches("FFButton {").count(), ids.len());
    assert_eq!(
        capture.matches("min-width: self.preferred-width;").count(),
        ids.len() + 1,
        "every transport pill and the reason line hug their content"
    );
}

/// The jog bar is as wide in every rig state and both modes, with Stop at the
/// same place, and its mode menu holds both mode names whole in English and
/// German; during a capture only Stop is enabled.
#[test]
fn jog_bar_keeps_its_width_in_every_state() {
    use focusforge_gui::JogBarView;
    type Apply = fn(&mut JogBarView);
    let states: [(&str, Apply); 5] = [
        ("idle", |v| {
            v.idle = true;
            v.start_enabled = true;
            v.end_enabled = true;
        }),
        ("moving", |v| v.moving = true),
        ("sweeping", |v| v.sweeping = true),
        ("capturing", |v| v.sweeping = true),
        ("disconnected", |_| {}),
    ];
    for (language, coarse, fine) in [
        ("en", "Coarse 250 \u{b5}m", "Fine 5 \u{b5}m"),
        ("en", "Coarse 12500.5 \u{b5}m", "Fine 125.25 \u{b5}m"),
        ("de", "Grob 250 \u{b5}m", "Fein 5 \u{b5}m"),
    ] {
        focusforge_gui::window_language::apply(Some(language));
        let names = if language == "de" {
            ["Zur\u{fc}ck", "Vor", "Stoppen"]
        } else {
            ["Back", "Forward", "Stop"]
        };
        let mut seen: Vec<(String, f32, f32)> = Vec::new();
        for (name, apply) in states {
            for goto_mode in [false, true] {
                let case = format!("{language} {coarse} {name} goto {goto_mode}");
                let app = live_app(1440, 900);
                let mut view = JogBarView {
                    coarse_label: coarse.into(),
                    fine_label: fine.into(),
                    goto_mode,
                    ..Default::default()
                };
                apply(&mut view);
                let stop_enabled = view.moving || view.sweeping;
                let idle = view.idle;
                app.global::<Shell>().set_jog_bar(view);
                let bar = ElementQuery::from_root(&app)
                    .match_descendants()
                    .match_type_name("FFFloatingBar")
                    .find_first()
                    .expect("the bar");
                let (at, size) = (bar.absolute_position(), bar.size());
                let mode = ElementQuery::from_root(&app)
                    .match_descendants()
                    .match_id("FFJogBar::mode-field")
                    .find_first()
                    .expect("the mode menu");
                let overflow: f32 = mode
                    .testable_property_value("text-overflow")
                    .expect("the menu measures its text")
                    .parse()
                    .unwrap();
                assert_eq!(overflow, 0.0, "{case}: the mode name is cut");
                if language == "en" {
                    assert_eq!(mode.size().width, 68.0, "{case}: English mode menu");
                }
                let jog = ElementQuery::from_root(&app)
                    .match_descendants()
                    .match_type_name("FFJogBar")
                    .find_first()
                    .expect("the jog bar");
                let stop = jog
                    .query_descendants()
                    .match_accessible_label(names[2])
                    .find_first()
                    .expect("Stop");
                assert_eq!(
                    stop.accessible_enabled(),
                    Some(stop_enabled),
                    "{case}: Stop"
                );
                for label in [names[0], names[1]] {
                    let button = jog
                        .query_descendants()
                        .match_accessible_label(label)
                        .find_first()
                        .expect("a jog button");
                    assert_eq!(button.accessible_enabled(), Some(idle), "{case}: {label}");
                }
                seen.push((case, size.width, stop.absolute_position().x - at.x));
            }
        }
        let (first, width, stop_at) = seen[0].clone();
        for (case, w, s) in &seen {
            assert_eq!((*w, *s), (width, stop_at), "{case} against {first}");
        }
    }

    // The mode list holds its two names and the note under the unavailable
    // entry whole in French.
    focusforge_gui::window_language::apply(Some("fr"));
    let app = live_app(1440, 900);
    app.global::<Shell>().set_jog_bar(JogBarView {
        idle: true,
        menu_open: true,
        ..Default::default()
    });
    let list = ElementQuery::from_root(&app)
        .match_descendants()
        .match_id("FFJogBar::mode-list")
        .find_first()
        .expect("the mode list");
    let rows = list
        .query_descendants()
        .match_type_name("FFRowText")
        .find_all();
    assert!(rows.len() >= 3, "two names and the note: {}", rows.len());
    for row in rows {
        let overflow: f32 = row
            .testable_property_value("text-overflow")
            .expect("a row text measures itself")
            .parse()
            .unwrap();
        assert_eq!(overflow, 0.0, "fr: a mode list text is cut");
    }
    focusforge_gui::window_language::apply(Some("en"));
}

/// The next-run card's label column is as wide as its widest label in every
/// language, 96 px in English, and each value starts after its label.
// tier: synthetic; layer: GUI view
#[test]
fn the_run_cards_labels_end_before_their_values() {
    use focusforge_gui::{LiveSettings, RunSummaryRow, window_language};
    let g = common::geometry_px;
    for (code, label) in [
        ("en", "Frames"),
        ("de", "Tiefensch\u{e4}rfebereich"),
        ("it", "Profondit\u{e0} di campo totale"),
    ] {
        window_language::apply(Some(code));
        let app = live_app(1440, 900);
        let shell = app.global::<Shell>();
        shell.set_dock_tab("images".into());
        shell.set_live_next_run_shown(true);
        let rows = vec![RunSummaryRow {
            label: label.into(),
            value: "3 \u{d7} 1284".into(),
            tail: "".into(),
        }];
        shell.set_live_settings(LiveSettings {
            summary: std::rc::Rc::new(slint::VecModel::from(rows)).into(),
            ..Default::default()
        });
        let card = ElementQuery::from_root(&app)
            .match_descendants()
            .match_type_name("FFRunSummary")
            .find_first()
            .expect("the next-run card");
        let overflow: f32 = card
            .testable_property_value("text-overflow")
            .expect("the card measures its labels")
            .parse()
            .unwrap();
        assert_eq!(overflow, 0.0, "{code}: a label is cut");
        let (at, size) = (card.absolute_position(), card.size());
        let within = (at.x, at.y, size.width, size.height);
        let (name, value) = (
            label_rects_in(&app, label, within),
            label_rects_in(&app, "3 \u{d7} 1284", within),
        );
        assert_eq!((name.len(), value.len()), (1, 1), "{code}");
        assert!(
            name[0].0 + name[0].2 <= value[0].0,
            "{code}: the value starts after its label"
        );
        if code == "en" {
            assert_eq!(name[0].2, g("row-label-width"), "English column");
        } else {
            assert!(name[0].2 > g("row-label-width"), "{code}: the column grows");
        }
    }
    window_language::apply(Some("en"));
}

/// The rig status keeps one label column in every language and with a plan
/// error, whose long value wraps under its own label.
// tier: synthetic; layer: GUI view
#[test]
fn live_stack_rig_status_labels_and_a_plan_error_fit_in_every_language() {
    use focusforge_gui::{LiveInfo, window_language};
    let status_readouts = |app: &AppWindow| {
        let status = rect(app, "FFDock::rig-status");
        ElementQuery::from_root(app)
            .match_descendants()
            .match_type_name("FFReadout")
            .find_all()
            .into_iter()
            .filter(|e| {
                let at = e.absolute_position();
                at.y >= status.1 && at.y < status.1 + status.3
            })
            .map(|e| (e.absolute_position().y.to_bits(), e))
            .collect::<std::collections::BTreeMap<_, _>>()
            .into_values()
            .collect::<Vec<_>>()
    };
    for code in ["en", "de", "it", "qps"] {
        window_language::apply(Some(code));
        let app = live_app(1200, 760);
        let status = rect(&app, "FFDock::rig-status");
        for plan_error in ["", "Outside the travel range of the rig"] {
            app.global::<Shell>().set_live_info(LiveInfo {
                position: "\u{2212}123.456 mm".into(),
                connected: true,
                frames: "3 \u{d7} 1284".into(),
                duration: "\u{2248} 102 min 42 s".into(),
                depth_range: "\u{2212}124.456 mm".into(),
                plan_error: plan_error.into(),
                ..Default::default()
            });
            let case = format!("{code} plan error {plan_error:?}");
            let readouts = status_readouts(&app);
            assert_eq!(
                readouts.len(),
                if plan_error.is_empty() { 4 } else { 3 },
                "{case}"
            );
            if !plan_error.is_empty() {
                assert!(
                    readouts[1].size().height > readouts[2].size().height,
                    "{case}: the plan error wraps to a second line"
                );
            }
            for r in &readouts {
                let over: f32 = r
                    .testable_property_value("text-overflow")
                    .unwrap()
                    .parse()
                    .unwrap();
                assert_eq!(over, 0.0, "{case}: a readout is cut");
                let (at, size) = (r.absolute_position(), r.size());
                assert!(
                    at.y + size.height <= status.1 + status.3,
                    "{case}: inside the status block"
                );
            }
        }
    }
    window_language::apply(Some("en"));
}

/// Position, plan and depth rows sit in two columns inside the dock for the
/// longest values, a plan error takes the Frames and Duration rows' place,
/// and without a rig the position is greyed with no provenance note.
#[test]
fn live_stack_rig_status_fits_long_values_and_no_rig() {
    use focusforge_gui::LiveInfo;
    let g = common::geometry_px;
    for (width, height) in [(1440u32, 900u32), (1200, 760)] {
        let case = format!("{width}x{height}");
        let app = live_app(width, height);
        let dock = rect(&app, "FFDock::root");
        let status = rect(&app, "FFDock::rig-status");
        let label_x = status.0 + g("dock-divider-width") + g("dock-title-inset");
        let value_x = label_x + g("row-label-width");
        // The one element `text` matches in the status block, inside the dock.
        let inside = |text: &str| -> (f32, f32, f32, f32) {
            let found = label_rects_in(&app, text, status);
            assert_eq!(found.len(), 1, "{case}: {text:?} once in the status block");
            let r = found[0];
            assert!(
                r.0 + r.2 <= dock.0 + dock.2,
                "{case}: {text:?} ends inside the dock"
            );
            assert!(
                r.1 + r.3 <= status.1 + status.3,
                "{case}: {text:?} above the dock's bottom"
            );
            r
        };

        app.global::<Shell>().set_live_info(LiveInfo {
            position: "\u{2212}123.456 mm".into(),
            chip: "Counted".into(),
            connected: true,
            frames: "3 \u{d7} 1284".into(),
            duration: "\u{2248} 102 min 42 s".into(),
            depth_range: "\u{2212}124.456 mm".into(),
            plan_error: "".into(),
        });
        let mut y = f32::MIN;
        for (label, value) in [
            ("Position", "\u{2212}123.456 mm"),
            ("Frames", "3 \u{d7} 1284"),
            ("Duration", "\u{2248} 102 min 42 s"),
            ("Depth range", "\u{2212}124.456 mm"),
        ] {
            let l = inside(label);
            assert_eq!(l.0, label_x, "{case}: {label} in the label column");
            let v = inside(value);
            assert!(v.0 >= value_x, "{case}: {label} value right of the labels");
            assert!(l.1 > y, "{case}: {label} below the row before");
            y = l.1;
        }
        let note = inside("Counted");
        assert!(
            note.1 < label_rects_in(&app, "Position", status)[0].1,
            "{case}: the note sits in the heading"
        );

        app.global::<Shell>().set_live_info(LiveInfo {
            position: "\u{2212}123.456 mm".into(),
            connected: true,
            plan_error: "Outside the travel".into(),
            depth_range: "\u{2212}124.456 mm".into(),
            ..Default::default()
        });
        assert!(label_rects_in(&app, "Frames", status).is_empty(), "{case}");
        assert!(
            label_rects_in(&app, "Duration", status).is_empty(),
            "{case}"
        );
        inside("Planned run");
        assert!(inside("Outside the travel").0 >= value_x, "{case}");
        assert!(
            label_rects_in(&app, "Counted", status).is_empty(),
            "{case}: no note"
        );

        app.global::<Shell>().set_rig(focusforge_gui::RigView {
            action: "Connect".into(),
            action_enabled: true,
            ..Default::default()
        });
        app.global::<Shell>().set_live_info(LiveInfo {
            position: "\u{2014} mm".into(),
            frames: "13".into(),
            duration: "\u{2248} 13 s".into(),
            depth_range: "5.000 mm".into(),
            ..Default::default()
        });
        assert!(inside("\u{2014} mm").0 >= value_x, "{case}");
        assert!(
            label_rects_in(&app, "Counted", status).is_empty(),
            "{case}: no note"
        );
        assert!(
            !label_rects_in(&app, "Connect", rect(&app, "FFDock::rig-header")).is_empty(),
            "{case}: Connect shows"
        );
    }

    // The element tree has no tones or kinds: read them from the sources.
    let ui = common::ui_dir();
    let status = fs::read_to_string(ui.join("shell/dock/rig_status.slint")).unwrap();
    assert!(status.contains(r#"tone: Shell.live-info.connected ? "primary" : "disabled";"#));
    let readout = fs::read_to_string(ui.join("components/ff_readout.slint")).unwrap();
    assert!(readout.contains("root.tone == \"disabled\" ? Theme.text-disabled"));
    let rig = fs::read_to_string(ui.join("shell/dock/rig_header.slint")).unwrap();
    assert!(rig.contains(r#"kind: Shell.rig.connected ? "default" : "primary";"#));
}

// --- Tab and the modals and overlays above the shell -------------------------

mod keyboard_reach {
    use super::*;
    use focusforge_gui::{ExportRowView, SettingsSection};
    use slint::platform::{Key, WindowEvent};
    use std::cell::Cell;
    use std::rc::Rc;

    type Bounds = (f32, f32, f32, f32);

    /// An active window over a project of two frames, its views pushed.
    fn window(name: &str) -> common::Headless {
        let window = common::headless(common::controller_with_frames(name, 2));
        window
            .app
            .window()
            .dispatch_event(WindowEvent::WindowActiveChanged(true));
        window.pump();
        focusforge_gui::bridge::push_images_panel(&window.app, &window.controller.lock().unwrap());
        common::settle_slide();
        window
    }

    fn press(window: &common::Headless, key: Key) {
        press_key(&window.app, key);
        slint::platform::update_timers_and_animations();
    }

    fn bounds(element: &ElementHandle) -> Bounds {
        let (at, size) = (element.absolute_position(), element.size());
        (at.x, at.y, size.width, size.height)
    }

    /// Every focus ring the window draws, in one walk of the element tree.
    fn rings(app: &AppWindow) -> Vec<Bounds> {
        const IDS: [&str; 3] = [
            "FFFocusOutline::ring",
            "FFImageRow::ring",
            "FFNotificationRow::ring",
        ];
        ElementQuery::from_root(app)
            .match_predicate(|element| element.id().is_some_and(|id| IDS.contains(&id.as_str())))
            .find_all()
            .iter()
            .map(bounds)
            .collect()
    }

    fn panel_of(app: &AppWindow, modal: &str) -> Bounds {
        let panel = ElementQuery::from_root(app)
            .match_descendants()
            .match_type_name(modal)
            .find_first()
            .unwrap_or_else(|| panic!("no {modal}"))
            .query_descendants()
            .match_id("FFModalPanel::panel")
            .find_first()
            .unwrap_or_else(|| panic!("{modal} has no panel"));
        bounds(&panel)
    }

    /// Presses `key` and returns the ring it leaves, which lies inside
    /// `panel`.
    fn step(window: &common::Headless, key: Key, panel: Bounds, case: &str) -> Option<Bounds> {
        press(window, key);
        let shown = rings(&window.app);
        for ring in &shown {
            assert!(
                is_inside(*ring, panel),
                "{case}: ring {ring:?} outside the panel {panel:?}"
            );
        }
        shown.first().copied()
    }

    /// What a key behind the dimmed background would change.
    fn outside(window: &common::Headless) -> (String, String, Option<PathBuf>) {
        let shell = window.app.global::<Shell>();
        (
            shell.get_dock_tab().into(),
            shell.get_mode().into(),
            window.controller.lock().unwrap().selected_frame_path(),
        )
    }

    /// Tab from the canvas reaches the dock and the icon bar.
    fn assert_no_trap(window: &common::Headless, case: &str) {
        common::settle_slide();
        for region in ["AppWindow::dock", "AppWindow::icon-bar"] {
            let area = rect(&window.app, region);
            let reached = (0..80).any(|_| {
                press(window, Key::Tab);
                rings(&window.app).iter().any(|ring| is_inside(*ring, area))
            });
            assert!(reached, "{case}: Tab never reached {region}");
        }
    }

    fn open_settings(window: &common::Headless, section: SettingsSection) {
        let shell = window.app.global::<Shell>();
        shell.invoke_settings_open_requested();
        shell.invoke_settings_section_selected(section.slug().into());
        window.pump();
        common::settle_slide();
        assert!(shell.get_settings_open());
    }

    fn settings_cycles_inside(window: &common::Headless, section: SettingsSection) {
        let case = section.slug();
        let app = &window.app;
        let shell = app.global::<Shell>();
        open_settings(window, section);
        let panel = panel_of(app, "FFSettingsModal");
        let first_entry = nav_rail_entries(app).remove(0);
        let on_first = || {
            first_entry
                .query_descendants()
                .match_id("FFFocusOutline::ring")
                .find_first()
                .is_some()
        };

        // Forwards: the stops repeat, with nothing between last and first.
        let seen: Vec<(Option<Bounds>, bool)> = (0..60)
            .map(|_| (step(window, Key::Tab, panel, case), on_first()))
            .collect();
        let starts: Vec<usize> = (0..seen.len()).filter(|&at| seen[at].1).collect();
        assert!(
            starts.len() >= 2,
            "{case}: Tab never came round: {starts:?}"
        );
        let cycle: Vec<Option<Bounds>> = seen[starts[0]..starts[1]]
            .iter()
            .map(|(ring, _)| *ring)
            .collect();
        for (at, (ring, _)) in seen.iter().enumerate().skip(starts[0]) {
            assert_eq!(*ring, cycle[(at - starts[0]) % cycle.len()], "{case}: {at}");
        }

        // Backwards from the first: one stop without a ring, then the cycle
        // reversed.
        for _ in 0..60 {
            if on_first() {
                break;
            }
            press(window, Key::Tab);
        }
        assert!(on_first(), "{case}");
        let period = cycle.len() + 1;
        for at in 0..60 {
            let expected = match at % period {
                0 => None,
                back => cycle[cycle.len() - back],
            };
            let ring = step(window, Key::Backtab, panel, case);
            assert_eq!(ring, expected, "{case}: Shift+Tab {}", at + 1);
        }

        // The end stop: Tab goes on to the first, Escape closes Settings.
        for _ in 0..60 {
            if on_first() {
                break;
            }
            press(window, Key::Tab);
        }
        assert_eq!(step(window, Key::Backtab, panel, case), None, "{case}");
        press(window, Key::Tab);
        assert!(on_first(), "{case}: Tab from the end stop");
        press(window, Key::Backtab);
        press(window, Key::Escape);
        assert!(
            !shell.get_settings_open(),
            "{case}: Escape from the end stop"
        );

        let before = outside(window);
        for walk in [Key::Tab, Key::Backtab] {
            open_settings(window, section);
            for at in 0..60 {
                step(window, walk, panel, case);
                press(window, [Key::Return, Key::Space][at % 2]);
                assert!(shell.get_settings_open(), "{case}: {at}");
                assert_eq!(outside(window), before, "{case}: {at}");
            }
            shell.invoke_settings_close_requested();
            window.pump();
            common::settle_slide();
        }
    }

    /// Tab and Shift+Tab under the dialog `modal` ring only its own controls,
    /// and Return and Space on a stop without a ring change nothing.
    fn dialog_holds(window: &common::Headless, open: &dyn Fn() -> bool, modal: &str, case: &str) {
        let before = outside(window);
        let panel = panel_of(&window.app, modal);
        for walk in [Key::Tab, Key::Backtab] {
            let mut ringed = 0;
            for at in 0..60 {
                if step(window, walk, panel, case).is_some() {
                    ringed += 1;
                } else {
                    press(window, Key::Return);
                    press(window, Key::Space);
                }
                assert!(open(), "{case}: {at}");
                assert_eq!(outside(window), before, "{case}: {at}");
            }
            assert!(ringed > 0, "{case}: {walk:?} never reached a control");
        }
    }

    /// Opens the export dialog on a format with a slider, then clicks it.
    fn click_export_slider(window: &common::Headless) {
        let slider = ElementQuery::from_root(&window.app)
            .match_descendants()
            .match_type_name("FFExportDialog")
            .find_first()
            .expect("the export dialog")
            .query_descendants()
            .match_id("FFSlider::drag-area")
            .find_first()
            .expect("the quality slider");
        window.click_unpushed(&slider);
    }

    // tier: mantis-64; layer: GUI view
    #[test]
    fn tab_stays_inside_an_open_modal() {
        let window = window("tab_modal");
        let app = &window.app;
        let shell = app.global::<Shell>();
        let confirmed = Rc::new(Cell::new(0));
        let count = || {
            let confirmed = confirmed.clone();
            move || confirmed.set(confirmed.get() + 1)
        };
        shell.on_checkpoint_delete_confirmed(count());
        shell.on_refusal_confirmed(count());
        shell.on_export_confirmed(count());
        shell.on_export_quality_changed(|_| {});
        let weak = app.as_weak();
        shell.on_checkpoint_delete_cancelled(move || {
            weak.unwrap()
                .global::<Shell>()
                .set_checkpoint_delete_open(false)
        });
        let weak = app.as_weak();
        shell.on_refusal_dismissed(move || weak.unwrap().global::<Shell>().set_refusal_open(false));
        let weak = app.as_weak();
        shell.on_export_cancelled(move || weak.unwrap().global::<Shell>().set_export_open(false));
        let weak = app.as_weak();
        shell.on_folder_change_cancelled(move |_| {
            weak.unwrap()
                .global::<Shell>()
                .set_folder_change_row("".into())
        });

        for section in SettingsSection::ALL {
            settings_cycles_inside(&window, section);
        }
        assert_no_trap(&window, "after Settings");

        // Dialogs: Tab goes into them.
        shell.set_checkpoint_delete_open(true);
        slint::platform::update_timers_and_animations();
        dialog_holds(
            &window,
            &|| shell.get_checkpoint_delete_open(),
            "FFCheckpointDelete",
            "checkpoint delete",
        );
        press(&window, Key::Escape);
        assert!(!shell.get_checkpoint_delete_open());
        assert_no_trap(&window, "after the delete question");

        let empty = common::tree("tab_modal_empty");
        assert!(matches!(
            common::open_and_settle(&mut window.controller.lock().unwrap(), &[empty]),
            focusforge_gui::OpenOutcome::Refused(_)
        ));
        shell.set_refusal_open(true);
        slint::platform::update_timers_and_animations();
        dialog_holds(
            &window,
            &|| shell.get_refusal_open(),
            "FFRefusalDialog",
            "refusal",
        );
        press(&window, Key::Escape);
        assert!(!shell.get_refusal_open());
        assert_no_trap(&window, "after the refusal");

        // A question over Settings, then back into Settings.
        open_settings(&window, SettingsSection::Storage);
        shell.set_folder_change_row("working".into());
        common::settle_slide();
        dialog_holds(
            &window,
            &|| shell.get_folder_change_row() == "working",
            "FFWorkingFolderChange",
            "working folder question",
        );
        press(&window, Key::Escape);
        assert_eq!(shell.get_folder_change_row(), "");
        assert!(shell.get_settings_open(), "Settings stays underneath");
        common::settle_slide();
        let panel = panel_of(app, "FFSettingsModal");
        let ringed = (0..60)
            .filter(|_| step(&window, Key::Tab, panel, "back in Settings").is_some())
            .count();
        assert!(ringed > 0, "focus is back in Settings");
        press(&window, Key::Escape);
        assert!(!shell.get_settings_open());
        common::settle_slide();

        // The export dialog: the slider, then Cancel, Export and the close
        // control.
        shell.set_export_format_segments(string_model(&["TIFF", "PNG", "JPEG"]));
        shell.set_export_format_selected("JPEG".into());
        let row = |id: &str, choices: &[&str]| ExportRowView {
            id: id.into(),
            choices: string_model(choices),
            choice_ids: string_model(choices),
            ..Default::default()
        };
        shell.set_export_rows(
            Rc::new(slint::VecModel::from(vec![
                row("quality", &[]),
                row("chroma", &["4:4:4", "4:2:0"]),
            ]))
            .into(),
        );
        shell.set_export_slider_group(true);
        let open_export = || {
            shell.set_export_stage("ready".into());
            shell.set_export_open(true);
            common::settle_slide();
        };

        open_export();
        dialog_holds(
            &window,
            &|| shell.get_export_open(),
            "FFExportDialog",
            "export, unclicked",
        );
        press(&window, Key::Escape);
        assert!(!shell.get_export_open(), "Escape from a footer button");

        open_export();
        click_export_slider(&window);
        let panel = panel_of(app, "FFExportDialog");
        let before = outside(&window);
        for at in 0..60 {
            let ring = step(&window, Key::Tab, panel, "export");
            assert!(ring.is_some(), "export: Tab {at} left the controls");
        }
        // Four stops and the end stop, which draws no ring.
        let ringless = (0..60)
            .filter(|_| step(&window, Key::Backtab, panel, "export").is_none())
            .count();
        assert_eq!(ringless, 12);
        assert_eq!(outside(&window), before);
        assert_eq!(confirmed.get(), 0, "no key confirmed a modal");
        press(&window, Key::Escape);
        assert!(!shell.get_export_open(), "Escape from inside the panel");
        assert_no_trap(&window, "after the export dialog");

        // The focused slider goes: the footer and the close control stay in
        // the walk.
        open_export();
        click_export_slider(&window);
        shell.set_export_stage("writing".into());
        common::settle_slide();
        let panel = panel_of(app, "FFExportDialog");
        for walk in [Key::Tab, Key::Backtab] {
            let ringed = (0..10)
                .filter(|_| step(&window, walk, panel, "export, writing").is_some())
                .count();
            assert!(ringed > 0, "export, writing: {walk:?}");
        }
        shell.set_export_stage("ready".into());
        common::settle_slide();
        assert!(
            step(&window, Key::Tab, panel, "export, ready again").is_some(),
            "the focus stayed in the panel"
        );
    }

    /// Presses Tab 60 times under the open overlay `overlay` and returns what
    /// it covers and Tab still reaches: rings inside `covered` that are not
    /// the overlay's own, and the canvas. With `unchanged`, presses Return and
    /// Space after each stop without a ring and runs it. Also tells whether the
    /// icon bar was reached.
    fn covered_stops(
        app: &AppWindow,
        overlay: &str,
        covered: Bounds,
        press: &dyn Fn(Key),
        unchanged: Option<&dyn Fn()>,
    ) -> (Vec<String>, bool) {
        let shell = app.global::<Shell>();
        let canvas = Rc::new(Cell::new(0));
        shell.on_canvas_focus_changed({
            let canvas = canvas.clone();
            move || canvas.set(canvas.get() + 1)
        });
        // The first press may take the focus off the canvas.
        press(Key::Tab);
        canvas.set(0);
        let icon_bar = rect(app, "AppWindow::icon-bar");
        let mut leaks = Vec::new();
        let mut reached_icon_bar = false;
        for _ in 0..60 {
            press(Key::Tab);
            let shown = rings(app);
            let own: Vec<Bounds> = ElementQuery::from_root(app)
                .match_descendants()
                .match_type_name(overlay)
                .find_first()
                .unwrap_or_else(|| panic!("no {overlay}"))
                .query_descendants()
                .match_id("FFFocusOutline::ring")
                .find_all()
                .iter()
                .map(bounds)
                .collect();
            for ring in &shown {
                reached_icon_bar |= is_inside(*ring, icon_bar);
                let leak = format!("ring {ring:?}");
                if is_inside(*ring, covered) && !own.contains(ring) && !leaks.contains(&leak) {
                    leaks.push(leak);
                }
            }
            if let Some(unchanged) = unchanged
                && shown.is_empty()
            {
                press(Key::Return);
                press(Key::Space);
                unchanged();
            }
        }
        if canvas.get() > 0 {
            leaks.push("the canvas".to_string());
        }
        (leaks, reached_icon_bar)
    }

    // tier: mantis-64; layer: GUI view
    #[test]
    fn tab_skips_controls_under_an_open_overlay() {
        let mut leaks: Vec<(&str, Vec<String>)> = Vec::new();

        // Projects, Step calculator, Analytics over one stacking window.
        let mut controller = common::controller_with_frames("tab_overlay", 2);
        controller.set_align_algorithm("pyramidal-ecc");
        let window = common::headless(controller);
        let app = &window.app;
        let shell = app.global::<Shell>();
        app.window()
            .dispatch_event(WindowEvent::WindowActiveChanged(true));
        window.pump();
        shell.invoke_dock_tab_selected("settings".into());
        focusforge_gui::bridge::push_settings_panel(app, &window.controller.lock().unwrap());
        common::settle_slide();
        let dispatch = |key: Key| {
            press(&window, key);
            window.pump();
            // The strength slider is a Tab stop only while an overlay is on.
            shell.set_overlay_available(true);
            shell.set_overlay_on(true);
            common::settle_slide();
        };
        let before = outside(&window);

        type Toggle<'a> = &'a dyn Fn();
        type IsOpen<'a> = &'a dyn Fn() -> bool;
        let overlays: [(&str, &str, Toggle, IsOpen); 3] = [
            (
                "Projects",
                "FFProjectsOverlay",
                &|| shell.invoke_projects_overlay_toggled(),
                &|| shell.get_projects_overlay_open(),
            ),
            (
                "Step calculator",
                "FFCalculatorOverlay",
                &|| shell.invoke_calculator_toggled(),
                &|| shell.get_calculator_open(),
            ),
            (
                "Analytics",
                "FFAnalyticsOverlay",
                &|| shell.invoke_analytics_toggled(),
                &|| shell.get_analytics_open(),
            ),
        ];
        for (name, overlay, toggle, is_open) in overlays {
            let open = || {
                toggle();
                window.pump();
                common::settle_slide();
                assert!(is_open(), "{name} opens");
            };
            open();
            dispatch(Key::Escape);
            assert!(!is_open(), "{name}: Escape right after opening");

            open();
            let covered = if name == "Projects" {
                rect(app, "AppWindow::projects-overlay")
            } else {
                rect(app, "AppWindow::canvas-ground")
            };
            let (found, reached_icon_bar) = covered_stops(
                app,
                overlay,
                covered,
                &dispatch,
                Some(&|| {
                    assert!(is_open(), "{name} stays open");
                    assert_eq!(outside(&window), before, "{name}");
                }),
            );
            assert!(reached_icon_bar, "{name}: the icon bar stays reachable");
            leaks.push((name, found));
            dispatch(Key::Escape);
            if is_open() {
                toggle();
                window.pump();
                common::settle_slide();
                leaks.push((name, vec!["Escape after the Tabs".to_string()]));
            }
        }

        // Rig settings, on the Live stack tab.
        let config = common::tree("tab_overlay_rig");
        let bench = focusforge_capture::profile::Profile {
            backend: "nonesuch".to_string(),
            backend_settings: Default::default(),
            trigger: None,
            frames: None,
            mechanics: Default::default(),
        };
        focusforge_capture::profile::save(&config.join("capture-profiles"), "bench", &bench)
            .expect("the profile saves");
        let live = common::headless(AppController::with_capture_config_dir(Some(config)));
        live.controller.lock().unwrap().take_live_stack();
        live.pump();
        live.app
            .window()
            .dispatch_event(WindowEvent::WindowActiveChanged(true));
        let shell = live.app.global::<Shell>();
        let open = || {
            let mut controller = live.controller.lock().unwrap();
            controller.select_rig_profile("bench").unwrap();
            controller.open_rig_settings();
            drop(controller);
            live.pump();
            common::settle_slide();
            assert!(shell.get_rig_editor().open, "Rig settings opens");
        };
        let dispatch = |key: Key| {
            press(&live, key);
            live.pump();
            common::settle_slide();
        };
        open();
        dispatch(Key::Escape);
        assert!(!shell.get_rig_editor().open, "Rig settings: Escape");
        open();
        let covered = rect(&live.app, "AppWindow::canvas-ground");
        let (found, _) = covered_stops(
            &live.app,
            "FFRigOverlay",
            covered,
            &dispatch,
            Some(&|| assert!(shell.get_rig_editor().open, "Rig settings stays open")),
        );
        leaks.push(("Rig settings", found));

        // The function search, in the editor.
        let rig = bar_rig(
            common::searchable_editor_controller("tab_overlay_search"),
            1440,
        );
        let shell = rig.app.global::<Shell>();
        rig.app.global::<Shell>().set_project_loaded(true);
        open_search(&rig);
        common::settle_slide();
        assert!(shell.get_function_search_open());
        tap(&rig, Key::Escape);
        assert!(!shell.get_function_search_open(), "function search: Escape");
        open_search(&rig);
        common::settle_slide();
        let covered = rect(&rig.app, "AppWindow::canvas-ground");
        let dispatch = |key: Key| tap(&rig, key);
        // Its query takes Return and Space, so none are pressed here.
        let (found, _) = covered_stops(&rig.app, "FFFunctionSearch", covered, &dispatch, None);
        leaks.push(("function search", found));

        leaks.retain(|(_, found)| !found.is_empty());
        assert!(leaks.is_empty(), "Tab reaches: {leaks:#?}");
    }
}

/// One pinch event at `position`, after the pointer move macOS reports with
/// each.
fn pinch_event(
    window: &slint::Window,
    position: slint::LogicalPosition,
    delta: f32,
    phase: i_slint_core::input::TouchPhase,
) {
    use slint::platform::WindowEvent;
    window.dispatch_event(WindowEvent::PointerMoved { position });
    window.dispatch_event(WindowEvent::internal(
        i_slint_core::input::BackendMouseEvent::PinchGesture {
            position: i_slint_core::lengths::LogicalPoint::new(position.x, position.y),
            delta,
            phase,
        },
    ));
    slint::platform::update_timers_and_animations();
}

/// A whole pinch of two updates by `delta` each, ended or cancelled by `end`.
fn pinch(
    window: &slint::Window,
    position: slint::LogicalPosition,
    delta: f32,
    end: i_slint_core::input::TouchPhase,
) {
    use i_slint_core::input::TouchPhase;
    pinch_event(window, position, 0.0, TouchPhase::Started);
    for _ in 0..2 {
        pinch_event(window, position, delta, TouchPhase::Moved);
    }
    pinch_event(window, position, 0.0, end);
}

/// The zoom readout as a percentage.
fn zoom_percent(rig: &BarRig) -> f64 {
    let readout = rig.controller.lock().unwrap().zoom_readout();
    readout
        .trim_end_matches('%')
        .parse()
        .expect("the readout is a percentage")
}

/// A pinch zooms from either pane of the editor canvas and from a comparison
/// window holding either pane, by the gesture's cumulative factor, and the
/// pane stays hovered through it.
#[test]
fn pinch_zooms_the_canvas_and_the_comparison_windows() {
    use i_slint_core::input::TouchPhase;
    let (rig, right) = canvas_rig(common::editor_controller("pinch_views"), 1440);
    let (x, y, w, h) = rect(&rig.app, "FFCanvas::pane-left");
    let left = slint::LogicalPosition::new(x + w * 0.5, y + h * 0.5);

    // Out from the fit, then back in by less than the way out.
    let check = |window: &slint::Window,
                 position: slint::LogicalPosition,
                 hovered: &dyn Fn() -> bool,
                 label: &str| {
        rig.controller.lock().unwrap().fit();
        let fitted = zoom_percent(&rig);
        let close = |expected: f64, step: &str| {
            let now = zoom_percent(&rig);
            assert!(
                (now - expected).abs() < 0.2,
                "{label}, {step}: {now}% instead of {expected}%"
            );
        };
        pinch_event(window, position, 0.0, TouchPhase::Started);
        assert!(hovered(), "{label}: hovered at the start");
        for factor in [0.9, 0.81] {
            pinch_event(window, position, -0.1, TouchPhase::Moved);
            assert!(hovered(), "{label}: hovered during the pinch");
            close(fitted * factor, "pinching out");
        }
        pinch_event(window, position, 0.0, TouchPhase::Ended);
        assert!(hovered(), "{label}: hovered after the end");
        close(fitted * 0.81, "the end");

        pinch(window, position, 0.05, TouchPhase::Cancelled);
        assert!(hovered(), "{label}: hovered after a cancel");
        close(fitted * 0.81 * 1.1025, "a second pinch, cancelled");
    };

    for (label, position) in [("frame pane", left), ("composite pane", right)] {
        let cursor = || {
            let shell = rig.app.global::<Shell>();
            rig.app.get_canvas_pane_hovered() && shell.get_cursor_visible()
        };
        check(rig.app.window(), position, &cursor, label);
    }

    for label in ["detached composite", "detached frame"] {
        let shell = rig.app.global::<Shell>();
        if label == "detached composite" {
            shell.invoke_composite_undock_requested();
        } else {
            shell.invoke_frame_undock_requested();
        }
        slint::platform::update_timers_and_animations();
        let detached = focusforge_gui::bridge::comparison_window().expect("the pane is detached");
        detached
            .window()
            .set_size(slint::PhysicalSize::new(820, 600));
        slint::platform::update_timers_and_animations();
        let position = slint::LogicalPosition::new(
            detached.get_pane_x() + detached.get_pane_width() * 0.5,
            detached.get_pane_y() + detached.get_pane_height() * 0.5,
        );
        check(
            detached.window(),
            position,
            &|| detached.get_pane_hovered(),
            label,
        );
        // A pinch over the pane's own control leaves no hover behind it.
        let button = ElementQuery::from_root(&*detached)
            .match_id("FFPane::pane-undock")
            .find_first()
            .expect("the pane draws its dock-back control");
        let (at, size) = (button.absolute_position(), button.size());
        pinch(
            detached.window(),
            slint::LogicalPosition::new(at.x + size.width * 0.5, at.y + size.height * 0.5),
            -0.05,
            TouchPhase::Ended,
        );
        detached
            .window()
            .dispatch_event(slint::platform::WindowEvent::PointerMoved {
                position: slint::LogicalPosition::new(100.0, 5.0),
            });
        slint::platform::update_timers_and_animations();
        assert!(
            !detached.get_pane_hovered(),
            "{label}: hovered off the pane"
        );
        detached.invoke_dock_requested();
        slint::platform::update_timers_and_animations();
    }
}

/// A pinch over the `Images` list or a cover over the canvas, and a rotation
/// over the image, leave the view as it is.
#[test]
fn pinch_off_the_image_and_rotation_change_nothing() {
    use i_slint_core::input::{BackendMouseEvent, TouchPhase};
    use slint::platform::{Key, WindowEvent};
    let (rig, right) = canvas_rig(common::searchable_editor_controller("pinch_covers"), 1440);
    let shell = rig.app.global::<Shell>();
    let window = rig.app.window();
    let zooms = |label: &str| {
        rig.controller.lock().unwrap().fit();
        let fitted = zoom_percent(&rig);
        pinch(window, right, -0.1, TouchPhase::Ended);
        assert!(zoom_percent(&rig) < fitted, "{label}: the image pinches");
    };
    let unchanged = |position: slint::LogicalPosition, label: &str| {
        let before = zoom_percent(&rig);
        for delta in [-0.1, 0.1] {
            pinch(window, position, delta, TouchPhase::Ended);
            assert_eq!(zoom_percent(&rig), before, "{label}");
            assert!(!rig.app.get_canvas_pane_hovered(), "{label}: hovered");
        }
    };

    zooms("before any cover");

    let (x, y, w, h) = rect(&rig.app, "FFImagesPanel::list");
    let list = slint::LogicalPosition::new(x + w * 0.5, y + h * 0.5);
    unchanged(list, "over the Images list");

    zooms("after the list");
    shell.set_calculator_open(true);
    common::settle_slide();
    assert!(!rig.controller.lock().unwrap().canvas_blocked());
    unchanged(right, "over the calculator");
    shell.set_calculator_open(false);
    common::settle_slide();

    zooms("after the calculator");
    open_search(&rig);
    common::settle_slide();
    assert!(!rig.controller.lock().unwrap().canvas_blocked());
    unchanged(right, "over the function search");
    tap(&rig, Key::Escape);
    common::settle_slide();

    zooms("after the function search");
    let before = zoom_percent(&rig);
    for phase in [TouchPhase::Started, TouchPhase::Moved, TouchPhase::Ended] {
        window.dispatch_event(WindowEvent::PointerMoved { position: right });
        window.dispatch_event(WindowEvent::internal(BackendMouseEvent::RotationGesture {
            position: i_slint_core::lengths::LogicalPoint::new(right.x, right.y),
            delta: 30.0,
            phase,
        }));
        slint::platform::update_timers_and_animations();
    }
    assert_eq!(zoom_percent(&rig), before, "a rotation");
}

/// One trackpad gesture event over `target`'s window: the position
/// in the window's physical pixels, the gesture's cumulative factor and how
/// far the fingers' centre moved, in logical pixels.
fn trackpad_event(
    rig: &BarRig,
    target: focusforge_gui::WindowTarget,
    window: &slint::Window,
    position: slint::LogicalPosition,
    kind: focusforge_gui::input_map::PointerKind,
    scale: f32,
    moved: (f32, f32),
) {
    let factor = window.scale_factor();
    let pinch = focusforge_gui::input_map::Pinch {
        window: 0,
        kind,
        scale,
        x: position.x * factor,
        y: position.y * factor,
        dx: moved.0,
        dy: moved.1,
    };
    focusforge_gui::bridge::trackpad_pinched(&rig.app, target, pinch);
    slint::platform::update_timers_and_animations();
}

/// Sets `window` to `width` by `height` logical px at `factor` device px each.
fn set_scaled_size(window: &slint::Window, factor: f32, width: f32, height: f32) {
    window.dispatch_event(slint::platform::WindowEvent::ScaleFactorChanged {
        scale_factor: factor,
    });
    window.set_size(slint::LogicalSize::new(width, height));
    slint::platform::update_timers_and_animations();
}

/// An editor over two synthetic frames larger than a pane, so a zoomed view
/// overflows it on both axes and the centre clamp leaves the anchor alone.
fn large_editor_controller(name: &str) -> AppController {
    let root = common::tree(&format!("{name}_frames"));
    for frame in ["00.tif", "01.tif"] {
        common::write_rgba8_frame(&root.join(frame), 600, 800);
    }
    let mut controller = common::scratch_controller(name);
    common::open_and_settle(&mut controller, std::slice::from_ref(&root));
    controller.set_align_algorithm("dummy-align");
    assert!(controller.start_fuse());
    common::settle_all(&mut controller);
    assert!(controller.set_mode(focusforge_gui::ShellMode::Editor));
    controller
}

/// The source point the frame pane, or the composite pane, draws `local` from
/// its top left corner.
fn source_point(rig: &BarRig, composite: bool, local: (f32, f32)) -> (f32, f32) {
    let controller = rig.controller.lock().unwrap();
    let draw = if composite {
        controller.plane_draw()
    } else {
        controller.frame_draw()
    }
    .expect("the pane draws");
    let scale = draw.dst.2 / draw.src.2 as f32;
    (
        (local.0 - draw.dst.0) / scale + draw.src.0 as f32,
        (local.1 - draw.dst.1) / scale + draw.src.1 as f32,
    )
}

/// Runs `check` on every view that takes a pinch, at `factor` device px per
/// logical px: both panes of the editor canvas, then a comparison window
/// holding either. `check` gets the window, the pane's top left corner and size
/// in it, and whether the pane shows the composite.
fn each_pinch_view(
    rig: &BarRig,
    factor: f32,
    check: impl Fn(focusforge_gui::WindowTarget, &slint::Window, (f32, f32), (f32, f32), bool),
) {
    use focusforge_gui::WindowTarget;

    set_scaled_size(rig.app.window(), factor, 1440.0, 900.0);
    rig.app.global::<Shell>().invoke_canvas_resized();
    for (pane, composite) in [
        ("FFCanvas::pane-left", false),
        ("FFCanvas::pane-right", true),
    ] {
        let (x, y, w, h) = rect(&rig.app, pane);
        check(
            WindowTarget::Main,
            rig.app.window(),
            (x, y),
            (w, h),
            composite,
        );
    }

    for composite in [true, false] {
        let shell = rig.app.global::<Shell>();
        if composite {
            shell.invoke_composite_undock_requested();
        } else {
            shell.invoke_frame_undock_requested();
        }
        slint::platform::update_timers_and_animations();
        let detached = focusforge_gui::bridge::comparison_window().expect("the pane is detached");
        set_scaled_size(detached.window(), factor, 820.0, 600.0);
        check(
            WindowTarget::Comparison,
            detached.window(),
            (detached.get_pane_x(), detached.get_pane_y()),
            (detached.get_pane_width(), detached.get_pane_height()),
            composite,
        );
        detached.invoke_dock_requested();
        slint::platform::update_timers_and_animations();
    }
}

/// A trackpad pinch zooms the shared view by its factor about
/// the source point under the pointer and moves that point by the summed
/// movement of the fingers' centre, from the editor canvas over either pane
/// and from a comparison window holding either pane, at any scale factor.
#[test]
fn trackpad_pinch_zooms_and_pans_about_the_pointer() {
    use focusforge_gui::input_map::PointerKind::{Down, Move, Up};
    use slint::platform::WindowEvent;

    for factor in [1.0f32, 1.5] {
        let (rig, _) = canvas_rig(large_editor_controller("trackpad_pinch_views"), 1440);

        each_pinch_view(&rig, factor, |target, window, origin, size, composite| {
            let label = format!("{target:?}, composite {composite}, scale factor {factor}");
            let local = (size.0 * 0.4, size.1 * 0.45);
            let position = slint::LogicalPosition::new(origin.0 + local.0, origin.1 + local.1);
            zoom_past_the_pane(&mut rig.controller.lock().unwrap());
            // The source point drawn `shift` away from the pointer.
            let under_pointer = |shift: (f32, f32)| {
                source_point(&rig, composite, (local.0 + shift.0, local.1 + shift.1))
            };
            window.dispatch_event(WindowEvent::PointerMoved { position });
            slint::platform::update_timers_and_animations();
            let (start, held) = (zoom_percent(&rig), under_pointer((0.0, 0.0)));
            trackpad_event(&rig, target, window, position, Down, 1.0, (0.0, 0.0));
            let mut sum = (0.0, 0.0);
            for (kind, scale, moved) in [
                (Move, 1.2, (12.0, -8.0)),
                (Move, 1.5, (-30.0, 5.0)),
                (Move, 0.9, (0.0, 0.0)),
                // The fingers move without spreading.
                (Move, 0.9, (9.0, 14.0)),
                (Up, 0.9, (0.0, 0.0)),
            ] {
                trackpad_event(&rig, target, window, position, kind, scale, moved);
                sum = (sum.0 + moved.0, sum.1 + moved.1);
                let (now, point) = (zoom_percent(&rig), under_pointer(sum));
                let expected = start * f64::from(scale);
                assert!(
                    (now - expected).abs() < expected * 1e-2,
                    "{label}: {now}% instead of {expected}%"
                );
                assert!(
                    (point.0 - held.0).abs() < 0.05 && (point.1 - held.1).abs() < 0.05,
                    "{label}: {sum:?} from the pointer is {point:?} instead of {held:?}"
                );
            }
        });
    }
}

/// A touchpad swipe pans, and turning into a pinch it zooms about the source
/// point under the pointer however far it swiped, from the editor canvas and
/// from a comparison window, at any scale factor.
#[test]
fn touchpad_swipe_then_pinch_zooms_about_the_pointer() {
    use focusforge_gui::win_touchpad::{Gestures, IDENTITY, Status};
    use slint::platform::WindowEvent;

    for factor in [1.0f32, 1.5] {
        let (rig, _) = canvas_rig(large_editor_controller("touchpad_swipe_pinch"), 1440);
        each_pinch_view(&rig, factor, |target, window, origin, size, composite| {
            let local = (size.0 * 0.4, size.1 * 0.45);
            let position = slint::LogicalPosition::new(origin.0 + local.0, origin.1 + local.1);
            // Physical px, as the viewport reports them.
            for (x, y) in [(12.0, -6.0), (150.0, -90.0)] {
                let label = format!(
                    "{target:?}, composite {composite}, scale factor {factor}, swipe {x} {y}"
                );
                zoom_past_the_pane(&mut rig.controller.lock().unwrap());
                window.dispatch_event(WindowEvent::PointerMoved { position });
                slint::platform::update_timers_and_animations();
                let mut gestures = Gestures::new(0);
                let deliver = |gestures: &mut Gestures| {
                    for pinch in gestures.take((position.x * factor, position.y * factor), factor) {
                        focusforge_gui::bridge::trackpad_pinched(&rig.app, target, pinch);
                    }
                    slint::platform::update_timers_and_animations();
                };
                let under_pointer = || source_point(&rig, composite, local);
                let close = |point: (f32, f32), expected: (f32, f32), step: &str| {
                    assert!(
                        (point.0 - expected.0).abs() < 0.05 && (point.1 - expected.1).abs() < 0.05,
                        "{label}, {step}: {point:?} under the pointer instead of {expected:?}"
                    );
                };

                let before = under_pointer();
                assert!(!gestures.status(Status::Running, IDENTITY));
                gestures.transform([1.0, 0.0, 0.0, 1.0, x, y]);
                deliver(&mut gestures);
                close(
                    source_point(
                        &rig,
                        composite,
                        (local.0 + x / factor, local.1 + y / factor),
                    ),
                    before,
                    "the swipe",
                );

                let (start, held) = (zoom_percent(&rig), under_pointer());
                for scale in [1.25f32, 1.5] {
                    gestures.transform([scale, 0.0, 0.0, scale, x - 40.0, y - 60.0]);
                    deliver(&mut gestures);
                    let (now, expected) = (zoom_percent(&rig), start * f64::from(scale));
                    assert!(
                        (now - expected).abs() < expected * 1e-2,
                        "{label}: {now}% instead of {expected}%"
                    );
                    close(under_pointer(), held, "the pinch");
                }
                assert!(gestures.status(Status::Ready, [1.5, 0.0, 0.0, 1.5, x, y]));
                deliver(&mut gestures);
            }
        });
    }
}

/// A pinch that starts over the `Images` list or the open calculator neither
/// zooms nor pans, also when its updates come with the pointer back on the
/// image.
#[test]
fn trackpad_pinch_off_the_image_changes_nothing() {
    use focusforge_gui::WindowTarget::Main;
    use focusforge_gui::input_map::PointerKind::{Down, Move, Up};
    use slint::platform::WindowEvent;

    let (rig, right) = canvas_rig(large_editor_controller("trackpad_pinch_covers"), 1440);
    let window = rig.app.window();
    let move_to = |position| {
        window.dispatch_event(WindowEvent::PointerMoved { position });
        slint::platform::update_timers_and_animations();
    };
    let pinch_from = |start: slint::LogicalPosition| {
        move_to(start);
        trackpad_event(&rig, Main, window, start, Down, 1.0, (0.0, 0.0));
        trackpad_event(&rig, Main, window, start, Move, 0.8, (20.0, 10.0));
        move_to(right);
        trackpad_event(&rig, Main, window, right, Move, 0.6, (20.0, 10.0));
        trackpad_event(&rig, Main, window, right, Up, 0.6, (0.0, 0.0));
    };
    let zooms = |label: &str| {
        rig.controller.lock().unwrap().fit();
        let fitted = zoom_percent(&rig);
        pinch_from(right);
        assert!(zoom_percent(&rig) < fitted, "{label}: the image pinches");
    };
    let view = || {
        let draw = rig.controller.lock().unwrap().frame_draw();
        (zoom_percent(&rig), draw)
    };
    let unchanged = |position, label: &str| {
        // Zoomed past the pane, so a pan would show.
        zoom_past_the_pane(&mut rig.controller.lock().unwrap());
        let before = view();
        pinch_from(position);
        assert_eq!(view(), before, "{label}");
    };

    zooms("before any cover");
    let (x, y, w, h) = rect(&rig.app, "FFImagesPanel::list");
    let list = slint::LogicalPosition::new(x + w * 0.5, y + h * 0.5);
    unchanged(list, "over the Images list");

    // A window closed mid-pinch takes the gesture's end with it.
    zooms("after the list");
    move_to(right);
    trackpad_event(&rig, Main, window, right, Down, 1.0, (0.0, 0.0));
    unchanged(list, "after a gesture that lost its end");

    zooms("after the lost end");
    rig.app.global::<Shell>().set_calculator_open(true);
    common::settle_slide();
    unchanged(right, "over the calculator");
}

/// With the gestures off, no pinch changes a view, from Slint or from the
/// window system.
// tier: synthetic; layer: GUI view
#[test]
fn trackpad_off_pinch_changes_nothing_in_any_view() {
    use focusforge_gui::input_map::PointerKind::{Down, Move, Up};
    use i_slint_core::input::TouchPhase;

    let (rig, _) = canvas_rig(large_editor_controller("trackpad_off_pinch"), 1440);
    rig.controller.lock().unwrap().set_trackpad_gestures(false);

    each_pinch_view(&rig, 1.0, |target, window, origin, size, composite| {
        let local = (size.0 * 0.4, size.1 * 0.45);
        let position = slint::LogicalPosition::new(origin.0 + local.0, origin.1 + local.1);
        zoom_past_the_pane(&mut rig.controller.lock().unwrap());
        window.dispatch_event(slint::platform::WindowEvent::PointerMoved { position });
        slint::platform::update_timers_and_animations();
        let view = || (zoom_percent(&rig), source_point(&rig, composite, local));
        let before = view();
        let label = format!("{target:?}, composite {composite}");

        for delta in [0.25, -0.2] {
            pinch(window, position, delta, TouchPhase::Ended);
            assert_eq!(view(), before, "{label}: pinch by {delta}");
        }
        for (scale, moved) in [
            (1.5, (0.0, 0.0)),
            (0.6, (0.0, 0.0)),
            (1.5, (12.0, -8.0)),
            (0.6, (-9.0, 5.0)),
        ] {
            trackpad_event(&rig, target, window, position, Down, 1.0, (0.0, 0.0));
            trackpad_event(&rig, target, window, position, Move, scale, moved);
            trackpad_event(&rig, target, window, position, Up, scale, (0.0, 0.0));
            assert_eq!(view(), before, "{label}: scale {scale}, moved {moved:?}");
        }
    });
}

/// Switched off during a pinch, the pinch stops changing the view; switched on
/// again, that gesture stays without effect and the next one works.
// tier: synthetic; layer: GUI view
#[test]
fn trackpad_switch_governs_the_next_gesture_in_every_window() {
    use focusforge_gui::input_map::PointerKind::{Down, Move, Up};

    let (rig, _) = canvas_rig(large_editor_controller("trackpad_switch_pinch"), 1440);

    each_pinch_view(&rig, 1.0, |target, window, origin, size, composite| {
        let position =
            slint::LogicalPosition::new(origin.0 + size.0 * 0.4, origin.1 + size.1 * 0.45);
        rig.controller.lock().unwrap().fit();
        window.dispatch_event(slint::platform::WindowEvent::PointerMoved { position });
        slint::platform::update_timers_and_animations();
        let send = |kind, scale| {
            trackpad_event(&rig, target, window, position, kind, scale, (0.0, 0.0));
        };
        let switch = |on| {
            rig.app
                .global::<Shell>()
                .invoke_trackpad_gestures_toggled(on);
            slint::platform::update_timers_and_animations();
        };
        let label = format!("{target:?}, composite {composite}");

        let fitted = zoom_percent(&rig);
        send(Down, 1.0);
        send(Move, 1.2);
        let zoomed = zoom_percent(&rig);
        assert!(zoomed > fitted, "{label}: the pinch zooms while on");
        switch(false);
        send(Move, 1.5);
        assert_eq!(zoom_percent(&rig), zoomed, "{label}: switched off");
        switch(true);
        send(Move, 1.8);
        assert_eq!(zoom_percent(&rig), zoomed, "{label}: the same gesture");
        send(Up, 1.8);
        send(Down, 1.0);
        send(Move, 1.2);
        assert!(zoom_percent(&rig) > zoomed, "{label}: the next gesture");
        send(Up, 1.2);
    });
}

/// Two panes of `edge` by `edge` logical px, side by side.
fn square_panes(controller: &mut AppController, edge: f32) {
    let pane = |x| PaneRect {
        x,
        y: 0.0,
        width: edge,
        height: edge,
        scale_factor: 1.0,
    };
    controller.set_pane_geometry(pane(0.0), pane(edge + 10.0));
}

/// [`large_editor_controller`] fitted to two panes, with a pinch started over
/// the left one.
fn pinching_controller(name: &str) -> AppController {
    use focusforge_gui::input_map::PointerKind::Down;

    let mut controller = large_editor_controller(name);
    square_panes(&mut controller, 500.0);
    controller.pinch(Down, 1.0, 100.0, 100.0, (0.0, 0.0));
    controller
}

// tier: synthetic; layer: GUI controller
#[test]
fn pinch_unchanged_factor_keeps_a_zoom_step_taken_meanwhile() {
    use focusforge_gui::input_map::PointerKind::Move;

    let mut controller = pinching_controller("pinch_step_in_glide");
    controller.pinch(Move, 1.0, 100.0, 100.0, (5.0, 5.0));
    controller.zoom_in();
    let stepped = controller.zoom_readout();
    controller.pinch(Move, 1.0, 100.0, 100.0, (5.0, 5.0));
    assert_eq!(controller.zoom_readout(), stepped);
}

// tier: synthetic; layer: GUI controller
#[test]
fn pinch_movement_over_a_fitted_image_keeps_the_fit() {
    use focusforge_gui::input_map::PointerKind::Move;

    let mut controller = pinching_controller("pinch_over_fit");
    let fitted = controller.zoom_readout();
    let changed = controller.pinch(Move, 1.0, 100.0, 100.0, (12.0, -8.0));
    assert!(!changed, "nothing to repaint");
    assert_eq!(controller.zoom_readout(), fitted);
    square_panes(&mut controller, 700.0);
    // 700 px over the 796 the aligned image is high.
    assert_eq!(
        controller.zoom_readout(),
        "87.9%",
        "the fit follows the pane"
    );
}

// tier: synthetic; layer: GUI controller
#[test]
fn pinch_movement_against_the_edge_changes_nothing() {
    use focusforge_gui::input_map::PointerKind::{Down, Move};

    let mut controller = pinching_controller("pinch_at_edge");
    zoom_past_the_pane(&mut controller);
    // Restarted, so the pinch starts from the zoomed view.
    controller.pinch(Down, 1.0, 100.0, 100.0, (0.0, 0.0));
    let mut push = |moved| controller.pinch(Move, 1.0, 100.0, 100.0, moved);
    assert!(push((10_000.0, 10_000.0)), "up to the edge");
    assert!(!push((5.0, 5.0)), "against the edge");
    assert!(push((-5.0, -5.0)), "back from the edge");
}

/// What keeps the window system's touchpad off the image: a dialog, the
/// settings and the Projects overlay, but no overlay that leaves the canvas
/// usable.
// tier: synthetic; layer: GUI view
#[test]
fn touchpad_claim_is_blocked_by_a_dialog_the_settings_or_the_projects_overlay() {
    let window = common::headless(AppController::new());
    let shell = window.app.global::<Shell>();
    type Toggle = fn(&Shell, bool);
    let covers: [(&str, Toggle, bool); 4] = [
        ("a dialog", |shell, on| shell.set_question_open(on), true),
        ("settings", |shell, on| shell.set_settings_open(on), true),
        (
            "projects",
            |shell, on| shell.set_projects_overlay_open(on),
            true,
        ),
        (
            "calculator",
            |shell, on| shell.set_calculator_open(on),
            false,
        ),
    ];
    assert!(!window.app.get_canvas_blocked(), "nothing open");
    for (label, open, blocks) in covers {
        open(&shell, true);
        assert_eq!(window.app.get_canvas_blocked(), blocks, "{label}");
        open(&shell, false);
        assert!(!window.app.get_canvas_blocked(), "{label} closed");
    }
}

/// Fits the view, then zooms until the image is larger than its pane.
fn zoom_past_the_pane(controller: &mut AppController) {
    controller.fit();
    for _ in 0..3 {
        controller.zoom_in();
    }
}

/// The settings modal of a running window on its Input section.
fn input_section(controller: AppController) -> common::Headless {
    let window = common::headless(controller);
    let shell = window.app.global::<Shell>();
    shell.set_settings_open(true);
    shell.set_settings_section("input-map".into());
    focusforge_gui::bridge::push_input_map_view(&window.app, &window.controller.lock().unwrap());
    slint::platform::update_timers_and_animations();
    window
}

// tier: synthetic; layer: GUI view
#[test]
fn trackpad_switch_sits_in_the_input_section_above_the_shortcuts() {
    let window = input_section(AppController::new());
    let top = |label: &'static str| {
        ElementQuery::from_root(&window.app)
            .match_descendants()
            .match_accessible_role(AccessibleRole::Text)
            .match_predicate(move |e| e.accessible_label().is_some_and(|l| l == label))
            .find_first()
            .unwrap_or_else(|| panic!("no text {label:?}"))
            .absolute_position()
            .y
    };
    let tops = [
        "Trackpad",
        "Trackpad gestures (Beta)",
        "Two fingers pan the image, a pinch zooms it. Turn this off if your trackpad behaves oddly.",
        "Shortcuts",
        "General",
    ]
    .map(top);
    assert!(tops.windows(2).all(|pair| pair[0] < pair[1]), "{tops:?}");

    let switch = || {
        ElementQuery::from_root(&window.app)
            .match_descendants()
            .match_accessible_role(AccessibleRole::Button)
            .match_predicate(|e| {
                e.accessible_label()
                    .is_some_and(|l| l == "Trackpad gestures")
            })
            .find_first()
            .expect("the switch has an accessible name")
    };
    for on in [false, true] {
        assert_eq!(switch().accessible_checked(), Some(!on));
        window.click(&switch());
        assert_eq!(window.controller.lock().unwrap().trackpad_gestures(), on);
        assert_eq!(window.app.global::<Shell>().get_trackpad_gestures(), on);
        assert_eq!(switch().accessible_checked(), Some(on));
    }
}

// tier: synthetic; layer: GUI view
#[test]
fn trackpad_switch_keeps_the_choice_when_the_save_fails() {
    let dir = tempfile::tempdir().unwrap();
    let settings = dir.path().join("settings.toml");
    let original = "[appearance";
    fs::write(&settings, original).unwrap();
    let mut controller = AppController::new();
    controller.install_recent(Vec::new(), dir.path().to_path_buf());
    let window = input_section(controller);
    let shell = window.app.global::<Shell>();

    shell.invoke_trackpad_gestures_toggled(false);
    slint::platform::update_timers_and_animations();

    assert!(!window.controller.lock().unwrap().trackpad_gestures());
    assert!(!shell.get_trackpad_gestures());
    assert!(shell.get_appearance_save_error().contains("not valid TOML"));
    assert!(
        ElementQuery::from_root(&window.app)
            .match_descendants()
            .match_type_name("FFErrorRow")
            .find_first()
            .is_some(),
        "the Input tab shows the failed save"
    );
    assert_eq!(fs::read_to_string(&settings).unwrap(), original);
}
