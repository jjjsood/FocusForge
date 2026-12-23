// SPDX-License-Identifier: GPL-3.0-only

//! `AppController` is plain Rust: no Slint backend is initialised anywhere
//! in this file, and none is needed -- the callback-forwarding rule is what
//! these tests pin.

use crate::common;
use std::f32::consts::FRAC_1_SQRT_2;
use std::fs;
use std::sync::{Arc, Mutex};

use focusforge_core::io::Rect;
use focusforge_core::project::{self, BrushMode, Op, Point, Project, StrokeSource};
use focusforge_core::zmap::ZMapReader;
use focusforge_gpu::blend::Blender;
use focusforge_gpu::device::SharedDevice;
#[cfg(feature = "gpu-tests")]
use focusforge_gpu::device::shared_device_or_skip;
use focusforge_gui::appearance_settings::{AppearanceSettings, SourcePresentation};
use focusforge_gui::canvas::{FrameSource, PaneSource};
use focusforge_gui::editor_settings;
use focusforge_gui::function_registry::FunctionId;
use focusforge_gui::source_previews::PreviewSource;
use focusforge_gui::texts::{Text, TextKey, english};
use focusforge_gui::{
    AppController, DockTab, FolderDialogKind, FramePane, LabelMark, ShellEvent, ShellMode,
    StorageFolder, performance_settings,
};

use common::{
    open_mantis64_tab, record_events, save_to_proposed, scratch_controller,
    set_brush_through_flyout, settle_all, settle_result_previews,
};
use focusforge_gui::OverlayMode;

/// True when `body` (already trimmed) is exactly one statement of the form
/// `root.<ident>(...)` (optionally behind a leading `return `), an optional
/// trailing `accept`/`reject` (`scroll-event` and the key handlers return an
/// `EventResult`), a bare `accept`/`reject`
/// alone (a scrim swallowing the event with nothing to forward), a bare
/// literal assignment (`self.<ident> = <literal>;` or
/// `<child-id>.<ident> = <literal>;`), or one
/// `if <property-path> { <literal-assignment> }` with no `else` -- a small
/// Slint-side gate resetting itself. Nothing else widens: two statements, a
/// computed or forwarded right-hand side, or an `else` branch all still fail.
fn is_single_root_call(body: &str) -> bool {
    let body = body.trim();
    let stripped = body
        .strip_suffix("accept")
        .or_else(|| body.strip_suffix("reject"))
        .map(str::trim_end);
    if stripped.is_some_and(str::is_empty) {
        return true;
    }
    let body = stripped.unwrap_or(body);
    let forward = body.strip_prefix("return ").unwrap_or(body);
    is_root_forward(forward)
        || is_bare_literal_assignment(body)
        || is_conditional_literal_reset(body)
}

/// `<id ending in "ripple">.click();` followed by exactly one
/// `root.<ident>(...);` forward: a button starts its press animation and
/// forwards the click.
fn is_ripple_click_then_forward(body: &str) -> bool {
    body.split_once(".click();").is_some_and(|(id, rest)| {
        id.ends_with("ripple")
            && id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
            && is_root_forward(rest.trim_start())
    })
}

/// Exactly one `root.<ident>(...);` or `Shell.<ident>(...);` statement.
fn is_root_forward(statement: &str) -> bool {
    (statement.starts_with("root.") || statement.starts_with("Shell."))
        && statement.ends_with(");")
        && statement.matches(';').count() == 1
}

/// `self.<ident> = <literal>;` or `<child-id>.<ident> = <literal>;` --
/// exactly one dot, both sides plain identifiers, and `<literal>` is `true`,
/// `false`, a quoted string, or a number with an optional unit suffix (`1`,
/// `0.5`, `1px`) -- never a bare identifier (which would be another
/// property, e.g. `self.x = y;`), a nested path (`self.x.y = 1;`), or
/// anything with a call or an operator in it. See [`is_single_root_call`].
fn is_bare_literal_assignment(body: &str) -> bool {
    let Some((lhs, rhs_with_semi)) = body.split_once('=') else {
        return false;
    };
    let valid_ident = |s: &str| {
        !s.is_empty()
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    };
    let [qualifier, ident] = lhs.trim().split('.').collect::<Vec<_>>()[..] else {
        return false;
    };
    if !valid_ident(qualifier) || !valid_ident(ident) {
        return false;
    }
    let Some(rhs) = rhs_with_semi.trim().strip_suffix(';') else {
        return false;
    };
    body.matches(';').count() == 1 && is_literal_token(rhs.trim())
}

/// `if <property-path> { <bare-literal-assignment> }`, with no `else` and
/// no other statement -- `<property-path>` is `self.<ident>` or
/// `<child-id>.<ident>`, optionally negated with a leading `!`. The one
/// branch this scan allows: a Slint-side gate resetting itself the moment
/// the property it watches goes false. See [`is_single_root_call`].
fn is_conditional_literal_reset(body: &str) -> bool {
    let Some(rest) = body.strip_prefix("if ") else {
        return false;
    };
    let Some((cond, rest)) = rest.split_once('{') else {
        return false;
    };
    let cond = cond.trim().strip_prefix('!').unwrap_or(cond.trim()).trim();
    let valid_ident = |s: &str| {
        !s.is_empty()
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    };
    let cond_is_property_path = matches!(cond.split('.').collect::<Vec<_>>()[..], [q, i] if valid_ident(q) && valid_ident(i));
    if !cond_is_property_path {
        return false;
    }
    let Some(inner) = rest.trim().strip_suffix('}') else {
        return false;
    };
    is_bare_literal_assignment(inner.trim())
}

/// `true`, `false`, a `"..."` string, or a number (`1`, `0.5`, `-3`) with an
/// optional trailing unit made only of ASCII letters or `%` (`1px`, `50%`).
fn is_literal_token(token: &str) -> bool {
    if token == "true" || token == "false" {
        return true;
    }
    if let Some(inner) = token.strip_prefix('"').and_then(|t| t.strip_suffix('"')) {
        return !inner.contains('"');
    }
    let token = token.strip_prefix('-').unwrap_or(token);
    let digits_end = token
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(token.len());
    let (number, unit) = token.split_at(digits_end);
    !number.is_empty()
        && number.chars().filter(|&c| c == '.').count() <= 1
        && number.chars().next().is_some_and(|c| c.is_ascii_digit())
        && (unit.is_empty() || unit.chars().all(|c| c.is_ascii_alphabetic() || c == '%'))
}

#[test]
fn is_single_root_call_allows_one_trailing_accept_or_reject() {
    assert!(is_single_root_call("root.canvas_scrolled(a, b); accept"));
    assert!(is_single_root_call("root.canvas_key_pressed(a); reject"));
    assert!(is_single_root_call("root.foo();"));
    assert!(
        !is_single_root_call("root.foo(); root.bar(); accept"),
        "two statements before the trailing token must still fail"
    );
    assert!(
        !is_single_root_call("let x = 1; root.foo(); accept"),
        "a non-forward statement before the trailing token must still fail"
    );
}

#[test]
fn is_single_root_call_allows_a_leading_return() {
    assert!(is_single_root_call("return root.x(event);"));
    assert!(!is_single_root_call("return"));
    assert!(!is_single_root_call("return 1;"));
    assert!(!is_single_root_call("return root.x(a); b"));
    assert!(is_single_root_call("Shell.x(event);"));
    assert!(is_single_root_call("return Shell.x(event);"));
    assert!(!is_single_root_call("Theme.x();"));
    assert!(!is_single_root_call("Shell.x(); Shell.y();"));
}

#[test]
fn is_single_root_call_allows_a_bare_accept_or_reject() {
    assert!(is_single_root_call("accept"));
    assert!(is_single_root_call("reject"));
}

#[test]
fn is_single_root_call_allows_a_bare_self_literal_assignment() {
    assert!(is_single_root_call("self.opacity = 1;"));
    assert!(is_single_root_call("self.on = true;"));
    assert!(is_single_root_call(r#"self.text = "x";"#));
    assert!(is_single_root_call("self.height = 1px;"));
    assert!(is_single_root_call("self.opacity = 0.5;"));
    assert!(
        !is_single_root_call("self.opacity = root.opacity;"),
        "the right side must be a literal, not another property"
    );
    assert!(
        !is_single_root_call("self.opacity = enabled;"),
        "the right side must be a literal, not a bare unqualified property either"
    );
    assert!(
        !is_single_root_call("self.opacity = self.compute();"),
        "the right side must not be a call"
    );
    assert!(
        !is_single_root_call("self.x.y = 1;"),
        "the left side must be exactly one property, not a nested path"
    );
    assert!(
        !is_single_root_call("self.count += 1;"),
        "the left side must be a plain identifier, not a compound assignment"
    );
    assert!(
        !is_single_root_call("self.opacity = 1; self.height = 1;"),
        "two statements must still fail"
    );
}

#[test]
fn is_single_root_call_allows_a_named_childs_bare_literal_assignment() {
    assert!(is_single_root_call("gate.shown = true;"));
    assert!(is_single_root_call("gate.shown = false;"));
    assert!(
        !is_single_root_call("gate.shown = root.load_active;"),
        "the right side must still be a literal, not another property"
    );
    assert!(
        !is_single_root_call("gate.shown.nested = true;"),
        "still exactly one dot, never a nested path"
    );
}

#[test]
fn is_single_root_call_allows_one_conditional_literal_reset() {
    assert!(is_single_root_call(
        "if !root.load_active {\n gate.shown = false;\n}"
    ));
    assert!(is_single_root_call("if self.on { self.on = false; }"));
    assert!(
        !is_single_root_call("if !root.load_active { gate.shown = false; } else { }"),
        "an else branch must still fail"
    );
    assert!(
        !is_single_root_call("if !root.load_active { gate.shown = root.load_active; }"),
        "the inner assignment must still be a bare literal"
    );
    assert!(
        !is_single_root_call("if !root.load_active { gate.shown = false; gate.other = true; }"),
        "still exactly one statement inside"
    );
}

#[test]
fn is_ripple_click_then_forward_allows_only_that_pair() {
    assert!(is_ripple_click_then_forward(
        "ripple.click();\n root.clicked();"
    ));
    assert!(is_ripple_click_then_forward(
        "body-ripple.click(); root.segment-selected(label);"
    ));
    for body in [
        "ripple.click(); root.clicked(); root.other();",
        "ripple.click(); self.on = true;",
        "root.clicked(); ripple.click();",
        "ripple.click();",
        "menu.click(); root.clicked();",
        "ripple.close(); root.clicked();",
        "root.other(); ripple.click(); root.clicked();",
        "ripple.click(); other-ripple.click(); root.clicked();",
    ] {
        assert!(!is_ripple_click_then_forward(body), "must fail: {body}");
    }
}

#[test]
fn is_literal_token_accepts_only_true_false_strings_and_numbers() {
    assert!(is_literal_token("true"));
    assert!(is_literal_token("false"));
    assert!(is_literal_token("1"));
    assert!(is_literal_token("-3"));
    assert!(is_literal_token("0.5"));
    assert!(is_literal_token("1px"));
    assert!(is_literal_token("50%"));
    assert!(is_literal_token(r#""text""#));
    assert!(
        !is_literal_token("enabled"),
        "a bare identifier is not a literal"
    );
    assert!(
        !is_literal_token("root"),
        "a bare identifier is not a literal"
    );
    assert!(!is_literal_token("1 + 1"), "an expression is not a literal");
    assert!(
        !is_literal_token("px1"),
        "a unit must trail a number, not lead it"
    );
    assert!(!is_literal_token(""), "empty is not a literal");
}

/// Every `... => { ... }` handler in `contents`, as its source line, named
/// handler, and trimmed body. Handles nested braces so a body that itself
/// contains a struct literal or a block does not truncate early.
fn handler_bodies(contents: &str) -> Vec<(usize, String, String)> {
    let mut out = Vec::new();
    let bytes = contents.as_bytes();
    let mut search_from = 0;
    while let Some(rel) = contents[search_from..].find("=> {") {
        let arrow_pos = search_from + rel;
        let body_start = arrow_pos + "=> {".len();
        let line = contents[..arrow_pos].matches('\n').count() + 1;
        let handler = contents[..arrow_pos]
            .rsplit('\n')
            .next()
            .expect("arrow has a source line")
            .trim()
            .to_owned();

        let mut depth = 1i32;
        let mut i = body_start;
        while i < bytes.len() && depth > 0 {
            match bytes[i] {
                b'{' => depth += 1,
                b'}' => depth -= 1,
                _ => {}
            }
            i += 1;
        }
        let body_end = i - 1;
        out.push((
            line,
            handler,
            contents[body_start..body_end].trim().to_string(),
        ));
        search_from = i;
    }
    out
}

#[test]
fn callbacks_are_one_line_forwards() {
    let files = common::find_slint_files(&common::ui_dir());
    assert!(
        !files.is_empty(),
        "no .slint files found under {}",
        common::ui_dir().display()
    );

    let mut violations = Vec::new();
    for path in files {
        // The component sheet's demo toggles set its own display state.
        if path.file_name().and_then(|name| name.to_str()) == Some("theme_sheet.slint") {
            continue;
        }
        let contents = fs::read_to_string(&path).unwrap();
        for (line, handler, body) in handler_bodies(&contents) {
            if !is_single_root_call(&body)
                && !is_ripple_click_then_forward(&body)
                && !is_local_event_seam(&path, &handler)
            {
                violations.push(format!("{}:{line}: {body:?}", path.display()));
            }
        }
    }

    assert!(
        violations.is_empty(),
        "handler body is not a single `root.<callback>(...)` forward:\n{}",
        violations.join("\n")
    );
}

/// Local input state machines are the only permitted non-forwarding Slint
/// handlers. Their callback boundaries remain root forwards and are covered
/// by their input behavior tests.
fn is_local_event_seam(path: &std::path::Path, handler: &str) -> bool {
    matches!(
        (path.file_name().and_then(|name| name.to_str()), handler),
        (Some("ff_menu.slint"), "accessible-action-default")
            | (Some("ff_menu.slint"), "key-pressed(event)")
            | (Some("ff_slider.slint"), "pointer-event(event)")
            | (Some("ff_slider.slint"), "key-pressed(event)")
            | (Some("ff_slider.slint"), "changed pressed")
            | (Some("analytics_overlay.slint"), "changed state")
            | (Some("ff_slider.slint"), "focus-changed-event(reason)")
            | (Some("ff_image_row.slint"), "pointer-event(event)")
            | (Some("ff_image_row.slint"), "moved")
            | (Some("ff_image_row.slint"), "scroll-event(event)")
            | (Some("ff_project_card.slint"), "pointer-event(event)")
            | (Some("ff_project_card.slint"), "moved")
            | (Some("images_panel.slint"), "clicked")
            | (Some("images_panel.slint"), "toggled")
            | (Some("images_panel.slint"), "key-pressed(event)")
            | (Some("images_panel.slint"), "focus-changed-event(reason)")
            | (Some("settings_panel.slint"), "changed open")
            | (Some("settings_panel.slint"), "previous-requested")
            | (Some("settings_panel.slint"), "next-requested")
            | (Some("settings_panel.slint"), "accepted")
            | (Some("settings_panel.slint"), "dismissed")
            | (
                Some("ff_search_palette.slint"),
                "capture-key-pressed(event)"
            )
            | (Some("appearance_tab.slint"), "changed menu-open")
            | (Some("appearance_tab.slint"), "changed language-menu-open")
            | (Some("appearance_tab.slint"), "previous-requested")
            | (Some("appearance_tab.slint"), "next-requested")
            | (Some("appearance_tab.slint"), "accepted")
            | (Some("appearance_tab.slint"), "dismissed")
            | (Some("performance_tab.slint"), "changed host-unit-open")
            | (Some("performance_tab.slint"), "changed vram-unit-open")
            | (Some("performance_tab.slint"), "unit-previous-requested")
            | (Some("performance_tab.slint"), "unit-next-requested")
            | (Some("performance_tab.slint"), "unit-accepted")
            | (Some("performance_tab.slint"), "unit-dismissed")
            | (Some("performance_tab.slint"), "option-selected(unit)")
            | (Some("ff_folder_field.slint"), "changed text")
            | (Some("storage_tab.slint"), "changed settings-reset")
            | (Some("storage_tab.slint"), "changed logs-reset")
            | (Some("storage_tab.slint"), "changed crashes-reset")
            | (Some("storage_tab.slint"), "changed working-reset")
            | (Some("ff_size_field.slint"), "option-selected(picked)")
            | (Some("ff_text_field.slint"), "accepted")
            | (Some("ff_text_field.slint"), "capture-key-released(event)")
            | (Some("ff_text_field.slint"), "pointer-event(event)")
            | (Some("ff_text_field.slint"), "changed has-focus")
            | (Some("app.slint"), "bell-activated")
            | (Some("app.slint"), "changed dialogs-open")
            | (Some("app.slint"), "changed notification-center-open")
            | (Some("app.slint"), "changed calculator-open")
            | (Some("app.slint"), "changed function-search-open")
            | (Some("app.slint"), "changed function-flyout-open")
            | (Some("app.slint"), "changed settings-open")
            | (Some("app.slint"), "close-requested")
            | (Some("app.slint"), "key-pressed(event)")
            | (Some("app.slint"), "activated(keyboard)")
            | (Some("app.slint"), "settings-close-requested")
            | (Some("app.slint"), "key-unhandled(event)")
            | (Some("ff_modal_panel.slint"), "focus-gained(reason)")
            | (Some("ff_modal_panel.slint"), "key-pressed(event)")
            | (Some("settings_modal.slint"), "panel-key-pressed(event)")
            | (Some("dialogs.slint"), "panel-key-pressed(event)")
            | (Some("dialogs.slint"), "changed stage")
            | (Some("settings_modal.slint"), "changed settings-open")
            | (Some("settings_modal.slint"), "changed settings-section")
            | (Some("settings_modal.slint"), "changed listening")
            | (Some("settings_modal.slint"), "key-pressed(event)")
            | (Some("notification_center.slint"), "clicked")
            | (Some("notification_center.slint"), "changed selected")
            | (Some("notification_center.slint"), "key-pressed(event)")
            | (Some("ff_field.slint"), "changed text")
            | (Some("calculator_overlay.slint"), "key-pressed(event)")
            | (Some("rig_overlay.slint"), "key-pressed(event)")
            | (Some("ff_segmented.slint"), "init")
            | (Some("ff_segmented.slint"), "changed chosen")
            | (Some("ff_segmented.slint"), "changed x")
            | (Some("ff_segmented.slint"), "changed width")
            | (Some("ff_press_ripple.slint"), "changed pressed")
    )
}

#[test]
fn local_event_seams_are_named_input_handlers_only() {
    let panel = common::ui_dir().join("shell/dock/images_panel.slint");
    assert!(is_local_event_seam(&panel, "key-pressed(event)"));
    assert!(
        !is_local_event_seam(&panel, "sort-selected(choice)"),
        "domain callbacks must remain root forwards"
    );
}

#[test]
fn controller_api_is_slint_free() {
    let path = common::src_dir().join("controller.rs");
    let contents = fs::read_to_string(&path).unwrap();
    // Code only -- doc comments are free to *talk about* the rule (as this
    // file's own header does) without tripping the scan that enforces it.
    let code = common::strip_line_comments(&contents);

    assert!(
        !code.contains("use slint"),
        "{}: imports slint",
        path.display()
    );

    // Whole-identifier match: `DockTab::Images` must not trip the scan for
    // `Image` (`slint::Image`).
    let tokens: Vec<&str> = code
        .split(|c: char| !c.is_alphanumeric() && c != '_')
        .filter(|t| !t.is_empty())
        .collect();
    for needle in ["Shared", "Model", "Image", "Brush", "Color", "Weak"] {
        assert!(
            !tokens.contains(&needle),
            "{}: names Slint type {needle:?}",
            path.display()
        );
    }
}

// ---------------------------------------------------------------------
// Editor mode: entry, refusal, the per-tab edit session, the brush source
// and the fall back to stacking.
// ---------------------------------------------------------------------

// A bound on a hang, not a speed requirement: a debug build on a loaded hosted Windows runner
// needs well over a minute to fuse the 512 px fixture, and a settled run returns at once.
const SETTLE: Duration = Duration::from_secs(300);

#[test]
#[should_panic(expected = "no fixture frame at")]
fn fixture_frame_refuses_a_missing_frame() {
    // `mantis-64` holds frames 00 to 02 only.
    common::fixture_frame("mantis-64", 3);
}

#[test]
#[should_panic(expected = "no fixture frame at")]
fn fixture_frame_refuses_an_unknown_set() {
    common::fixture_frame("no-such-set", 0);
}

fn open_many_timed_frames(controller: &mut AppController, name: &str, count: usize) {
    let root = common::tree(&format!("{name}_frames"));
    for index in 0..count {
        let path = root.join(format!("{index:04}.tif"));
        focusforge_core::io::test_frames::write_frame_with_capture_time(
            &path,
            4,
            4,
            Some("2026:08:29 10:00:00"),
        )
        .expect("synthetic frame must write");
    }
    assert!(matches!(
        common::open_and_settle(controller, std::slice::from_ref(&root)),
        OpenOutcome::Opened(_)
    ));
    controller.set_align_algorithm("dummy-align");
}

/// [`open_mantis64_tab`], then fuses it into one held checkpoint.
fn open_fused_tab(controller: &mut AppController, name: &str, count: usize) -> PathBuf {
    open_fused_tab_on(controller, name, count, None)
}

/// [`open_fused_tab`] on fuse method `method` instead of the default.
fn open_fused_tab_on(
    controller: &mut AppController,
    name: &str,
    count: usize,
    method: Option<&str>,
) -> PathBuf {
    let root = open_mantis64_tab(controller, name, count);
    if let Some(method) = method {
        controller.set_fuse_algorithm(method);
    }
    fuse_to_one_checkpoint(controller, name);
    root
}

/// Runs one fuse over the open tab's frames with no gains, since `Sealed`'s
/// reference reads the raw frames, and settles it into one held checkpoint.
fn fuse_to_one_checkpoint(controller: &mut AppController, name: &str) {
    controller.set_param_value(
        "prepare",
        "equalize",
        focusforge_core::params::ParamValue::Bool(false),
    );
    assert!(controller.start_fuse());
    settle_all(controller);
    assert_eq!(controller.checkpoint_count(), Some(1), "{name} must fuse");
}

#[test]
fn alignment_off_and_crop_off_survive_save_and_reopen() {
    let mut controller = scratch_controller("align_crop_off");
    open_mantis64_tab(&mut controller, "align_crop_off", 3);
    controller.set_param_value(
        "align-switch",
        "align",
        focusforge_core::params::ParamValue::Bool(false),
    );
    controller.set_param_value(
        "finish",
        "auto-crop",
        focusforge_core::params::ParamValue::Bool(false),
    );
    assert!(controller.start_fuse());
    settle_all(&mut controller);
    let path = save_to_proposed(&mut controller);

    let head = |path: &Path| {
        focusforge_core::project::Project::open(path)
            .expect("the saved project opens")
            .manifest()
            .clone()
    };
    let manifest = head(&path);
    assert!(manifest.align.is_none(), "no alignment ran");
    assert!(manifest.registration.crop.is_none(), "no crop applied");
    assert_eq!(manifest.composite.width, 64, "the full frame extent");

    let mut reopened = scratch_controller("align_crop_off_reopened");
    assert!(matches!(
        common::open_and_settle(&mut reopened, std::slice::from_ref(&path)),
        OpenOutcome::Opened(_)
    ));
    let switches = |controller: &AppController| -> (String, String) {
        let rows = controller.settings_panel().rows;
        let selected = |section: &str, id: &str| {
            rows.iter()
                .find(|row| row.id == id && row.section == section)
                .unwrap_or_else(|| panic!("no {id} row"))
                .selected
                .clone()
        };
        (
            selected("align-switch", "align"),
            selected("finish", "auto-crop"),
        )
    };
    assert_eq!(
        switches(&reopened),
        ("false".to_string(), "false".to_string())
    );

    assert!(reopened.start_fuse(), "the reopened project fuses again");
    settle_all(&mut reopened);
    assert_eq!(reopened.checkpoint_count(), Some(2));
    reopened.save_active_project(|_| panic!("a saved tab never asks where"));
    let manifest = head(&path);
    assert!(manifest.align.is_none() && manifest.registration.crop.is_none());
    assert_eq!(manifest.composite.width, 64);
}

/// Drains `events`, keeping only the modes each `ModeChanged` carried.
fn take_mode_changes(events: &Mutex<Vec<ShellEvent>>) -> Vec<ShellMode> {
    events
        .lock()
        .unwrap()
        .drain(..)
        .filter_map(|event| match event {
            ShellEvent::ModeChanged(mode) => Some(mode),
            _ => None,
        })
        .collect()
}

/// The shape of the Z-Map at `path`, read straight from disk.
fn stored_info(path: &Path) -> ZMapInfo {
    ZMapReader::open(path)
        .expect("the tab's Z-Map must open")
        .info()
}

/// The whole Z-Map at `path`, read straight from disk.
fn read_whole_zmap(path: &Path) -> Vec<u16> {
    let reader = ZMapReader::open(path).expect("the tab's Z-Map must open");
    let info = reader.info();
    let whole = Rect::new(0, 0, info.width(), info.height());
    let mut indices = vec![0u16; info.tile_len(whole)];
    reader
        .read_tile_into(whole, &mut indices)
        .expect("the tab's Z-Map must read");
    indices
}

fn one_dab(source_id: u16) -> Op {
    Op::frame_stroke(source_id, vec![Point { x: 20, y: 20 }], 4.0, 0.0)
}

/// `set_mode(Editor)` refused: `false`, nothing emitted, still stacking.
fn assert_editor_refused(controller: &mut AppController, case: &str) {
    let events = record_events(controller);
    assert!(
        !controller.set_mode(ShellMode::Editor),
        "{case}: set_mode(Editor) must return false"
    );
    assert!(
        events.lock().unwrap().is_empty(),
        "{case}: a refused set_mode(Editor) emits nothing"
    );
    assert_eq!(controller.mode(), ShellMode::Stacking, "{case}");
}

#[test]
fn editor_mode_enters_on_a_fused_tab() {
    let mut controller = scratch_controller("editor_enters");
    open_fused_tab(&mut controller, "editor_enters_held", 2);
    let events = record_events(&mut controller);
    assert!(controller.editor_enabled(), "a held checkpoint is editable");
    assert!(controller.set_mode(ShellMode::Editor));
    assert_eq!(controller.mode(), ShellMode::Editor);
    // Entering also asks for source previews, whose worker may report first.
    assert_eq!(take_mode_changes(&events), vec![ShellMode::Editor]);

    assert!(controller.set_mode(ShellMode::Stacking));
    let project_path = save_to_proposed(&mut controller);
    let mut reopened = scratch_controller("editor_enters_reopened");
    assert!(matches!(
        common::open_and_settle(&mut reopened, &[project_path]),
        OpenOutcome::Opened(_)
    ));
    let events = record_events(&mut reopened);
    assert!(
        reopened.editor_enabled(),
        "a reopened project with a checkpoint is editable"
    );
    common::enter_editor(&mut reopened);
    assert_eq!(reopened.mode(), ShellMode::Editor);
    assert_eq!(take_mode_changes(&events), vec![ShellMode::Editor]);
}

#[test]
fn fuse_auto_enters_editor_on_the_viewed_tab() {
    let mut controller = scratch_controller("fuse_auto_editor");
    open_fused_tab(&mut controller, "fuse_auto_editor", 3);
    assert_eq!(
        controller.mode(),
        ShellMode::Editor,
        "a fuse on the viewed tab enters Editor"
    );
}

#[test]
fn function_registry_state_agrees_with_editor_enabled() {
    use focusforge_gui::function_registry::{Availability, FUNCTIONS};

    fn assert_agrees(controller: &AppController, case: &str) {
        let state = controller.editor_state();
        assert_eq!(state.can_edit, controller.editor_enabled(), "{case}");
        for f in &FUNCTIONS {
            let expected = if state.can_edit {
                Availability::Available
            } else {
                Availability::Unavailable {
                    reason: TextKey::FunctionNeedsStack,
                }
            };
            assert_eq!(f.availability(&state), expected, "{case}: {}", f.id);
        }
    }

    let mut controller = scratch_controller("function_registry_state");
    assert_agrees(&controller, "no active tab");
    assert!(!controller.editor_state().can_edit);

    open_mantis64_tab(&mut controller, "function_registry_unsaved", 3);
    assert_agrees(&controller, "an opened tab with no checkpoint");
    assert!(!controller.editor_state().can_edit);

    let mut fused = scratch_controller("function_registry_fused");
    open_fused_tab(&mut fused, "function_registry_fused_held", 2);
    assert_agrees(&fused, "a tab with a fused result");
    assert!(fused.editor_state().can_edit);
}

#[test]
fn editor_mode_is_refused_without_fused_planes() {
    let mut controller = scratch_controller("editor_refused");
    assert!(!controller.editor_enabled(), "no active tab");
    assert_editor_refused(&mut controller, "no active tab");

    open_mantis64_tab(&mut controller, "editor_refused_unsaved", 3);
    assert!(
        !controller.editor_enabled(),
        "an unsaved tab, no checkpoint"
    );
    assert_editor_refused(&mut controller, "an unsaved tab, no checkpoint");

    // The predicate does no I/O, so planes that fail to materialize surface
    // only in `set_mode` itself.
    assert!(controller.start_fuse());
    settle_all(&mut controller);
    let project_path = save_to_proposed(&mut controller);
    let mut reopened = scratch_controller("editor_refused_reopened");
    assert!(matches!(
        common::open_and_settle(&mut reopened, std::slice::from_ref(&project_path)),
        OpenOutcome::Opened(_)
    ));
    fs::remove_file(&project_path).expect("the saved project must delete");
    assert_editor_refused(&mut reopened, "planes that fail to materialize");
}

#[test]
fn editor_mode_requires_the_fused_frame_set() {
    let mut controller = scratch_controller("editor_frame_set");
    let root = open_fused_tab(&mut controller, "editor_frame_set", 3);
    // A fuse now auto-enters Editor on the viewed tab; back out to Stacking
    // so this test's own frame-management calls below (Stacking-only) run.
    controller.set_mode(ShellMode::Stacking);
    assert!(controller.editor_enabled());

    controller.toggle_frame_excluded(1);
    assert!(
        controller.editor_enabled(),
        "an exclude keeps the frame set"
    );
    controller.toggle_frame_excluded(1);

    // A missing frame refuses the re-fuse, so no newer checkpoint lands.
    fs::remove_file(root.join("02.tif")).unwrap();
    controller.move_frame(0, 1);
    assert!(!controller.confirm_frame_change(), "the re-fuse is refused");
    assert!(!controller.editor_enabled(), "after a confirmed Move");
    assert_editor_refused(&mut controller, "after a confirmed Move");

    controller.remove_frame(2);
    assert!(controller.confirm_frame_change(), "the re-fuse starts");
    assert!(!controller.editor_enabled(), "after a confirmed Remove");
    assert_editor_refused(&mut controller, "after a confirmed Remove");
    settle_all(&mut controller);
    controller.set_mode(ShellMode::Stacking);
    assert_eq!(controller.checkpoint_count(), Some(2));
    assert!(
        controller.editor_enabled(),
        "a newer checkpoint over the current frame set is editable again"
    );

    // The added file exists for `add_frames` but is deleted before
    // `confirm_frame_change` re-fuses, so the Add path hits the "a
    // referenced frame vanished" refusal.
    let added = root.join("added.tif");
    focusforge_core::io::test_frames::write_frame_with_capture_time(&added, 4, 4, None)
        .expect("a synthetic frame must write");
    common::add_and_settle(&mut controller, std::slice::from_ref(&added))
        .expect("the add must not refuse");
    fs::remove_file(&added).expect("the added frame must delete");
    assert!(!controller.confirm_frame_change(), "the re-fuse is refused");
    assert!(!controller.editor_enabled(), "after a confirmed Add");
    assert_editor_refused(&mut controller, "after a confirmed Add");
}

#[test]
fn editor_mode_refuses_during_the_tabs_own_run() {
    let mut controller = scratch_controller("editor_own_run");
    open_fused_tab(&mut controller, "editor_own_run_a", 2);
    open_fused_tab(&mut controller, "editor_own_run_b", 3);

    controller.select_project(0);
    assert!(controller.set_mode(ShellMode::Editor));
    let events = record_events(&mut controller);
    assert!(controller.start_fuse());
    assert!(controller.job_running(), "tab 0's own run is live");
    assert_eq!(
        take_mode_changes(&events),
        vec![ShellMode::Stacking],
        "a run starting on the edited tab falls back once"
    );
    assert!(!controller.editor_enabled(), "while the tab's run is live");
    assert_editor_refused(&mut controller, "while the tab's run is live");

    controller.select_project(1);
    assert!(
        controller.editor_enabled(),
        "another tab's run leaves this one editable"
    );
    assert!(controller.set_mode(ShellMode::Editor));
    let events = record_events(&mut controller);
    assert!(controller.start_fuse(), "enqueued behind tab 0's run");
    assert!(matches!(
        controller.job_view().state,
        job::RunState::Queued { .. }
    ));
    assert_eq!(
        take_mode_changes(&events),
        vec![ShellMode::Stacking],
        "queueing the edited tab falls back once"
    );
    assert!(!controller.editor_enabled(), "while the tab is queued");
    assert_editor_refused(&mut controller, "while the tab is queued");

    settle_all(&mut controller);
    assert!(controller.editor_enabled(), "every run has settled");
    assert!(controller.set_mode(ShellMode::Editor));
}

#[test]
fn edit_session_is_per_tab_and_survives_mode_switches() {
    let mut controller = scratch_controller("edit_session_per_tab");
    open_fused_tab(&mut controller, "edit_session_per_tab_a", 2);
    controller.set_mode(ShellMode::Stacking);
    open_fused_tab(&mut controller, "edit_session_per_tab_b", 3);
    // A fuse now auto-enters Editor on the viewed tab (tab 1, just fused),
    // which opens its session at commit time, not lazily on a later manual
    // entry -- back to Stacking so the manual (re-)entry below, and the
    // per-tab isolation this test is actually about, are what's under test.
    controller.set_mode(ShellMode::Stacking);

    assert!(controller.set_mode(ShellMode::Editor));
    let (_, zmap_b) = controller.materialize_active_tab_planes().unwrap();
    let info_b = controller.edit_session().unwrap().info();
    assert_eq!(
        info_b,
        stored_info(&zmap_b),
        "tab 1's session is over its own Z-Map"
    );

    controller.select_project(0);
    assert_eq!(controller.mode(), ShellMode::Editor);
    let (_, zmap_a) = controller.materialize_active_tab_planes().unwrap();
    let info_a = controller.edit_session().unwrap().info();
    assert_eq!(
        info_a,
        stored_info(&zmap_a),
        "tab 0's session is over its own Z-Map"
    );
    assert_ne!(info_a, info_b, "2 frames against 3");

    controller
        .edit_session_mut()
        .unwrap()
        .append(one_dab(1))
        .expect("a dab inside the map applies");
    assert!(controller.set_mode(ShellMode::Stacking));
    assert!(controller.set_mode(ShellMode::Editor));
    assert_eq!(
        controller.edit_session().unwrap().op_count(),
        1,
        "the op survives Stacking and back"
    );

    controller.select_project(1);
    assert_eq!(
        controller.edit_session().unwrap().op_count(),
        0,
        "tab 1's session is untouched by tab 0's op"
    );

    controller.select_project(0);
    save_to_proposed(&mut controller);
    assert_eq!(
        controller.edit_session().map(|session| session.op_count()),
        Some(0),
        "a save keeps the session, rebased onto the checkpoint it wrote"
    );
    assert!(controller.editor_enabled(), "a saved tab stays editable");
}

#[test]
fn brush_preview_state_is_window_wide() {
    let mut controller = scratch_controller("brush_preview_window_wide");
    open_fused_tab(&mut controller, "brush_preview_a", 2);
    assert!(controller.set_mode(ShellMode::Editor));
    assert!(!controller.brush_preview(), "off until switched on");

    // The switch's callback path.
    controller.toggle_brush_preview();
    assert!(controller.brush_preview());
    assert!(controller.brush_toolbar_view().preview);

    controller.set_mode(ShellMode::Stacking);
    open_fused_tab(&mut controller, "brush_preview_b", 3);
    controller.set_mode(ShellMode::Stacking);
    assert!(controller.set_mode(ShellMode::Editor));
    assert!(controller.brush_preview(), "a newly opened tab shares it");

    controller.select_project(0);
    assert!(controller.brush_preview(), "switching tabs keeps it");

    // The key's path flips the same state.
    controller.key(true, "p", focusforge_gui::input_map::Modifiers::NONE);
    assert!(!controller.brush_preview());
    controller.select_project(1);
    assert!(!controller.brush_preview(), "the other tab sees the flip");
    controller.toggle_brush_preview();
    controller.select_project(0);
    assert!(controller.brush_preview());
    assert!(controller.brush_toolbar_view().preview);
}

#[test]
fn edit_session_follows_the_newest_planes() {
    let mut controller = scratch_controller("edit_session_newest");
    open_fused_tab(&mut controller, "edit_session_newest", 3);
    assert!(controller.set_mode(ShellMode::Editor));
    controller
        .edit_session_mut()
        .unwrap()
        .append(one_dab(2))
        .expect("a dab inside the map applies");

    assert!(controller.set_mode(ShellMode::Stacking));
    controller.toggle_frame_excluded(2);
    assert!(!controller.start_fuse(), "a dab in live asks first");
    controller.close_guard_confirmed();
    settle_all(&mut controller);
    assert_eq!(controller.checkpoint_count(), Some(2));

    assert!(controller.set_mode(ShellMode::Editor));
    let newest = controller.held_checkpoints().last().unwrap().zmap.clone();
    let session = controller.edit_session().unwrap();
    assert_eq!(session.op_count(), 0, "a fresh session, not the old one");
    assert_eq!(session.info(), stored_info(&newest));
    assert!(session.stack_ops().is_empty());
}

#[test]
fn brush_source_is_the_selected_frame() {
    let mut controller = scratch_controller("brush_source");
    assert_eq!(controller.brush_source(), None, "no active tab");

    open_mantis64_tab(&mut controller, "brush_source", 3);
    assert_eq!(controller.brush_source(), Some(0));
    controller.select_frame(2);
    assert_eq!(controller.brush_source(), Some(2));

    controller.select_plus();
    assert_eq!(controller.brush_source(), None, "`+` is selected");
}

#[test]
fn editor_mode_falls_back_when_the_tab_cannot_edit() {
    let mut controller = scratch_controller("editor_fallback");
    open_fused_tab(&mut controller, "editor_fallback_a", 2);
    open_fused_tab(&mut controller, "editor_fallback_b", 3);
    open_mantis64_tab(&mut controller, "editor_fallback_unsaved", 3);
    let events = record_events(&mut controller);

    controller.select_project(0);
    assert!(controller.set_mode(ShellMode::Editor));
    take_mode_changes(&events);
    controller.select_project(1);
    assert_eq!(controller.mode(), ShellMode::Editor);
    assert!(
        take_mode_changes(&events).is_empty(),
        "two editable tabs switch without a ModeChanged"
    );

    controller.select_project(2);
    assert_eq!(controller.mode(), ShellMode::Stacking);
    assert_eq!(take_mode_changes(&events), vec![ShellMode::Stacking]);

    controller.select_project(1);
    assert!(controller.set_mode(ShellMode::Editor));
    take_mode_changes(&events);
    controller.select_plus();
    assert_eq!(controller.mode(), ShellMode::Stacking);
    assert_eq!(take_mode_changes(&events), vec![ShellMode::Stacking]);

    controller.select_project(1);
    assert!(controller.set_mode(ShellMode::Editor));
    take_mode_changes(&events);
    open_mantis64_tab(&mut controller, "editor_fallback_opened", 2);
    assert_eq!(controller.mode(), ShellMode::Stacking);
    assert_eq!(take_mode_changes(&events), vec![ShellMode::Stacking]);

    // Closing tab 1 makes the unsaved tab 2 its successor.
    controller.select_project(1);
    assert!(controller.set_mode(ShellMode::Editor));
    take_mode_changes(&events);
    controller.close_project(1);
    assert_eq!(controller.mode(), ShellMode::Stacking);
    assert_eq!(take_mode_changes(&events), vec![ShellMode::Stacking]);
}

#[test]
fn controller_events_reach_an_installed_sink() {
    let mut controller = AppController::new();
    let events: Arc<Mutex<Vec<ShellEvent>>> = Arc::new(Mutex::new(Vec::new()));
    let sink_events = events.clone();
    controller.set_sink(Arc::new(move |event| {
        sink_events.lock().unwrap().push(event)
    }));

    controller.window_minimize();
    controller.window_maximize_toggle();
    controller.select_dock_tab(DockTab::Settings);
    // `checkpoint_export_requested` is a no-op (no `CheckpointExportRequested`
    // raised) with no active tab; its positive case is
    // `tests/checkpoint_export.rs::export_button_opens_the_modal_for_the_current_position`.
    controller.checkpoint_export_requested();
    controller.window_close();

    let got = events.lock().unwrap().clone();
    assert_eq!(
        got,
        vec![
            ShellEvent::WindowMinimizeRequested,
            ShellEvent::WindowMaximizeToggled(true),
            ShellEvent::DockTabSelected(DockTab::Settings),
            ShellEvent::WindowCloseRequested,
        ],
        "events must reach the sink in the order they were raised"
    );
}

#[test]
fn window_drag_pointer_starts_only_on_a_left_press() {
    use focusforge_gui::WindowTarget;
    use focusforge_gui::input_map::Button;

    let mut controller = AppController::new();
    // No hook installed: every press is a no-op, not a panic.
    controller.window_drag_pointer(WindowTarget::Main, Button::Left, true);

    let calls: Arc<Mutex<Vec<WindowTarget>>> = Arc::new(Mutex::new(Vec::new()));
    let hook_calls = calls.clone();
    controller.set_native_drag(Arc::new(move |target| {
        hook_calls.lock().unwrap().push(target)
    }));

    for target in [WindowTarget::Main, WindowTarget::Comparison] {
        for button in [Button::Left, Button::Middle, Button::Right, Button::Other] {
            for down in [true, false] {
                let before = calls.lock().unwrap().len();
                controller.window_drag_pointer(target, button, down);
                let expected = usize::from(button == Button::Left && down);
                assert_eq!(
                    calls.lock().unwrap().len() - before,
                    expected,
                    "{target:?} {button:?} down={down}"
                );
            }
        }
    }
    assert_eq!(
        *calls.lock().unwrap(),
        vec![WindowTarget::Main, WindowTarget::Comparison]
    );
}

#[test]
fn undocking_refuses_the_last_pane_and_docks_back_idempotently() {
    for detached in [PaneSource::Frame, PaneSource::Composite] {
        let other = match detached {
            PaneSource::Frame => PaneSource::Composite,
            PaneSource::Composite => PaneSource::Frame,
        };
        let mut controller = AppController::new();
        let events = record_events(&mut controller);

        assert!(controller.detached_pane().is_none());
        controller.undock_requested(detached);
        controller.undock_requested(detached);
        controller.undock_requested(other);
        assert_eq!(controller.detached_pane(), Some(detached));
        controller.undocked_window_closed(detached);
        controller.undocked_window_closed(detached);

        assert!(controller.detached_pane().is_none());
        assert_eq!(
            events.lock().unwrap().as_slice(),
            [
                ShellEvent::PaneUndockRequested(detached),
                ShellEvent::PaneDocked(detached),
            ]
        );
    }
}

#[test]
fn an_accepted_main_quit_closes_the_detached_window_first() {
    let mut controller = AppController::new();
    let events = record_events(&mut controller);
    controller.undock_requested(PaneSource::Composite);
    controller.window_close();
    assert_eq!(
        events.lock().unwrap().as_slice(),
        [
            ShellEvent::PaneUndockRequested(PaneSource::Composite),
            ShellEvent::DetachedWindowCloseRequested,
            ShellEvent::WindowCloseRequested,
        ]
    );
}

#[test]
fn every_successful_quit_path_closes_the_detached_pane_first() {
    let assert_close_tail = |events: &Arc<Mutex<Vec<ShellEvent>>>| {
        let events = events.lock().unwrap();
        assert_eq!(
            &events[events.len() - 2..],
            [
                ShellEvent::DetachedWindowCloseRequested,
                ShellEvent::WindowCloseRequested,
            ]
        );
    };
    for detached in [PaneSource::Frame, PaneSource::Composite] {
        let mut immediate = AppController::new();
        immediate.undock_requested(detached);
        let events = record_events(&mut immediate);
        immediate.window_close();
        assert_close_tail(&events);
    }

    let mut discard = scratch_controller("detached_quit_without_saving");
    open_fused_tab(&mut discard, "detached_quit_without_saving", 3);
    discard.undock_requested(PaneSource::Composite);
    let events = record_events(&mut discard);
    discard.quit_without_saving();
    assert_close_tail(&events);

    let mut save = scratch_controller("detached_save_all_quit");
    open_fused_tab(&mut save, "detached_save_all_quit", 3);
    save.undock_requested(PaneSource::Frame);
    let events = record_events(&mut save);
    save.window_close();
    let target = common::tree("detached_save_all_quit").join("saved.ffp");
    assert!(save.close_guard_secondary_pressed(|_| Some(target.clone())));
    assert_close_tail(&events);

    let mut headless = scratch_controller("detached_save_all_quit_sync");
    open_fused_tab(&mut headless, "detached_save_all_quit_sync", 3);
    headless.undock_requested(PaneSource::Composite);
    let events = record_events(&mut headless);
    let target = common::tree("detached_save_all_quit_sync").join("saved.ffp");
    assert!(headless.save_all_and_quit(|_| Some(target.clone())));
    assert_close_tail(&events);
}

#[test]
fn quit_asks_only_when_work_would_be_lost() {
    for tabs in 0..=2 {
        let name = format!("quit_asks_unfused_{tabs}");
        let mut controller = scratch_controller(&name);
        for tab in 0..tabs {
            open_mantis64_tab(&mut controller, &format!("{name}_{tab}"), 3);
        }
        let events = record_events(&mut controller);
        controller.window_close();
        assert_eq!(
            events.lock().unwrap().as_slice(),
            [ShellEvent::WindowCloseRequested],
            "{tabs} never-saved tabs with no fuse close at once"
        );
        assert!(controller.pending_quit_copy().is_none(), "{tabs} tabs");
    }

    let mut controller = scratch_controller("quit_asks_fused_added");
    open_mantis64_tab(&mut controller, "quit_asks_fused_added_a", 3);
    open_fused_tab(&mut controller, "quit_asks_fused_added_b", 3);
    let events = record_events(&mut controller);
    controller.window_close();
    assert!(
        controller.pending_quit_copy().is_some(),
        "a fused, unsaved tab raises the question"
    );
    assert!(
        !events
            .lock()
            .unwrap()
            .contains(&ShellEvent::WindowCloseRequested),
        "the window stays until the question is answered"
    );
}

#[test]
fn cancelling_a_guarded_quit_keeps_the_detached_pane() {
    let mut controller = scratch_controller("detached_guarded_quit");
    open_mantis64_tab(&mut controller, "detached_guarded_quit", 3);
    assert!(controller.start_fuse());
    settle_all(&mut controller);
    controller.undock_requested(PaneSource::Composite);
    let events = record_events(&mut controller);
    controller.window_close();
    assert!(controller.pending_quit_copy().is_some());
    controller.cancel_quit();
    assert!(controller.pending_quit_copy().is_none());
    assert!(controller.detached_pane().is_some());
    assert!(
        !events
            .lock()
            .unwrap()
            .contains(&ShellEvent::DetachedWindowCloseRequested)
    );
}

#[test]
fn cancelling_the_guarded_save_picker_keeps_the_detached_pane() {
    let mut controller = scratch_controller("detached_save_picker_cancel");
    open_mantis64_tab(&mut controller, "detached_save_picker_cancel", 3);
    assert!(controller.start_fuse());
    settle_all(&mut controller);
    controller.undock_requested(PaneSource::Frame);
    let events = record_events(&mut controller);
    controller.window_close();
    assert!(controller.pending_quit_copy().is_some());
    assert!(!controller.close_guard_secondary_pressed(|_| None));
    assert!(controller.pending_quit_copy().is_none());
    assert_eq!(controller.detached_pane(), Some(PaneSource::Frame));
    assert!(!events.lock().unwrap().iter().any(|event| matches!(
        event,
        ShellEvent::DetachedWindowCloseRequested | ShellEvent::WindowCloseRequested
    )));
}

#[test]
fn failed_guarded_quit_save_keeps_the_detached_pane() {
    let mut controller = scratch_controller("detached_failed_quit_save");
    open_mantis64_tab(&mut controller, "detached_failed_quit_save", 3);
    assert!(controller.start_fuse());
    settle_all(&mut controller);
    controller.undock_requested(PaneSource::Composite);
    let events = record_events(&mut controller);
    controller.window_close();
    let absent = common::tree("detached_failed_quit_save").join("absent/x.ffp");
    assert!(!controller.close_guard_secondary_pressed(|_| Some(absent.clone())));
    assert!(controller.detached_pane().is_some());
    let events = events.lock().unwrap();
    assert!(!events.contains(&ShellEvent::DetachedWindowCloseRequested));
    assert!(!events.contains(&ShellEvent::WindowCloseRequested));
}

#[test]
fn detached_geometry_updates_independently_and_rejects_invalid_sizes() {
    let mut controller = scratch_controller("independent_detached_geometry");
    open_mantis64_tab(&mut controller, "independent_detached_geometry", 3);
    let left = PaneRect {
        x: 16.0,
        y: 92.0,
        width: 400.0,
        height: 800.0,
        scale_factor: 1.0,
    };
    let right = PaneRect {
        x: 432.0,
        y: 92.0,
        width: 900.0,
        height: 500.0,
        scale_factor: 1.0,
    };
    controller.set_pane_geometry(left, right);
    let before = controller.plane_draw().unwrap();

    for width in [f32::NAN, 0.0, -1.0, f32::INFINITY] {
        controller.set_pane_geometry_for(
            PaneSource::Composite,
            PaneRect {
                x: 0.0,
                y: 0.0,
                width,
                height: 600.0,
                scale_factor: 1.0,
            },
        );
        assert_eq!(controller.plane_draw().unwrap(), before);
    }

    let detached = PaneRect {
        x: 0.0,
        y: 0.0,
        width: 820.0,
        height: 600.0,
        scale_factor: 1.0,
    };
    controller.set_pane_geometry_for(PaneSource::Composite, detached);
    let frame = controller.frame_draw().unwrap();
    let plane = controller.plane_draw().unwrap();
    assert!(frame.dst.2 <= left.width && frame.dst.3 <= left.height);
    assert!(plane.dst.2 <= detached.width && plane.dst.3 <= detached.height);
}

#[test]
fn main_resize_keeps_each_detached_panes_last_geometry() {
    for detached in [PaneSource::Frame, PaneSource::Composite] {
        let mut controller = scratch_controller(&format!("preserve_detached_{detached:?}"));
        open_mantis64_tab(
            &mut controller,
            &format!("preserve_detached_{detached:?}"),
            3,
        );
        let narrow = PaneRect {
            x: 0.0,
            y: 0.0,
            width: 80.0,
            height: 80.0,
            scale_factor: 1.0,
        };
        let roomy = PaneRect {
            x: 100.0,
            y: 0.0,
            width: 400.0,
            height: 400.0,
            scale_factor: 1.0,
        };
        let (left, right) = match detached {
            PaneSource::Frame => (narrow, roomy),
            PaneSource::Composite => (roomy, narrow),
        };
        controller.set_pane_geometry(left, right);
        controller.undock_requested(detached);
        assert_eq!(controller.detached_pane(), Some(detached));

        let replacement = PaneRect {
            x: 0.0,
            y: 0.0,
            width: 1_000.0,
            height: 1_000.0,
            scale_factor: 1.0,
        };
        let resized_main = PaneRect {
            x: 0.0,
            y: 0.0,
            width: 200.0,
            height: 200.0,
            scale_factor: 1.0,
        };
        let (left, right) = match detached {
            PaneSource::Frame => (replacement, resized_main),
            PaneSource::Composite => (resized_main, replacement),
        };
        controller.set_pane_geometry(left, right);
        assert_eq!(controller.detached_pane(), Some(detached));

        let draw = match detached {
            PaneSource::Frame => controller.frame_draw().unwrap(),
            PaneSource::Composite => controller.plane_draw().unwrap(),
        };
        assert!(
            draw.dst.2 <= narrow.width,
            "main resize replaced {detached:?} geometry: {draw:?}"
        );
    }
}

#[test]
fn detached_side_survives_resize_and_valid_mode_switches() {
    let mut controller = scratch_controller("detached_mode_switch");
    open_fused_tab(&mut controller, "detached_mode_switch", 3);
    let left = PaneRect {
        x: 0.0,
        y: 0.0,
        width: 200.0,
        height: 300.0,
        scale_factor: 1.0,
    };
    let right = PaneRect {
        x: 220.0,
        y: 0.0,
        width: 400.0,
        height: 250.0,
        scale_factor: 1.0,
    };
    controller.set_pane_geometry(left, right);
    controller.undock_requested(PaneSource::Frame);
    controller.set_pane_geometry(
        PaneRect {
            width: 900.0,
            height: 900.0,
            ..left
        },
        right,
    );
    assert_eq!(controller.detached_pane(), Some(PaneSource::Frame));
    assert!(controller.set_mode(ShellMode::Editor));
    assert_eq!(controller.detached_pane(), Some(PaneSource::Frame));
    assert!(controller.set_mode(ShellMode::Stacking));
    assert_eq!(controller.detached_pane(), Some(PaneSource::Frame));
}

#[test]
fn side_geometry_arrives_before_open_in_either_order() {
    for (first, second) in [
        (PaneSource::Frame, PaneSource::Composite),
        (PaneSource::Composite, PaneSource::Frame),
    ] {
        let name = format!("geometry_order_{first:?}");
        let mut controller = scratch_controller(&name);
        let frame = PaneRect {
            x: 0.0,
            y: 0.0,
            width: 180.0,
            height: 320.0,
            scale_factor: 1.0,
        };
        let composite = PaneRect {
            x: 0.0,
            y: 0.0,
            width: 320.0,
            height: 180.0,
            scale_factor: 1.0,
        };
        let rect = |side| match side {
            PaneSource::Frame => frame,
            PaneSource::Composite => composite,
        };
        controller.set_pane_geometry_for(first, rect(first));
        assert!(controller.frame_draw().is_none());
        controller.set_pane_geometry_for(second, rect(second));
        assert!(controller.frame_draw().is_none());

        open_mantis64_tab(&mut controller, &name, 3);
        controller.fit_if_unfitted();
        assert!(controller.frame_draw().is_some());
        assert!(controller.plane_draw().is_some());
    }
}

#[test]
fn detached_input_uses_its_own_local_coordinates() {
    let mut controller = scratch_controller("detached_local_input");
    open_mantis64_tab(&mut controller, "detached_local_input", 3);
    controller.set_pane_geometry(
        PaneRect {
            x: 16.0,
            y: 92.0,
            width: 40.0,
            height: 40.0,
            scale_factor: 1.0,
        },
        PaneRect {
            x: 0.0,
            y: 0.0,
            width: 50.0,
            height: 50.0,
            scale_factor: 1.0,
        },
    );
    let fitted = controller.zoom_readout();
    controller.wheel_for_pane(
        PaneSource::Composite,
        0.0,
        60.0,
        25.0,
        25.0,
        Modifiers::NONE,
    );
    controller.wheel_for_pane(
        PaneSource::Composite,
        0.0,
        60.0,
        25.0,
        25.0,
        Modifiers::NONE,
    );
    controller.wheel_for_pane(
        PaneSource::Composite,
        0.0,
        60.0,
        25.0,
        25.0,
        Modifiers::NONE,
    );
    assert_ne!(controller.zoom_readout(), fitted);
    let before_pan = controller.plane_draw().unwrap();
    controller.pointer_for_pane(
        PaneSource::Composite,
        PointerKind::Down,
        Button::Middle,
        25.0,
        25.0,
        NO_MODS,
    );
    controller.pointer_moved_for_pane(PaneSource::Composite, -75.0, -75.0);
    controller.pointer_for_pane(
        PaneSource::Composite,
        PointerKind::Up,
        Button::Middle,
        -75.0,
        -75.0,
        NO_MODS,
    );
    assert_ne!(controller.plane_draw().unwrap().dst, before_pan.dst);
}

#[test]
fn detached_pan_uses_the_input_table_and_modal_guard() {
    let mut controller = scratch_controller("detached_pan_modal_guard");
    open_mantis64_tab(&mut controller, "detached_pan_modal_guard", 3);
    let pane = PaneRect {
        x: 0.0,
        y: 0.0,
        width: 80.0,
        height: 80.0,
        scale_factor: 1.0,
    };
    controller.set_pane_geometry(pane, pane);
    for _ in 0..3 {
        controller.wheel_for_pane(PaneSource::Composite, 0.0, 60.0, 40.0, 40.0, NO_MODS);
    }
    let before = controller.plane_draw().unwrap();
    controller.set_align_algorithm("");
    assert!(!controller.start_fuse());
    assert!(controller.canvas_blocked());

    controller.pointer_for_pane(
        PaneSource::Composite,
        PointerKind::Down,
        Button::Middle,
        40.0,
        40.0,
        NO_MODS,
    );
    controller.pointer_moved_for_pane(PaneSource::Composite, 0.0, 0.0);
    controller.pointer_for_pane(
        PaneSource::Composite,
        PointerKind::Up,
        Button::Middle,
        0.0,
        0.0,
        NO_MODS,
    );
    assert_eq!(controller.plane_draw().unwrap(), before);
}

#[test]
fn detached_drag_ignores_another_windows_move_and_release() {
    let mut controller = scratch_controller("detached_cross_window_drag");
    open_mantis64_tab(&mut controller, "detached_cross_window_drag", 3);
    let pane = PaneRect {
        x: 0.0,
        y: 0.0,
        width: 80.0,
        height: 80.0,
        scale_factor: 1.0,
    };
    controller.set_pane_geometry(pane, pane);
    for _ in 0..3 {
        controller.wheel_for_pane(PaneSource::Composite, 0.0, 60.0, 40.0, 40.0, NO_MODS);
    }
    let before = controller.plane_draw().unwrap();
    controller.pointer_for_pane(
        PaneSource::Composite,
        PointerKind::Down,
        Button::Middle,
        40.0,
        40.0,
        NO_MODS,
    );
    controller.pointer_moved(0.0, 0.0);
    controller.pointer(PointerKind::Up, Button::Middle, 0.0, 0.0, NO_MODS);
    controller.pointer_moved_for_pane(PaneSource::Composite, 0.0, 0.0);
    assert_ne!(controller.plane_draw().unwrap().dst, before.dst);
    controller.pointer_for_pane(
        PaneSource::Composite,
        PointerKind::Up,
        Button::Middle,
        0.0,
        0.0,
        NO_MODS,
    );
}

#[test]
fn main_input_maps_through_the_hit_panes_rect_when_local_origins_overlap() {
    let (mut controller, _) = open_editor("main_input_skips_detached");
    let overlap = PaneRect {
        x: 0.0,
        y: 0.0,
        width: 300.0,
        height: 180.0,
        scale_factor: 1.0,
    };
    controller.set_pane_geometry(overlap, overlap);

    controller.undock_requested(PaneSource::Frame);
    let draw = controller.plane_draw().unwrap();
    let point = (
        draw.dst.0 + (20.5 - draw.src.0 as f32) * draw.dst.2 / draw.src.2 as f32,
        draw.dst.1 + (20.5 - draw.src.1 as f32) * draw.dst.3 / draw.src.3 as f32,
    );
    controller.pointer(PointerKind::Down, Button::Left, point.0, point.1, NO_MODS);
    controller.pointer(PointerKind::Up, Button::Left, point.0, point.1, NO_MODS);
    assert!(matches!(
        ops(&controller).as_slice(),
        [Op::BrushStroke { .. }]
    ));

    controller.undocked_window_closed(PaneSource::Frame);
    controller.undock_requested(PaneSource::Composite);
    let before = ops(&controller).len();
    controller.pointer(PointerKind::Down, Button::Left, point.0, point.1, NO_MODS);
    controller.pointer(PointerKind::Up, Button::Left, point.0, point.1, NO_MODS);
    // The rects are identical, so the left pane's press maps to the same
    // source point and paints.
    assert_eq!(ops(&controller).len(), before + 1);
}

#[test]
fn editor_paints_from_an_unequal_detached_composite_pane() {
    let (mut controller, _) = open_editor("unequal_detached_editor_paint");
    controller.set_pane_geometry(
        PaneRect {
            x: 16.0,
            y: 92.0,
            width: 180.0,
            height: 320.0,
            scale_factor: 1.0,
        },
        PaneRect {
            x: 0.0,
            y: 0.0,
            width: 300.0,
            height: 180.0,
            scale_factor: 1.0,
        },
    );
    let draw = controller.plane_draw().unwrap();
    let local = |x: f32, y: f32| {
        (
            draw.dst.0 + (x - draw.src.0 as f32 + 0.5) * draw.dst.2 / draw.src.2 as f32,
            draw.dst.1 + (y - draw.src.1 as f32 + 0.5) * draw.dst.3 / draw.src.3 as f32,
        )
    };
    let start = local(20.0, 20.0);
    let end = local(30.0, 25.0);
    controller.pointer_for_pane(
        PaneSource::Composite,
        PointerKind::Down,
        Button::Left,
        start.0,
        start.1,
        NO_MODS,
    );
    controller.pointer_moved_for_pane(PaneSource::Composite, end.0, end.1);
    controller.pointer_for_pane(
        PaneSource::Composite,
        PointerKind::Up,
        Button::Left,
        end.0,
        end.1,
        NO_MODS,
    );
    assert!(matches!(
        ops(&controller).as_slice(),
        [Op::BrushStroke { path, .. }]
            if path.first().is_some_and(|point| point.x == 20 && point.y == 20)
    ));
}

#[test]
fn unequal_composite_pipette_reads_the_exact_projected_source_index() {
    let (mut controller, _) = open_editor("unequal_composite_pipette");
    let left = PaneRect {
        x: 0.0,
        y: 0.0,
        width: 180.0,
        height: 320.0,
        scale_factor: 1.0,
    };
    let right = PaneRect {
        x: 0.0,
        y: 0.0,
        width: 300.0,
        height: 180.0,
        scale_factor: 1.0,
    };
    controller.set_pane_geometry(left, right);
    let map = map_rect(&controller);
    let zmap = controller.held_checkpoints().last().unwrap().zmap.clone();
    let values = read_whole_zmap(&zmap);
    let current = controller.brush_source().unwrap();
    let (x, y, expected) = (0..map.height)
        .flat_map(|y| (0..map.width).map(move |x| (x, y)))
        .find_map(|(x, y)| {
            let source = values[(y * map.width + x) as usize];
            (source != current && source != NO_SOURCE).then_some((x, y, source))
        })
        .expect("the fused map names a second source");
    let draw = controller.plane_draw().unwrap();
    let local = (
        draw.dst.0 + (x as f32 + 0.5 - draw.src.0 as f32) * draw.dst.2 / draw.src.2 as f32,
        draw.dst.1 + (y as f32 + 0.5 - draw.src.1 as f32) * draw.dst.3 / draw.src.3 as f32,
    );
    controller.select_function(FunctionId::Pipette);
    controller.pointer_for_pane(
        PaneSource::Composite,
        PointerKind::Down,
        Button::Left,
        local.0,
        local.1,
        NO_MODS,
    );
    controller.pointer_for_pane(
        PaneSource::Composite,
        PointerKind::Up,
        Button::Left,
        local.0,
        local.1,
        NO_MODS,
    );
    assert_eq!(controller.brush_source(), Some(expected));
}

#[test]
fn editor_requires_a_real_unequal_composite_hit_before_painting() {
    let (mut controller, _) = open_editor("unequal_composite_hit_test");
    let left = PaneRect {
        x: 0.0,
        y: 0.0,
        width: 180.0,
        height: 320.0,
        scale_factor: 1.0,
    };
    let right = PaneRect {
        x: 200.0,
        y: 0.0,
        width: 300.0,
        height: 180.0,
        scale_factor: 1.0,
    };
    controller.set_pane_geometry(left, right);

    for outside in [(190.0, 20.0), (510.0, 20.0)] {
        controller.pointer(
            PointerKind::Down,
            Button::Left,
            outside.0,
            outside.1,
            NO_MODS,
        );
        controller.pointer(PointerKind::Up, Button::Left, outside.0, outside.1, NO_MODS);
    }
    assert!(ops(&controller).is_empty(), "gutter/outside must not paint");

    let draw = controller.plane_draw().unwrap();
    let point = (
        right.x + draw.dst.0 + (20.5 - draw.src.0 as f32) * draw.dst.2 / draw.src.2 as f32,
        right.y + draw.dst.1 + (20.5 - draw.src.1 as f32) * draw.dst.3 / draw.src.3 as f32,
    );
    controller.pointer(PointerKind::Down, Button::Left, point.0, point.1, NO_MODS);
    controller.pointer(PointerKind::Up, Button::Left, point.0, point.1, NO_MODS);
    assert!(matches!(
        ops(&controller).as_slice(),
        [Op::BrushStroke { path, .. }]
            if path.first().is_some_and(|point| point.x == 20 && point.y == 20)
    ));
}

/// The Input map scrollbar thumb's `(top, height)` for a scroll offset, the
/// same formula `FFScrollbar` draws with.
fn input_map_thumb(offset: f32, content_height: f32, viewport_height: f32) -> (f32, f32) {
    (
        offset * viewport_height / content_height,
        (viewport_height * viewport_height / content_height).max(16.0),
    )
}

fn assert_offset(actual: Option<f32>, expected: f32, what: &str) {
    let actual = actual.unwrap_or_else(|| panic!("{what}: expected an offset, got None"));
    assert!(
        (actual - expected).abs() < 1e-3,
        "{what}: offset {actual}, expected {expected}"
    );
}

/// A press on the Input map thumb grabs it where it is drawn (no jump), and
/// the drag that follows moves the table by the dragged distance scaled by
/// content over viewport height; a release ends the drag.
#[test]
fn input_map_scrollbar_drag_tracks_the_thumb() {
    for (content_height, viewport_height, start) in [(930.0, 460.0, 0.0), (2000.0, 300.0, 500.0)] {
        let mut controller = AppController::new();
        let (top, height) = input_map_thumb(start, content_height, viewport_height);
        let press = top + height / 2.0;
        assert_eq!(
            controller.input_map_scrollbar_pointer(
                PointerKind::Down,
                press,
                -start,
                content_height,
                viewport_height
            ),
            None,
            "{content_height}/{viewport_height}: a thumb press must not jump"
        );
        assert_offset(
            controller.flickable_scrollbar_dragged(press + 40.0, content_height, viewport_height),
            start + 40.0 * content_height / viewport_height,
            "drag",
        );
        assert_eq!(
            controller.input_map_scrollbar_pointer(
                PointerKind::Up,
                press + 40.0,
                -start,
                content_height,
                viewport_height
            ),
            None
        );
        assert_eq!(
            controller.flickable_scrollbar_dragged(press + 80.0, content_height, viewport_height),
            None,
            "a drag after the release must not scroll"
        );
    }
}

/// A press on the bare track centres the thumb on the press and grabs its
/// centre, so the drag that follows moves it from there.
#[test]
fn input_map_scrollbar_track_press_jumps() {
    let (content_height, viewport_height) = (930.0, 460.0);
    let max = content_height - viewport_height;
    for (start, press) in [(0.0, 300.0), (max, 150.0)] {
        let mut controller = AppController::new();
        let (_, height) = input_map_thumb(start, content_height, viewport_height);
        let expected = (press - height / 2.0) * content_height / viewport_height;
        assert_offset(
            controller.input_map_scrollbar_pointer(
                PointerKind::Down,
                press,
                -start,
                content_height,
                viewport_height,
            ),
            expected,
            "track press",
        );
        assert_offset(
            controller.flickable_scrollbar_dragged(press + 10.0, content_height, viewport_height),
            expected + 10.0 * content_height / viewport_height,
            "drag after the track press",
        );
    }
}

/// A drag past either end of the track clamps the offset to the table's
/// range, and a table that fits the tab neither jumps nor grabs.
#[test]
fn input_map_scrollbar_drag_clamps() {
    let (content_height, viewport_height) = (930.0, 460.0);
    let mut controller = AppController::new();
    let (_, height) = input_map_thumb(0.0, content_height, viewport_height);
    controller.input_map_scrollbar_pointer(
        PointerKind::Down,
        height / 2.0,
        0.0,
        content_height,
        viewport_height,
    );
    assert_offset(
        controller.flickable_scrollbar_dragged(-500.0, content_height, viewport_height),
        0.0,
        "above the track",
    );
    assert_offset(
        controller.flickable_scrollbar_dragged(5000.0, content_height, viewport_height),
        content_height - viewport_height,
        "below the track",
    );

    for fitting in [viewport_height, 300.0] {
        let mut controller = AppController::new();
        assert_eq!(
            controller.input_map_scrollbar_pointer(
                PointerKind::Down,
                10.0,
                0.0,
                fitting,
                viewport_height
            ),
            None,
            "content {fitting}: a press must not scroll"
        );
        assert_eq!(
            controller.flickable_scrollbar_dragged(200.0, fitting, viewport_height),
            None,
            "content {fitting}: a drag must not scroll"
        );
        assert_eq!(
            controller.flickable_scrollbar_dragged(200.0, content_height, viewport_height),
            None,
            "content {fitting}: the press must leave no grab"
        );
    }
}

#[test]
fn maximize_toggle_flips_controller_state_and_carries_it_on_the_event() {
    let mut controller = AppController::new();
    let events: Arc<Mutex<Vec<ShellEvent>>> = Arc::new(Mutex::new(Vec::new()));
    let sink_events = events.clone();
    controller.set_sink(Arc::new(move |event| {
        sink_events.lock().unwrap().push(event)
    }));

    assert!(!controller.maximized(), "must start not maximized");

    controller.window_maximize_toggle();
    assert!(controller.maximized(), "first toggle must maximize");
    assert_eq!(
        events.lock().unwrap().as_slice(),
        [ShellEvent::WindowMaximizeToggled(true)]
    );

    controller.window_maximize_toggle();
    assert!(!controller.maximized(), "second toggle must restore");
    assert_eq!(
        events.lock().unwrap().as_slice(),
        [
            ShellEvent::WindowMaximizeToggled(true),
            ShellEvent::WindowMaximizeToggled(false),
        ]
    );
}

#[test]
fn controller_state_is_send_and_sync() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<AppController>();
}

// --- Background loads: the event sequence, the tick contract, the dropped
// second request, and the thumbnail decode's own thread. ------------------

use focusforge_gui::{OpenAs, OpenOutcome, job};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use common::{copy_frame, tree};

fn install_load_sink(controller: &mut AppController) -> Arc<Mutex<Vec<ShellEvent>>> {
    let events: Arc<Mutex<Vec<ShellEvent>>> = Arc::new(Mutex::new(Vec::new()));
    let sink_events = events.clone();
    controller.set_sink(Arc::new(move |event| {
        sink_events.lock().unwrap().push(event)
    }));
    events
}

/// A load returns before the worker has done anything, and only
/// [`AppController::settle_open`] applies its result -- true for every entry
/// shape: an unambiguous folder, a saved `.ffp`, and a multi-file drop.
#[test]
fn open_paths_returns_before_the_load_completes_and_lands_only_after_settle() {
    let folder = tree("controller_shape_folder");
    copy_frame(&folder, "00.tif", 0);
    copy_frame(&folder, "01.tif", 1);

    let project_dir = tree("controller_shape_project");
    let project_path = {
        use focusforge_core::io::{Rect, TiffSpec, TiffWriter};
        use focusforge_core::params::ParamValues;
        use focusforge_core::project::{Metrics, SealRequest, seal};
        use focusforge_core::zmap::{ZMapInfo, ZMapWriter};

        let composite = project_dir.join("composite.tif");
        let zmap = project_dir.join("zmap.tif");
        let full = Rect::new(0, 0, 4, 4);
        let mut writer = TiffWriter::create(
            &composite,
            TiffSpec {
                width: 4,
                height: 4,
                samples_per_pixel: 3,
                description: Some("staged".to_string()),
            },
        )
        .unwrap();
        writer.write_tile(full, &[0u16; 4 * 4 * 3]).unwrap();
        writer.finish().unwrap();
        let mut map = ZMapWriter::create(&zmap, ZMapInfo::new(4, 4, 1).unwrap()).unwrap();
        map.write_tile(full, &[0u16; 4 * 4]).unwrap();
        map.finish().unwrap();
        let project_path = project_dir.join("test.ffp");
        seal(SealRequest {
            project_path: &project_path,
            staged_composite: &composite,
            staged_zmap: &zmap,
            sources: &[],
            algorithm: "laplacian",
            params: &ParamValues::new(),
            align: None,
            registration: focusforge_core::align::Registration::default(),
            composite_description: "staged".to_string(),
            label: None,
            metrics: Metrics::default(),
        })
        .unwrap();
        project_path
    };

    let frames_dir = tree("controller_shape_frames");
    copy_frame(&frames_dir, "00.tif", 0);
    copy_frame(&frames_dir, "01.tif", 1);
    let frame_paths = vec![frames_dir.join("00.tif"), frames_dir.join("01.tif")];

    for paths in [vec![folder], vec![project_path], frame_paths] {
        let mut controller = AppController::new();
        let handle = controller
            .open_paths(&paths)
            .expect("classifiable paths must start a load");
        assert!(
            controller.project_tabs().is_empty(),
            "no tab before the worker has even joined"
        );
        assert!(controller.pending_question().is_none());
        assert!(controller.last_refusal().is_none());

        handle.join().expect("the worker must not panic");
        assert!(
            controller.project_tabs().is_empty(),
            "no tab lands until settle_open is called, even after the worker finished"
        );

        let outcome = controller.settle_open();
        assert!(matches!(outcome, Some(OpenOutcome::Opened(_))));
        assert_eq!(controller.project_tabs().len(), 1);
    }
}

/// Every progress tick carries `frames_read` of the tree's real `frame_total`
/// (never the fixture's own), reads climb monotonically to completion, and
/// none follows [`ShellEvent::LoadReady`]. The [`job::POLL`] spacing floor is
/// checked between any ticks beyond the two every load guarantees (the first,
/// unconditional one and the completion one, which always reports regardless
/// of timing).
#[test]
fn load_progress_ticks_report_frames_of_the_real_total_and_never_after_ready() {
    let two_subfolders = tree("controller_tick_two_subfolders");
    copy_frame(&two_subfolders.join("subject-a"), "00.tif", 0);
    copy_frame(&two_subfolders.join("subject-a"), "01.tif", 1);
    copy_frame(&two_subfolders.join("subject-a"), "02.tif", 2);
    // Four distinct frames are the count claim, and mantis-64 has three.
    common::copy_frame_from("mantis-512", &two_subfolders.join("subject-b"), "00.tif", 3);

    let mantis_512 = common::workspace_root().join("fixtures").join("mantis-512");

    for (label, root, expected_total) in [
        ("two_subfolder_tree", two_subfolders, 4usize),
        ("mantis_512_fixture", mantis_512, 8usize),
    ] {
        let mut controller = AppController::new();
        let timed_events: Arc<Mutex<Vec<(Instant, ShellEvent)>>> = Arc::new(Mutex::new(Vec::new()));
        let sink_events = timed_events.clone();
        controller.set_sink(Arc::new(move |event| {
            sink_events.lock().unwrap().push((Instant::now(), event))
        }));

        let handle = controller.open_paths(&[root]).expect("a load must start");
        handle.join().unwrap();
        controller.settle_open();

        let got = timed_events.lock().unwrap().clone();
        assert_eq!(
            got.first().map(|(_, e)| e),
            Some(&ShellEvent::LoadStarted),
            "{label}: must start with LoadStarted"
        );
        let ready_pos = got
            .iter()
            .position(|(_, e)| matches!(e, ShellEvent::LoadReady))
            .unwrap_or_else(|| panic!("{label}: LoadReady must be raised"));
        assert!(
            !got[ready_pos + 1..]
                .iter()
                .any(|(_, e)| matches!(e, ShellEvent::LoadProgress { .. })),
            "{label}: no tick after LoadReady"
        );

        let ticks: Vec<(Instant, u32, u32)> = got[..ready_pos]
            .iter()
            .filter_map(|(t, e)| match e {
                ShellEvent::LoadProgress {
                    frames_read,
                    frame_total,
                } => Some((*t, *frames_read, *frame_total)),
                _ => None,
            })
            .collect();
        assert!(
            !ticks.is_empty(),
            "{label}: at least one tick between start and the settle marker"
        );
        for &(_, _, total) in &ticks {
            assert_eq!(
                total as usize, expected_total,
                "{label}: frame_total must equal the tree's own frame count"
            );
        }
        for w in ticks.windows(2) {
            assert!(
                w[1].1 >= w[0].1,
                "{label}: frames_read must never go backwards"
            );
        }
        assert_eq!(
            ticks.last().unwrap().1 as usize,
            expected_total,
            "{label}: the last tick before settle must report full completion"
        );

        // The spacing floor: skip the final pair, since the completion tick
        // always reports immediately once the last frame is read, whatever
        // the elapsed time since the previous one.
        if ticks.len() > 2 {
            for w in ticks[..ticks.len() - 1].windows(2) {
                assert!(
                    w[1].0.duration_since(w[0].0) >= job::POLL,
                    "{label}: two non-terminal ticks arrived less than the poll interval apart"
                );
            }
        }
    }
}

/// All three terminations arrive as exactly one of `ProjectsChanged` /
/// `QuestionRaised` / `EntryRefused`, each preceded by exactly one
/// `LoadStarted` and one `LoadReady`, and each leaves the load no longer
/// in flight.
#[test]
fn every_termination_carries_one_start_one_ready_and_its_own_event() {
    let opened_root = tree("controller_term_opened");
    copy_frame(&opened_root, "00.tif", 0);
    copy_frame(&opened_root, "01.tif", 1);

    let question_root = tree("controller_term_question");
    copy_frame(&question_root.join("subject-a"), "00.tif", 0);
    copy_frame(&question_root.join("subject-b"), "00.tif", 1);

    let refused_root = tree("controller_term_refused");

    for (label, root) in [
        ("opened", opened_root),
        ("question", question_root),
        ("refused", refused_root),
    ] {
        let mut controller = AppController::new();
        let events = install_load_sink(&mut controller);

        let handle = controller.open_paths(&[root]).expect("a load must start");
        handle.join().unwrap();
        assert!(
            controller.load_in_flight(),
            "{label}: still in flight until settle_open is called"
        );
        controller.settle_open();
        assert!(
            !controller.load_in_flight(),
            "{label}: settle_open must clear the in-flight flag"
        );

        let got = events.lock().unwrap().clone();
        assert_eq!(
            got.iter()
                .filter(|e| **e == ShellEvent::LoadStarted)
                .count(),
            1,
            "{label}: exactly one LoadStarted, got {got:?}"
        );
        assert_eq!(
            got.iter()
                .filter(|e| matches!(e, ShellEvent::LoadReady))
                .count(),
            1,
            "{label}: exactly one LoadReady, got {got:?}"
        );
        let terminations = got
            .iter()
            .filter(|e| {
                matches!(
                    e,
                    ShellEvent::ProjectsChanged
                        | ShellEvent::QuestionRaised(_)
                        | ShellEvent::EntryRefused
                )
            })
            .count();
        assert_eq!(
            terminations, 1,
            "{label}: exactly one termination event, got {got:?}"
        );
    }
}

/// A second open request while one is in flight starts no second worker and
/// is dropped outright: the call reports that nothing started, exactly one
/// `LoadStarted` is seen, and the first load's own outcome is what settles.
#[test]
fn a_second_open_while_one_is_in_flight_is_dropped() {
    let first = tree("controller_dropped_first");
    copy_frame(&first, "00.tif", 0);
    let second = tree("controller_dropped_second");
    copy_frame(&second, "00.tif", 1);

    let mut controller = AppController::new();
    let events = install_load_sink(&mut controller);

    let handle = controller
        .open_paths(&[first])
        .expect("the first load must start");
    let dropped = controller.open_paths(&[second]);
    assert!(
        dropped.is_none(),
        "a second open while one is in flight must start nothing"
    );

    handle.join().unwrap();
    let outcome = controller.settle_open();
    assert!(
        matches!(outcome, Some(OpenOutcome::Opened(_))),
        "the settled outcome must be the first load's own"
    );

    let starts = events
        .lock()
        .unwrap()
        .iter()
        .filter(|e| **e == ShellEvent::LoadStarted)
        .count();
    assert_eq!(starts, 1, "exactly one LoadStarted must ever be seen");
}

/// Writes a small RGB frame at `path` and returns the length of its
/// header, so a test can later cut the frame back to a file whose pixels no
/// decode can read.
fn frame_with_header_len(path: &std::path::Path) -> usize {
    use focusforge_core::io::{TiffSpec, TiffWriter};

    let size = 64u32;
    let mut writer = TiffWriter::create(
        path,
        TiffSpec {
            width: size,
            height: size,
            samples_per_pixel: 3,
            description: None,
        },
    )
    .unwrap();
    let header_len = fs::metadata(path).unwrap().len() as usize;
    let samples: Vec<u16> = (0..size * size * 3).map(|i| (i * 97) as u16).collect();
    writer
        .write_tile(Rect::new(0, 0, size, size), &samples)
        .unwrap();
    writer.finish().unwrap();
    header_len
}

/// Asserts every open card carries a picture and no thumbnail decode was
/// started for any of them -- what `settle_open` leaves behind when it only
/// assembles tabs from pictures the worker already decoded.
fn assert_settled_with_worker_pictures(controller: &mut AppController, tabs: usize) {
    let cards = controller.project_cards();
    assert_eq!(cards.len(), tabs);
    assert!(
        cards.iter().all(|card| card.picture.is_some()),
        "the pixels were cut before settle_open: only the worker could have decoded them"
    );
    assert!(
        !controller.take_thumbnails_started(),
        "settle_open must not hand the decode to a later thumbnail worker"
    );
}

/// A freshly opened tab's thumbnail is decoded on the load worker,
/// alongside the header walk, and `settle_open` only assembles the tab from
/// it. The frame's pixels are cut away after the worker joins and before
/// `settle_open` runs, so a decode there (or one it starts) finds nothing
/// to read and leaves the card without a picture.
#[test]
fn thumbnail_decode_runs_on_the_worker_not_on_settle() {
    let root = tree("controller_thumbnail_worker");
    let frame = root.join("00.tif");
    let header_len = frame_with_header_len(&frame);

    let mut controller = AppController::new();
    let handle = controller.open_paths(&[root]).expect("a load must start");
    handle.join().unwrap();

    let bytes = fs::read(&frame).unwrap();
    fs::write(&frame, &bytes[..header_len]).unwrap();

    let outcome = controller.settle_open();
    assert!(matches!(outcome, Some(OpenOutcome::Opened(_))));
    assert_settled_with_worker_pictures(&mut controller, 1);
}

/// The same proof, for the path that opens tabs from an answered grouping
/// question rather than directly from `open_paths`.
#[test]
fn answer_question_thumbnail_decode_runs_on_the_worker_not_on_settle() {
    let root = tree("controller_question_thumbnail_worker");
    let mut frames = Vec::new();
    for subject in ["subject-a", "subject-b"] {
        let dir = root.join(subject);
        fs::create_dir_all(&dir).unwrap();
        let frame = dir.join("00.tif");
        let header_len = frame_with_header_len(&frame);
        frames.push((frame, header_len));
    }

    let mut controller = AppController::new();
    let handle = controller.open_paths(&[root]).expect("a load must start");
    handle.join().unwrap();
    assert!(matches!(
        controller.settle_open(),
        Some(OpenOutcome::Question(..))
    ));

    let handle = controller
        .answer_question(OpenAs::NProjects)
        .expect("answering the question must start a load");
    handle.join().unwrap();

    for (frame, header_len) in &frames {
        let bytes = fs::read(frame).unwrap();
        fs::write(frame, &bytes[..*header_len]).unwrap();
    }

    let outcome = controller.settle_open();
    assert!(matches!(outcome, Some(OpenOutcome::Opened(_))));
    assert_settled_with_worker_pictures(&mut controller, 2);
}

/// A worker's own failed thumbnail decode must not be retried in
/// `settle_open`. The frame is truncated to just its header/IFD while the
/// worker runs, so its decode fails; only after `handle.join()` is it
/// repaired to a complete file, which a retry would decode successfully.
#[test]
fn a_failed_worker_thumbnail_decode_is_not_retried_on_settle() {
    use focusforge_core::io::{Rect, TiffSpec, TiffWriter};

    let root = tree("controller_thumbnail_failure");
    let size = 64u32;
    let frame = root.join("00.tif");
    let mut writer = TiffWriter::create(
        &frame,
        TiffSpec {
            width: size,
            height: size,
            samples_per_pixel: 3,
            description: None,
        },
    )
    .unwrap();
    let header_len = std::fs::metadata(&frame).unwrap().len() as usize;

    let samples = vec![0u16; (size * size * 3) as usize];
    writer
        .write_tile(Rect::new(0, 0, size, size), &samples)
        .unwrap();
    writer.finish().unwrap();

    let complete_bytes = std::fs::read(&frame).unwrap();
    std::fs::write(&frame, &complete_bytes[..header_len]).unwrap();

    let mut controller = AppController::new();
    let handle = controller.open_paths(&[root]).expect("a load must start");
    handle.join().unwrap();

    // Repaired only now, after the worker's own decode already ran and
    // failed against the truncated file -- a synchronous retry inside
    // `settle_open` would find these bytes and succeed.
    std::fs::write(&frame, &complete_bytes).unwrap();

    let outcome = controller.settle_open();

    assert!(
        matches!(outcome, Some(OpenOutcome::Opened(_))),
        "a header-valid frame with unreadable pixels still opens"
    );
    let cards = controller.project_cards();
    assert_eq!(cards.len(), 1);
    assert!(
        cards[0].picture.is_none(),
        "a retry would succeed against the now-repaired file -- \
         the worker's own failure must be final, never retried"
    );
    controller.toggle_projects_overlay();
    common::settle_thumbnails(&mut controller);
    assert!(
        controller.project_cards()[0].picture.is_none(),
        "opening the overlay must not decode the picture again"
    );
}

/// The card of the last open tab.
fn last_open_card(controller: &AppController) -> focusforge_gui::overlay::CardView {
    controller
        .project_cards()
        .into_iter()
        .rfind(|card| card.kind == "open")
        .expect("an open tab has a card")
}

/// Settles the running fuse without applying its picture.
fn settle_fuse_only(controller: &mut AppController) {
    let start = Instant::now();
    while controller.work_pending() {
        controller.settle_job();
        assert!(start.elapsed() < SETTLE, "the fuse did not settle");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn a_duplicated_tab_gets_its_picture_off_thread() {
    let mut controller = scratch_controller("dup_picture");
    open_fused_tab(&mut controller, "dup_picture", 3);
    assert!(controller.set_mode(ShellMode::Stacking));
    controller.remove_frame(0);
    assert!(controller.new_project_instead());

    assert!(
        last_open_card(&controller).picture.is_none(),
        "the picture is decoded off the UI thread, not while the tab opens"
    );
    common::settle_thumbnails(&mut controller);
    let picture = last_open_card(&controller)
        .picture
        .expect("the settled decode gives the new tab its first frame's picture");
    assert!(picture.rgba.iter().any(|&b| b != 0));
}

#[test]
fn a_fused_checkpoint_picture_is_dropped_for_a_closed_tab() {
    let mut controller = scratch_controller("closed_picture");
    open_mantis64_tab(&mut controller, "closed_picture_a", 2);
    let before = last_open_card(&controller)
        .picture
        .expect("an unfused tab carries its first frame");
    open_mantis64_tab(&mut controller, "closed_picture_b", 3);
    assert!(controller.start_fuse());
    settle_fuse_only(&mut controller);

    controller.close_project(1);
    common::settle_thumbnails(&mut controller);
    assert_eq!(controller.project_tabs().len(), 1);
    assert_eq!(
        last_open_card(&controller).picture.as_deref(),
        Some(&*before),
        "the closed tab's picture must not land on the remaining one"
    );
}

#[test]
fn an_older_picture_never_replaces_a_newer_one() {
    let fused_picture = |name: &str, frames: usize| {
        let mut controller = scratch_controller(name);
        open_fused_tab(&mut controller, name, frames);
        common::settle_thumbnails(&mut controller);
        last_open_card(&controller)
            .picture
            .expect("a fused tab has a picture")
    };
    let first = fused_picture("older_picture_first", 3);
    let second = fused_picture("older_picture_second", 2);
    assert_ne!(first.rgba, second.rgba, "the two fuses must look different");

    let mut controller = scratch_controller("older_picture");
    open_mantis64_tab(&mut controller, "older_picture", 3);
    // The reference pictures above are fused without gains; fuse the same way.
    controller.set_param_value(
        "prepare",
        "equalize",
        focusforge_core::params::ParamValue::Bool(false),
    );
    assert!(controller.start_fuse());
    settle_fuse_only(&mut controller);
    assert!(controller.set_mode(ShellMode::Stacking));
    controller.toggle_frame_excluded(2);
    assert!(controller.start_fuse());
    settle_fuse_only(&mut controller);

    common::settle_thumbnails(&mut controller);
    assert_eq!(
        last_open_card(&controller).picture.as_deref(),
        Some(&*second),
        "the newer fuse's picture must win whatever order the decodes finish in"
    );
}

// --- Diagnostics: manifest, write, destination, marking -------------------

use focusforge_gui::diagnostics::{DiagnosticsStatus, size_text};

/// A data directory: a live log and a rotated log numbered above it, and a
/// crash directory holding one minidump with no sibling report.
fn seed_diagnostics_dir(root: &Path) -> std::path::PathBuf {
    let data = root.join("focusforge");
    fs::create_dir_all(data.join("logs")).unwrap();
    fs::create_dir_all(data.join("crashes")).unwrap();
    fs::write(
        data.join("logs/focusforge.jsonl"),
        "{\"message\":\"live\"}\n",
    )
    .unwrap();
    fs::write(
        data.join("logs/focusforge.2.jsonl"),
        "{\"message\":\"rotated\"}\n",
    )
    .unwrap();
    fs::write(
        data.join("crashes/20260918T010203Z-focusforge-gui-1.dmp"),
        b"MDMP",
    )
    .unwrap();
    data
}

/// A data directory holding one panic report (no dump) and one native
/// crash (metadata plus dump), for the marking test.
fn seed_two_crashes(root: &Path) -> std::path::PathBuf {
    let data = root.join("focusforge");
    fs::create_dir_all(data.join("crashes")).unwrap();
    fs::write(
        data.join("crashes/20260918T010203Z-focusforge-gui-panic.json"),
        "{\"format\":1,\"payload\":\"boom\"}",
    )
    .unwrap();
    fs::write(
        data.join("crashes/20260918T010204Z-focusforge-gui-native.json"),
        "{\"format\":1,\"minidump\":\"20260918T010204Z-focusforge-gui-native.dmp\"}",
    )
    .unwrap();
    fs::write(
        data.join("crashes/20260918T010204Z-focusforge-gui-native.dmp"),
        b"MDMP",
    )
    .unwrap();
    data
}

/// Runs `controller.start_bundle_write()`, joins it, applies the one
/// `DiagnosticsWriteFinished` event it raises through `sink`, and returns
/// the resulting status -- the same choreography `bridge.rs`'s sink
/// installer performs, minus the `slint::invoke_from_event_loop` hop that
/// needs a running window.
fn run_write(
    controller: &mut AppController,
    events: &Arc<Mutex<Vec<ShellEvent>>>,
) -> DiagnosticsStatus {
    let before = events.lock().unwrap().len();
    controller.start_bundle_write().join().unwrap();
    let got: Vec<ShellEvent> = events.lock().unwrap()[before..]
        .iter()
        .filter(|event| matches!(event, ShellEvent::DiagnosticsWriteFinished(_)))
        .cloned()
        .collect();
    let [ShellEvent::DiagnosticsWriteFinished(status)] = got.as_slice() else {
        panic!("expected exactly one DiagnosticsWriteFinished event, got {got:?}");
    };
    controller.finish_bundle_write(*status);
    *status
}

fn install_recording_sink(controller: &mut AppController) -> Arc<Mutex<Vec<ShellEvent>>> {
    let events: Arc<Mutex<Vec<ShellEvent>>> = Arc::new(Mutex::new(Vec::new()));
    let sink_events = events.clone();
    controller.set_sink(Arc::new(move |event| {
        sink_events.lock().unwrap().push(event)
    }));
    events
}

/// Runs `controller.start_manifest_scan()`, joins it, and applies every
/// `DiagnosticsScanFinished` event the sink recorded since the call started
/// -- there may be more than one when a scan started elsewhere (e.g. by
/// `set_include_minidumps`) is still in flight, but `finish_manifest_scan`'s
/// own generation guard means only the one this call started ever lands in
/// the controller's stored state. Asserts that one was applied.
fn run_scan(controller: &mut AppController, events: &Arc<Mutex<Vec<ShellEvent>>>) {
    let before = events.lock().unwrap().len();
    controller.start_manifest_scan().join().unwrap();
    let got = events.lock().unwrap()[before..].to_vec();
    assert!(
        got.iter()
            .any(|e| matches!(e, ShellEvent::DiagnosticsScanFinished { .. })),
        "expected at least one DiagnosticsScanFinished event, got {got:?}"
    );
    for event in got {
        if let ShellEvent::DiagnosticsScanFinished { generation, scan } = event {
            controller.finish_manifest_scan(generation, scan);
        }
    }
    assert!(
        !controller.diagnostics_view().loading,
        "the scan this call started must match the controller's current generation"
    );
}

#[test]
fn diagnostics_bundle_manifest() {
    let seeded_root = tempfile::tempdir().unwrap();
    let seeded = seed_diagnostics_dir(seeded_root.path());
    let empty_root = tempfile::tempdir().unwrap();
    fs::create_dir_all(empty_root.path().join("focusforge")).unwrap();
    let empty = empty_root.path().join("focusforge");

    for (data_dir, expect_note) in [(&seeded, false), (&empty, true)] {
        for include_minidumps in [false, true] {
            let mut controller = AppController::new();
            let events = install_recording_sink(&mut controller);
            controller.set_diagnostics_dirs(Some(data_dir.clone()));
            // Joined so its own scan report has already landed before
            // `run_scan` takes its "since here" snapshot below -- otherwise
            // a straggling report can land in an unrelated later window.
            controller
                .set_include_minidumps(include_minidumps)
                .join()
                .unwrap();
            run_scan(&mut controller, &events);
            let view = controller.diagnostics_view();

            let reference = focusforge_diagnostics::bundle::manifest(
                &focusforge_diagnostics::bundle::Options {
                    log_dir: Some(focusforge_diagnostics::log_dir(&data_dir.clone())),
                    crash_dir: Some(focusforge_diagnostics::crash_dir(&data_dir.clone())),
                    config_dir: None,
                    include_minidumps,
                },
            );
            assert_eq!(
                view.entries
                    .iter()
                    .map(|e| e.name.clone())
                    .collect::<Vec<_>>(),
                reference
                    .entries
                    .iter()
                    .map(|e| e.name.clone())
                    .collect::<Vec<_>>(),
                "row order/names must equal bundle::manifest's, include_minidumps={include_minidumps}"
            );
            for (row, entry) in view.entries.iter().zip(reference.entries.iter()) {
                assert_eq!(
                    row.not_redacted, !entry.redacted,
                    "{}: not-redacted mark must match the manifest entry",
                    row.name
                );
            }
            assert_eq!(
                view.note.is_some(),
                expect_note,
                "the note row must appear only for the empty data directory"
            );
        }
    }
}

#[test]
fn diagnostics_bundle_manifest_value_column_units() {
    assert_eq!(size_text(0), "0 B");
    assert_eq!(size_text(312), "312 B");
    assert_eq!(size_text(1023), "1023 B");
    assert_eq!(size_text(1024), "1 KB");
    assert_eq!(size_text(1024 * 1024 - 1), "1024 KB");
    assert_eq!(size_text(1024 * 1024), "1.0 MB");
    assert_eq!(size_text(1024 * 1024 + 1024 * 512), "1.5 MB");
}

/// The `input_map` entry of the `configuration.json` a bundle written by
/// `controller` holds, as `(path, exists)`.
fn bundle_input_map(
    controller: &mut AppController,
    events: &Arc<Mutex<Vec<ShellEvent>>>,
    out: &Path,
) -> (serde_json::Value, serde_json::Value) {
    controller.set_destination(out.to_str().unwrap());
    assert_eq!(run_write(controller, events), DiagnosticsStatus::Written);
    let mut archive = zip::ZipArchive::new(fs::File::open(out).unwrap()).unwrap();
    let configuration: serde_json::Value =
        serde_json::from_reader(archive.by_name("configuration.json").unwrap()).unwrap();
    let input_map = &configuration["input_map"];
    (input_map["path"].clone(), input_map["exists"].clone())
}

#[test]
fn diagnostics_bundle_records_the_installed_settings_file() {
    let root = tempfile::tempdir().unwrap();
    let data_dir = seed_diagnostics_dir(root.path());
    let config_dir = root.path().join("config");
    fs::create_dir_all(&config_dir).unwrap();
    let settings = config_dir.join("settings.toml");

    let mut controller = AppController::new();
    let events = install_recording_sink(&mut controller);
    controller.set_diagnostics_dirs(Some(data_dir.clone()));
    let (path, _) = bundle_input_map(&mut controller, &events, &root.path().join("none.zip"));
    assert!(path.is_null(), "no installed directory records no path");

    controller.install_recent(vec![], config_dir.clone());
    // A bundle replaces the user's home prefix with `[home]`, so the recorded
    // path is compared by its tail.
    let names_installed_file = |path: &serde_json::Value| {
        Path::new(path.as_str().expect("a path string")).ends_with("config/settings.toml")
    };
    let (path, exists) =
        bundle_input_map(&mut controller, &events, &root.path().join("absent.zip"));
    assert!(names_installed_file(&path), "recorded path: {path}");
    assert_eq!(exists, false, "the settings file is not there yet");

    fs::write(&settings, "").unwrap();
    let (path, exists) =
        bundle_input_map(&mut controller, &events, &root.path().join("present.zip"));
    assert!(names_installed_file(&path), "recorded path: {path}");
    assert_eq!(exists, true);
}

// tier: synthetic; layer: GUI controller
#[test]
fn diagnostics_folder_keeps_file_name() {
    let root = tempfile::tempdir().unwrap();
    let data_dir = root.path().join("data");
    let mut controller = AppController::new();
    controller.set_diagnostics_dirs(Some(data_dir.clone()));

    let default = PathBuf::from(controller.diagnostics_view().destination);
    let default_name = default.file_name().unwrap().to_owned();
    assert_eq!(
        controller.diagnostics_folder_start(),
        data_dir.join("diagnostics"),
        "the picker opens at the destination's folder"
    );
    let picked = root.path().join("picked");
    controller
        .choose_diagnostics_folder(picked.clone())
        .join()
        .unwrap();
    assert_eq!(
        PathBuf::from(controller.diagnostics_view().destination),
        picked.join(&default_name),
        "the default file name moves to the picked folder"
    );

    let typed = root.path().join("typed");
    controller
        .set_destination(&typed.join("my-support.zip").display().to_string())
        .join()
        .unwrap();
    assert_eq!(controller.diagnostics_folder_start(), typed);
    controller
        .choose_diagnostics_folder(picked.clone())
        .join()
        .unwrap();
    assert_eq!(
        PathBuf::from(controller.diagnostics_view().destination),
        picked.join("my-support.zip"),
        "a name the user typed is kept"
    );
}

#[test]
fn diagnostics_bundle_write() {
    let root = tempfile::tempdir().unwrap();
    let data_dir = seed_diagnostics_dir(root.path());

    for include_minidumps in [false, true] {
        let mut controller = AppController::new();
        let events = install_recording_sink(&mut controller);
        controller.set_diagnostics_dirs(Some(data_dir.clone()));
        // Joined for the same reason as `diagnostics_bundle_manifest`: its
        // own scan must land before `run_scan`'s window, or `run_write`'s
        // later one can catch the straggler instead.
        controller
            .set_include_minidumps(include_minidumps)
            .join()
            .unwrap();
        run_scan(&mut controller, &events);
        let view = controller.diagnostics_view();
        let out = root.path().join(format!("bundle-{include_minidumps}.zip"));
        controller.set_destination(out.to_str().unwrap());

        let status = run_write(&mut controller, &events);
        assert_eq!(status, DiagnosticsStatus::Written);
        assert_eq!(controller.diagnostics_status(), DiagnosticsStatus::Written);

        let file = fs::File::open(&out).unwrap();
        let mut archive = zip::ZipArchive::new(file).unwrap();
        let mut names: Vec<String> = (0..archive.len())
            .map(|i| archive.by_index(i).unwrap().name().unwrap().to_string())
            .collect();
        names.sort();
        let mut shown: Vec<String> = view.entries.iter().map(|e| e.name.clone()).collect();
        shown.sort();
        assert_eq!(names, shown, "archive entries must equal the shown rows");
        assert_eq!(
            names.iter().any(|n| n.ends_with(".dmp")),
            include_minidumps,
            "a minidump is in the archive iff the choice was made"
        );
    }
}

#[test]
fn diagnostics_bundle_write_repeats_without_an_extra_click() {
    let root = tempfile::tempdir().unwrap();
    let data_dir = seed_diagnostics_dir(root.path());

    let mut controller = AppController::new();
    let events = install_recording_sink(&mut controller);
    controller.set_diagnostics_dirs(Some(data_dir.clone()));
    // A destination outside `default_destination()`'s own
    // `<data_dir>/diagnostics/` tree, so the fresh path finish derives next
    // can never collide with it regardless of the clock's granularity.
    let first_destination = root.path().join("manual-first.zip");
    controller.set_destination(first_destination.to_str().unwrap());

    let status = run_write(&mut controller, &events);
    assert_eq!(status, DiagnosticsStatus::Written);
    run_scan(&mut controller, &events);
    let view = controller.diagnostics_view();
    assert_eq!(
        english(&view.primary_label),
        "Create support file",
        "the button must read \"Create support file\" again, not \"Done\""
    );
    assert!(
        !view.busy,
        "the panel must not require an extra click to re-enable"
    );

    let second_destination = view.destination.clone();
    assert_ne!(
        Path::new(&second_destination),
        first_destination,
        "a finished write must re-derive a fresh destination"
    );
    assert!(
        !Path::new(&second_destination).exists(),
        "the fresh destination must not already exist"
    );

    // The same primary action, clicked again with no destination edit,
    // must write a second, different archive rather than closing anything.
    let status = run_write(&mut controller, &events);
    assert_eq!(status, DiagnosticsStatus::Written);
    assert!(
        first_destination.exists() && Path::new(&second_destination).exists(),
        "both archives must exist: {} and {second_destination}",
        first_destination.display()
    );
}

#[test]
fn diagnostics_bundle_destination() {
    let root = tempfile::tempdir().unwrap();
    let data_dir = seed_diagnostics_dir(root.path());

    // A destination that already exists reports the existing-file state
    // and is written only once the overwrite is taken.
    let existing = root.path().join("existing.zip");
    fs::write(&existing, b"placeholder").unwrap();
    let mut controller = AppController::new();
    let events = install_recording_sink(&mut controller);
    controller.set_diagnostics_dirs(Some(data_dir.clone()));
    settle_destination(&mut controller, &events, existing.to_str().unwrap());
    assert_eq!(
        controller.diagnostics_status(),
        DiagnosticsStatus::ExistingFile,
        "a destination that already exists must report ExistingFile before any write"
    );
    let status = run_write(&mut controller, &events);
    assert_eq!(status, DiagnosticsStatus::Written);
    let contents = fs::read(&existing).unwrap();
    assert_ne!(
        contents, b"placeholder",
        "the overwrite must have actually replaced the file"
    );

    // A destination under a path component that is a regular file reports
    // the failure state and leaves neither the archive nor a `.partial`.
    let blocked_parent = root.path().join("blocked");
    fs::write(&blocked_parent, b"not a directory").unwrap();
    let unwritable = blocked_parent.join("bundle.zip");
    let mut controller = AppController::new();
    let events = install_recording_sink(&mut controller);
    controller.set_diagnostics_dirs(Some(data_dir.clone()));
    controller.set_destination(unwritable.to_str().unwrap());
    let status = run_write(&mut controller, &events);
    assert_eq!(status, DiagnosticsStatus::Failed);
    assert!(!unwritable.exists(), "no archive must be left behind");
    assert!(
        !unwritable.with_file_name("bundle.zip.partial").exists(),
        "no .partial must be left behind"
    );
}

// tier: synthetic; layer: GUI controller
#[test]
fn support_file_lines_read_in_every_state() {
    use focusforge_gui::diagnostics::{DiagnosticsScan, DiagnosticsScanEntry};

    let lines = |controller: &mut AppController| {
        let view = controller.diagnostics_view();
        (english(&view.primary_label), english(&view.message))
    };
    let expect = |label: &str, message: &str| (label.to_owned(), message.to_owned());
    let root = tempfile::tempdir().unwrap();
    let data_dir = seed_diagnostics_dir(root.path());
    let existing = root.path().join("existing.zip");
    fs::write(&existing, b"placeholder").unwrap();
    let mut controller = AppController::new();
    let events = install_recording_sink(&mut controller);
    controller.set_diagnostics_dirs(Some(data_dir.clone()));

    let loading = controller.diagnostics_view();
    assert_eq!(
        loading.note.as_ref().map(english).as_deref(),
        Some("Collecting\u{2026}")
    );
    assert_eq!(lines(&mut controller), expect("Create support file", ""));

    controller.start_manifest_scan().join().unwrap();
    let generation = events
        .lock()
        .unwrap()
        .iter()
        .filter_map(|event| match event {
            ShellEvent::DiagnosticsScanFinished { generation, .. } => Some(*generation),
            _ => None,
        })
        .max()
        .expect("the scan reports");
    let entry = |name: &str, bytes, redacted| DiagnosticsScanEntry {
        name: name.to_owned(),
        bytes,
        redacted,
    };
    controller.finish_manifest_scan(
        generation,
        DiagnosticsScan {
            entries: vec![entry("a.json", 2048, true), entry("b.dmp", 312, false)],
            has_logs: false,
            has_crash_evidence: false,
        },
    );
    let view = controller.diagnostics_view();
    assert_eq!(
        view.note.as_ref().map(english).as_deref(),
        Some("Nothing to include.")
    );
    let values: Vec<String> = view.entries.iter().map(|e| english(&e.value)).collect();
    assert_eq!(values, ["2 KB", "312 B \u{b7} private data"]);

    settle_destination(&mut controller, &events, existing.to_str().unwrap());
    assert_eq!(
        lines(&mut controller),
        expect("Replace", "Replaces the existing file.")
    );

    let write = controller.start_bundle_write();
    assert_eq!(lines(&mut controller), expect("Writing\u{2026}", ""));
    write.join().unwrap();
    controller.finish_bundle_write(DiagnosticsStatus::Written);
    assert_eq!(
        lines(&mut controller),
        expect("Create support file", "Saved.")
    );

    controller.finish_bundle_write(DiagnosticsStatus::Failed);
    assert_eq!(
        lines(&mut controller),
        expect("Create support file", "Couldn't save the support file.")
    );
}

/// The destination check's answers recorded by `events`, as
/// `(generation, exists)`.
fn destination_answers(events: &Arc<Mutex<Vec<ShellEvent>>>) -> Vec<(u64, bool)> {
    events
        .lock()
        .unwrap()
        .iter()
        .filter_map(|event| match event {
            ShellEvent::DiagnosticsDestinationChecked { generation, exists } => {
                Some((*generation, *exists))
            }
            _ => None,
        })
        .collect()
}

/// Sets the destination and applies its existence check's answer, as the
/// event loop does once the sink delivers it.
fn settle_destination(
    controller: &mut AppController,
    events: &Arc<Mutex<Vec<ShellEvent>>>,
    text: &str,
) {
    controller.set_destination(text).join().unwrap();
    for (generation, exists) in destination_answers(events) {
        controller.finish_destination_check(generation, exists);
    }
}

/// Typing a destination stats no path on the calling thread: the status
/// stays `Idle` until a check on another thread answers through the sink,
/// an answer for an earlier text is dropped, and a write started before the
/// answer lands is refused instead of overwriting the existing file.
#[test]
fn diagnostics_destination_check_runs_off_the_ui_thread() {
    let root = tempfile::tempdir().unwrap();
    let existing = root.path().join("existing.zip");
    fs::write(&existing, b"placeholder").unwrap();
    let missing = root.path().join("missing.zip");
    let typing_thread = std::thread::current().id();

    for (earlier, current, settled) in [
        (&existing, &missing, DiagnosticsStatus::Idle),
        (&missing, &existing, DiagnosticsStatus::ExistingFile),
    ] {
        let mut controller = AppController::new();
        let answers = Arc::new(Mutex::new(Vec::new()));
        let sink_answers = answers.clone();
        controller.set_sink(Arc::new(move |event| {
            if let ShellEvent::DiagnosticsDestinationChecked { generation, exists } = event {
                let thread = std::thread::current().id();
                sink_answers
                    .lock()
                    .unwrap()
                    .push((generation, exists, thread));
            }
        }));
        let first = controller.set_destination(earlier.to_str().unwrap());
        let second = controller.set_destination(current.to_str().unwrap());
        let name = current.display();
        assert_eq!(
            controller.diagnostics_status(),
            DiagnosticsStatus::Idle,
            "{name}: no path is stat'ed on the typing thread"
        );
        first.join().unwrap();
        second.join().unwrap();

        let mut answers = answers.lock().unwrap().clone();
        assert_eq!(answers.len(), 2, "{name}: one answer per destination");
        assert!(
            answers
                .iter()
                .all(|(_, _, thread)| *thread != typing_thread),
            "{name}: the checks answer from another thread"
        );
        // The current answer first, the earlier one last, where applying it
        // would flip the status.
        answers.sort_by_key(|(generation, _, _)| std::cmp::Reverse(*generation));
        for (generation, exists, _) in answers {
            controller.finish_destination_check(generation, exists);
        }
        assert_eq!(
            controller.diagnostics_status(),
            settled,
            "{name}: the status settles on the current destination's answer"
        );
    }

    let mut controller = AppController::new();
    let events = install_recording_sink(&mut controller);
    controller
        .set_destination(existing.to_str().unwrap())
        .join()
        .unwrap();
    assert_eq!(
        run_write(&mut controller, &events),
        DiagnosticsStatus::Failed,
        "a write started before the answer lands is refused"
    );
    assert_eq!(
        fs::read(&existing).unwrap(),
        b"placeholder",
        "the existing file is kept"
    );
    for (generation, exists) in destination_answers(&events) {
        controller.finish_destination_check(generation, exists);
    }
    assert_eq!(
        controller.diagnostics_status(),
        DiagnosticsStatus::Failed,
        "an answer landing after the write started changes nothing"
    );
}

#[test]
fn diagnostics_bundle_marks_reported() {
    let root = tempfile::tempdir().unwrap();
    let data_dir = seed_two_crashes(root.path());
    let unrelated_root = tempfile::tempdir().unwrap();
    let unrelated_data_dir = seed_two_crashes(unrelated_root.path());

    let mut controller = AppController::new();
    let events = install_recording_sink(&mut controller);
    controller.set_diagnostics_dirs(Some(data_dir.clone()));
    controller.set_destination(root.path().join("bundle.zip").to_str().unwrap());
    let status = run_write(&mut controller, &events);
    assert_eq!(status, DiagnosticsStatus::Written);

    let crashes = data_dir.join("crashes");
    assert!(
        crashes
            .join("20260918T010203Z-focusforge-gui-panic.reported")
            .exists(),
        "the packaged panic report must be marked reported"
    );
    assert!(
        crashes
            .join("20260918T010204Z-focusforge-gui-native.reported")
            .exists(),
        "the packaged native crash must be marked reported"
    );
    let unrelated_crashes = unrelated_data_dir.join("crashes");
    assert!(
        !unrelated_crashes
            .join("20260918T010203Z-focusforge-gui-panic.reported")
            .exists(),
        "an unrelated data directory's crash must not be marked"
    );

    // With the crash directory made unwritable, the write still reports
    // success -- marking is best-effort.
    let root2 = tempfile::tempdir().unwrap();
    let data_dir2 = seed_two_crashes(root2.path());
    let crashes2 = data_dir2.join("crashes");
    let mut perms = fs::metadata(&crashes2).unwrap().permissions();
    let writable = perms.clone();
    perms.set_readonly(true);
    fs::set_permissions(&crashes2, perms).unwrap();

    let mut controller = AppController::new();
    let events = install_recording_sink(&mut controller);
    controller.set_diagnostics_dirs(Some(data_dir2.clone()));
    controller.set_destination(root2.path().join("bundle.zip").to_str().unwrap());
    let status = run_write(&mut controller, &events);

    fs::set_permissions(&crashes2, writable).unwrap();
    assert_eq!(
        status,
        DiagnosticsStatus::Written,
        "an unwritable crash directory must not turn the write into a failure"
    );
}

// --- Diagnostics: the background scan --------------------------------

/// Names of `bundle::manifest`'s entries for `data_dir`, sorted the way the
/// manifest itself already sorts the generated four and the collected rest.
fn reference_entry_names(data_dir: &Path, include_minidumps: bool) -> Vec<String> {
    focusforge_diagnostics::bundle::manifest(&focusforge_diagnostics::bundle::Options {
        log_dir: Some(focusforge_diagnostics::log_dir(data_dir)),
        crash_dir: Some(focusforge_diagnostics::crash_dir(data_dir)),
        config_dir: None,
        include_minidumps,
    })
    .entries
    .iter()
    .map(|e| e.name.clone())
    .collect()
}

/// The diagnostics manifest's scrollbar grabs the thumb without jumping,
/// centres it on a bare-track press, drags by content over viewport, clamps at
/// both ends and re-clamps on a resize that fits the content.
#[test]
fn manifest_scrollbar_press_jump_drag_and_clamp() {
    let root = tempfile::tempdir().unwrap();
    let data_dir = seed_diagnostics_dir(root.path());
    for n in 3..10 {
        fs::write(data_dir.join(format!("logs/focusforge.{n}.jsonl")), "{}\n").unwrap();
    }
    let mut controller = AppController::new();
    controller.set_diagnostics_dirs(Some(data_dir));
    let events = install_recording_sink(&mut controller);
    run_scan(&mut controller, &events);
    let content = controller.diagnostics_view().manifest_content_height;
    common::assert_scrollbar_pane(
        &mut controller,
        &common::ScrollbarPane {
            press: AppController::manifest_scrollbar_pointer,
            drag: AppController::manifest_scrollbar_dragged,
            offset: AppController::manifest_scroll_offset,
            resize: AppController::set_manifest_viewport_height,
            content,
            viewport: 100.0,
        },
        "diagnostics manifest",
    );
}

#[test]
fn diagnostics_scan_off_the_main_thread() {
    let seeded_root = tempfile::tempdir().unwrap();
    let seeded = common::seed_large_diagnostics_dir(seeded_root.path(), 20 * 1024 * 1024);
    let empty_root = tempfile::tempdir().unwrap();
    fs::create_dir_all(empty_root.path().join("focusforge")).unwrap();
    let empty = empty_root.path().join("focusforge");

    for data_dir in [&seeded, &empty] {
        let mut controller = AppController::new();
        let start = std::time::Instant::now();
        controller.set_diagnostics_dirs(Some(data_dir.clone()));
        let view = controller.diagnostics_view();
        let elapsed = start.elapsed();
        assert!(
            view.entries.is_empty(),
            "the first view must carry no rows before any scan has completed, got {:?}",
            view.entries
        );
        assert!(
            elapsed < std::time::Duration::from_millis(50),
            "set_diagnostics_dirs plus diagnostics_view took {elapsed:?} over {}",
            data_dir.display()
        );
    }

    let reference = reference_entry_names(&seeded, false);
    assert!(
        !reference.is_empty(),
        "bundle::manifest itself must yield entries for the seeded directory"
    );
}

#[test]
fn diagnostics_scan_reports_through_the_sink() {
    let root = tempfile::tempdir().unwrap();
    let data_dir = seed_diagnostics_dir(root.path());

    for include_minidumps in [false, true] {
        let mut controller = AppController::new();
        controller.set_diagnostics_dirs(Some(data_dir.clone()));
        // Sets the choice and lets its own scan finish unobserved, so the
        // sink installed below records only the scan this test starts.
        controller
            .set_include_minidumps(include_minidumps)
            .join()
            .unwrap();

        let events = install_recording_sink(&mut controller);
        controller.start_manifest_scan().join().unwrap();
        let got = events.lock().unwrap().clone();
        let [ShellEvent::DiagnosticsScanFinished { generation, scan }] = got.as_slice() else {
            panic!("expected exactly one DiagnosticsScanFinished event, got {got:?}");
        };
        controller.finish_manifest_scan(*generation, scan.clone());
        let view = controller.diagnostics_view();

        let reference =
            focusforge_diagnostics::bundle::manifest(&focusforge_diagnostics::bundle::Options {
                log_dir: Some(focusforge_diagnostics::log_dir(&data_dir.clone())),
                crash_dir: Some(focusforge_diagnostics::crash_dir(&data_dir.clone())),
                config_dir: None,
                include_minidumps,
            });
        assert_eq!(
            view.entries
                .iter()
                .map(|e| e.name.clone())
                .collect::<Vec<_>>(),
            reference
                .entries
                .iter()
                .map(|e| e.name.clone())
                .collect::<Vec<_>>(),
            "row order/names must equal bundle::manifest's, include_minidumps={include_minidumps}"
        );
        for (row, entry) in view.entries.iter().zip(reference.entries.iter()) {
            assert_eq!(
                row.not_redacted, !entry.redacted,
                "{}: not-redacted mark must match the manifest entry",
                row.name
            );
        }
    }
}

#[test]
fn diagnostics_rescan_on_minidump_choice() {
    let root = tempfile::tempdir().unwrap();
    let data_dir = seed_diagnostics_dir(root.path());

    let mut controller = AppController::new();
    controller.set_diagnostics_dirs(Some(data_dir.clone()));
    // Installed second, so the destination check spawned above never reports here.
    let events = install_recording_sink(&mut controller);
    run_scan(&mut controller, &events);
    assert!(
        !controller.diagnostics_view().entries.is_empty(),
        "the seeded directory must show rows once the initial scan lands"
    );

    for include_minidumps in [true, false] {
        let before = events.lock().unwrap().len();
        let handle = controller.set_include_minidumps(include_minidumps);

        let mid_view = controller.diagnostics_view();
        assert!(
            mid_view.loading,
            "the view between the toggle and its report must be loading"
        );
        assert!(
            mid_view.entries.is_empty(),
            "the view between the toggle and its report must carry no rows, not the previous list"
        );

        handle.join().unwrap();
        let got = events.lock().unwrap()[before..].to_vec();
        let [ShellEvent::DiagnosticsScanFinished { generation, scan }] = got.as_slice() else {
            panic!("expected exactly one DiagnosticsScanFinished event, got {got:?}");
        };
        controller.finish_manifest_scan(*generation, scan.clone());

        let view = controller.diagnostics_view();
        let reference = reference_entry_names(&data_dir, include_minidumps);
        assert_eq!(
            view.entries
                .iter()
                .map(|e| e.name.clone())
                .collect::<Vec<_>>(),
            reference,
            "the rescanned rows must equal bundle::manifest for include_minidumps={include_minidumps}"
        );
    }
}

#[test]
fn diagnostics_scan_unreadable_dir() {
    let root = tempfile::tempdir().unwrap();
    let blocked_parent = root.path().join("blocked");
    fs::write(&blocked_parent, b"not a directory").unwrap();
    let unreadable = blocked_parent.join("focusforge");

    let mut controller = AppController::new();
    let events = install_recording_sink(&mut controller);
    controller.set_diagnostics_dirs(Some(unreadable));
    run_scan(&mut controller, &events);
    let view = controller.diagnostics_view();

    assert!(
        !view.loading,
        "an unreadable data directory must still report a completed scan"
    );
    assert_eq!(
        view.entries
            .iter()
            .map(|e| e.name.clone())
            .collect::<Vec<_>>(),
        vec![
            "adapter.json",
            "configuration.json",
            "system.json",
            "version.json"
        ],
        "an unreadable data directory must still surface the generated entries"
    );
    assert_eq!(
        view.note.as_ref().map(english).as_deref(),
        Some("Nothing to include.")
    );
}

#[test]
fn diagnostics_scan_outlives_its_controller() {
    let root = tempfile::tempdir().unwrap();
    let data_dir = seed_diagnostics_dir(root.path());

    let mut controller = AppController::new();
    let events = install_recording_sink(&mut controller);
    controller.set_diagnostics_dirs(Some(data_dir));
    let handle = controller.start_manifest_scan();
    drop(controller);

    handle
        .join()
        .expect("the scan thread must not panic once its controller is gone");
    // `set_diagnostics_dirs` also checks its default destination.
    let got: Vec<ShellEvent> = events
        .lock()
        .unwrap()
        .iter()
        .filter(|event| !matches!(event, ShellEvent::DiagnosticsDestinationChecked { .. }))
        .cloned()
        .collect();
    assert!(
        got.len() <= 1,
        "the sink must hold at most the one scan event, never a second, got {got:?}"
    );
    if let [event] = got.as_slice() {
        assert!(
            matches!(event, ShellEvent::DiagnosticsScanFinished { .. }),
            "the one recorded event must be the scan's own, got {event:?}"
        );
    }
}

// --- Crash notice: pending count, dismiss, review, timeout, bundle write --

use focusforge_gui::SettingsSection;

/// [`seed_two_crashes`] plus a third crash that already carries its
/// reported marker -- still two unreported crashes.
fn seed_notice_crashes(root: &Path) -> std::path::PathBuf {
    let data = seed_two_crashes(root);
    let crashes = data.join("crashes");
    fs::write(
        crashes.join("20260918T010205Z-focusforge-gui-old.json"),
        "{\"format\":1,\"payload\":\"already seen\"}",
    )
    .unwrap();
    fs::write(
        crashes.join("20260918T010205Z-focusforge-gui-old.reported"),
        "2026-09-18T01:02:06Z",
    )
    .unwrap();
    data
}

fn crash_record(controller: &AppController) -> Option<focusforge_gui::notifications::Notification> {
    controller
        .notifications()
        .iter()
        .find(|n| n.kind == focusforge_gui::notifications::Kind::Crash)
        .cloned()
}

#[test]
fn crash_notice_counts_and_acknowledges() {
    let root = tempfile::tempdir().unwrap();
    let data_dir = seed_notice_crashes(root.path());

    let mut controller = AppController::new();
    controller.set_diagnostics_dirs(Some(data_dir.clone()));
    controller.scan_crash_notice();
    let record = crash_record(&controller).expect("unreported evidence is announced");
    assert_eq!(
        focusforge_gui::texts::english(&record.title),
        "Last session crashed"
    );
    assert_eq!(
        focusforge_gui::texts::english(&record.message),
        "FocusForge stopped unexpectedly last time."
    );
    assert_eq!(record.crash.as_ref().unwrap().ids.len(), 2);
    assert!(!record.read);
    assert_eq!(controller.notifications().len(), 1, "one record per scan");

    controller
        .acknowledge_crash(record.id)
        .expect("the marks are written");
    let record = crash_record(&controller).unwrap();
    let crash = record.crash.unwrap();
    assert!(crash.acknowledged && crash.ids.is_empty() && crash.error.is_none());
    assert_eq!(crash.reports, 2, "the count outlives the cleared ids");

    let mut after = AppController::new();
    after.set_diagnostics_dirs(Some(data_dir));
    after.scan_crash_notice();
    assert!(
        crash_record(&after).is_none(),
        "a fresh controller over the same directory must see nothing pending"
    );

    let empty_root = tempfile::tempdir().unwrap();
    fs::create_dir_all(empty_root.path().join("focusforge/crashes")).unwrap();
    let mut empty = AppController::new();
    empty.set_diagnostics_dirs(Some(empty_root.path().join("focusforge")));
    empty.scan_crash_notice();
    assert!(empty.notifications().is_empty());
}

#[test]
#[cfg(unix)]
fn crash_notice_unreadable_dir() {
    use std::os::unix::fs::PermissionsExt;

    let root = tempfile::tempdir().unwrap();
    let data_dir = seed_notice_crashes(root.path());
    let crashes = data_dir.join("crashes");
    let writable = fs::metadata(&crashes).unwrap().permissions();
    fs::set_permissions(&crashes, fs::Permissions::from_mode(0o000)).unwrap();

    let mut controller = AppController::new();
    controller.set_diagnostics_dirs(Some(data_dir));
    controller.scan_crash_notice();

    fs::set_permissions(&crashes, writable).unwrap();

    let crash = crash_record(&controller)
        .and_then(|r| r.crash)
        .expect("an unreadable crash directory is announced as unavailable");
    assert!(crash.unavailable && crash.ids.is_empty());
}

#[test]
fn crash_record_survives_expiry_and_reading() {
    let root = tempfile::tempdir().unwrap();
    let data_dir = seed_notice_crashes(root.path());

    let mut controller = AppController::new();
    controller.set_diagnostics_dirs(Some(data_dir.clone()));
    controller.scan_crash_notice();
    assert!(controller.visible_toast().is_some(), "the crash is toasted");

    controller.expire_toast(std::time::Instant::now() + std::time::Duration::from_secs(60));
    assert!(controller.visible_toast().is_none());
    controller.open_center();
    assert_eq!(
        controller.unread_notifications(),
        0,
        "viewing reads the record"
    );
    let crash = crash_record(&controller).unwrap().crash.unwrap();
    assert!(!crash.acknowledged && crash.ids.len() == 2);
    assert!(
        !data_dir
            .join("crashes/20260918T010203Z-focusforge-gui-panic.reported")
            .exists(),
        "neither expiry nor reading writes a reported marker"
    );

    let mut after = AppController::new();
    after.set_diagnostics_dirs(Some(data_dir));
    after.scan_crash_notice();
    assert!(
        crash_record(&after).is_some(),
        "the evidence is still pending"
    );
}

#[test]
#[cfg(unix)]
fn crash_failed_acknowledgement_keeps_evidence_and_its_error() {
    use std::os::unix::fs::PermissionsExt;

    let root = tempfile::tempdir().unwrap();
    let data_dir = seed_notice_crashes(root.path());
    let crashes = data_dir.join("crashes");
    let writable = fs::metadata(&crashes).unwrap().permissions();

    let mut controller = AppController::new();
    controller.set_diagnostics_dirs(Some(data_dir));
    controller.scan_crash_notice();
    let id = crash_record(&controller).unwrap().id;

    fs::set_permissions(&crashes, fs::Permissions::from_mode(0o555)).unwrap();
    let outcome = controller.acknowledge_crash(id);
    let writable_now = fs::write(crashes.join("probe"), "x").is_ok();
    fs::set_permissions(&crashes, writable).unwrap();
    if writable_now {
        return; // privileged user: a read-only directory still accepts writes
    }

    let error = outcome.expect_err("the marks cannot be written");
    let crash = crash_record(&controller).unwrap().crash.unwrap();
    assert!(!crash.acknowledged, "the evidence stays unreported");
    assert_eq!(crash.ids.len(), 2, "the ids are kept for a retry");
    assert_eq!(crash.error.as_deref(), Some(error.as_str()));

    controller
        .acknowledge_crash(id)
        .expect("the retry succeeds");
    assert!(
        crash_record(&controller)
            .unwrap()
            .crash
            .unwrap()
            .acknowledged
    );
}

#[test]
fn missing_crash_directory_keeps_the_center_usable() {
    let mut controller = AppController::new();
    controller.set_diagnostics_dirs(None);
    controller.scan_crash_notice();
    let record = crash_record(&controller).expect("the unavailable state is announced");
    assert!(record.crash.as_ref().unwrap().unavailable);

    controller.open_center();
    assert!(controller.notification_center_open());
    assert_eq!(controller.unread_notifications(), 0);
    assert!(
        controller.crash_diagnostics(record.id),
        "Diagnostics stays reachable"
    );
    assert_eq!(controller.settings_section(), SettingsSection::Diagnostics);
}

#[test]
fn settings_section_slugs_round_trip() {
    let mut slugs = Vec::new();
    for section in SettingsSection::ALL {
        assert_eq!(SettingsSection::from_slug(section.slug()), Some(section));
        slugs.push(section.slug());
    }
    let distinct: std::collections::HashSet<_> = slugs.iter().collect();
    assert_eq!(distinct.len(), SettingsSection::ALL.len(), "{slugs:?}");
    assert_eq!(
        slugs,
        [
            "performance",
            "appearance",
            "storage",
            "input-map",
            "diagnostics",
            "about"
        ]
    );

    for refused in ["general", "", "nope", "Diagnostics", "About"] {
        assert_eq!(
            SettingsSection::from_slug(refused),
            None,
            "{refused:?} must not fall back to a section"
        );
    }
}

#[test]
fn settings_open_on_performance_by_default() {
    assert_eq!(SettingsSection::default(), SettingsSection::Performance);
    let mut controller = AppController::new();
    assert!(controller.open_settings());
    assert_eq!(controller.settings_section(), SettingsSection::Performance);
}

#[test]
fn crash_notice_diagnostics_acknowledges_and_opens_settings() {
    let root = tempfile::tempdir().unwrap();
    let data_dir = seed_notice_crashes(root.path());

    let mut controller = AppController::new();
    controller.set_diagnostics_dirs(Some(data_dir.clone()));
    controller.scan_crash_notice();
    let id = crash_record(&controller).unwrap().id;

    let open = controller.crash_diagnostics(id);
    assert!(open, "Diagnostics must leave the settings modal open");
    assert_eq!(controller.settings_section(), SettingsSection::Diagnostics);
    assert!(
        crash_record(&controller)
            .unwrap()
            .crash
            .unwrap()
            .acknowledged
    );
    let marker = data_dir.join("crashes/20260918T010203Z-focusforge-gui-panic.reported");
    assert!(
        marker.exists(),
        "Diagnostics marks the evidence like Acknowledge"
    );
    assert!(
        data_dir
            .join("crashes/20260918T010204Z-focusforge-gui-native.reported")
            .exists()
    );

    let marked_at = fs::read_to_string(&marker).unwrap();
    assert!(controller.crash_diagnostics(id));
    assert_eq!(
        fs::read_to_string(&marker).unwrap(),
        marked_at,
        "a second call must mark nothing further"
    );
}

#[test]
fn crash_notice_cleared_by_a_bundle_write() {
    let root = tempfile::tempdir().unwrap();
    let data_dir = seed_two_crashes(root.path());

    let mut controller = AppController::new();
    let events = install_recording_sink(&mut controller);
    controller.set_diagnostics_dirs(Some(data_dir.clone()));
    controller.scan_crash_notice();
    assert_eq!(
        crash_record(&controller).unwrap().crash.unwrap().ids.len(),
        2
    );

    controller.set_destination(root.path().join("bundle.zip").to_str().unwrap());
    let status = run_write(&mut controller, &events);
    assert_eq!(status, DiagnosticsStatus::Written);
    let crash = crash_record(&controller).unwrap().crash.unwrap();
    assert!(
        crash.acknowledged,
        "a bundle written from the window acknowledges the record"
    );

    // A failed write leaves it unacknowledged.
    let root2 = tempfile::tempdir().unwrap();
    let data_dir2 = seed_two_crashes(root2.path());
    let mut controller2 = AppController::new();
    let events2 = install_recording_sink(&mut controller2);
    controller2.set_diagnostics_dirs(Some(data_dir2.clone()));
    controller2.scan_crash_notice();

    let blocked_parent = data_dir2.parent().unwrap().join("blocked");
    fs::write(&blocked_parent, b"not a directory").unwrap();
    controller2.set_destination(blocked_parent.join("bundle.zip").to_str().unwrap());
    let status2 = run_write(&mut controller2, &events2);
    assert_eq!(status2, DiagnosticsStatus::Failed);
    let crash2 = crash_record(&controller2).unwrap().crash.unwrap();
    assert!(!crash2.acknowledged && crash2.ids.len() == 2);
}

#[test]
fn a_parked_first_fuse_places_its_composite_as_the_kept_one() {
    let mut controller = scratch_controller("parked_placement");
    common::open_frames_from(&mut controller, "mantis-64", "parked_placement", 3);
    let pane = |x| PaneRect {
        x,
        y: 0.0,
        width: 500.0,
        height: 500.0,
        scale_factor: 1.0,
    };
    controller.set_pane_geometry(pane(0.0), pane(500.0));
    let unfused = controller.plane_draw().expect("a frame to draw");
    let park = |controller: &mut AppController| {
        assert!(controller.start_fuse());
        common::wait_for_settle(controller, std::time::Duration::from_secs(300));
        assert!(controller.pending_divergence().is_some());
        controller.plane_draw().expect("a parked mosaic to place")
    };

    park(&mut controller);
    controller.discard_fused();
    controller.fit_if_unfitted();
    assert_eq!(
        controller.plane_draw(),
        Some(unfused),
        "Discard refits the frame"
    );

    let parked = park(&mut controller);
    controller.keep_fused().expect("a parked run keeps");
    controller.fit_if_unfitted();
    assert_eq!(controller.plane_draw(), Some(parked));
}

// The unaligned names are the real-image content of the first three
// `fixtures/mantis-64` frames under the default aligner.
#[test]
fn a_default_fuse_of_mantis_64_parks_naming_the_unaligned_frames() {
    let mut controller = scratch_controller("default_fuse_mantis_64");
    common::open_frames_from(&mut controller, "mantis-64", "default_fuse_mantis_64", 3);
    assert!(controller.start_fuse());
    common::wait_for_settle(&mut controller, std::time::Duration::from_secs(300));
    assert!(
        controller.job_failure_message().is_none(),
        "a default fuse completes rather than failing"
    );
    assert!(
        controller
            .notifications()
            .iter()
            .all(|n| n.title.key != focusforge_gui::texts::TextKey::FramesNotAligned),
        "nothing is recorded before Keep"
    );
    assert_eq!(controller.checkpoint_count(), Some(0));
    assert_eq!(
        controller.pending_divergence(),
        Some(&MANTIS_64_UNALIGNED.map(String::from)[..])
    );

    controller.keep_fused().expect("a parked run keeps");
    let job::RunState::Fused { at, unaligned } = controller.job_view().state else {
        panic!("a kept run settles to Fused");
    };
    assert_eq!(unaligned, 2);
    assert_eq!(
        english(&job::stage_word(&controller.job_view().state, None)),
        format!("fused {at}"),
        "the bar names the run, the notice names the count"
    );
    let kept: Vec<_> = controller
        .notifications()
        .iter()
        .filter(|n| {
            n.title
                == focusforge_gui::texts::Text::new(
                    focusforge_gui::texts::TextKey::FramesNotAligned,
                )
                .count(2)
        })
        .collect();
    assert_eq!(kept.len(), 1, "keeping records the count once");
    assert_eq!(kept[0].kind, focusforge_gui::notifications::Kind::Warning);
    assert_eq!(
        focusforge_gui::texts::english(&kept[0].message),
        "",
        "the title says it all"
    );
    assert!(kept[0].project_title.is_some());
    let summary = controller.last_alignment().expect("a completed run");
    assert_eq!(
        (summary.source.as_str(), summary.backend.as_str()),
        ("computed", "cpu")
    );
    assert_eq!(summary.unaligned, 2);
    assert_eq!(summary.rerun, None);
}

/// The run state of tab `index`, read by selecting it.
fn tab_run(controller: &mut AppController, index: usize) -> job::RunState {
    controller.select_project(index);
    controller.job_view().state
}

/// Polls until some tab holds a parked run, within the budget a mantis-64
/// fuse needs.
fn settle_until_parked(controller: &mut AppController) {
    let start = Instant::now();
    while !controller.parked_run_waiting() {
        controller.settle_job();
        assert!(
            start.elapsed() < Duration::from_secs(60),
            "no run parked within the budget"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

const MANTIS_64_UNALIGNED: [&str; 2] = ["00.tif", "02.tif"];

/// Tab 0 parks at its question on the default aligner; `tails` are the tabs
/// queued behind it, each `true` for `dummy-align` and `false` for the
/// default aligner. Checks the queue head runs while tab 0 waits and every
/// tab settles to an outcome of its own, then answers each question.
fn queue_behind_a_park(name: &str, tails: &[bool], keep_first: bool, answer_while_live: bool) {
    let mut c = scratch_controller(name);
    common::open_frames_from(&mut c, "mantis-64", &format!("{name}_head"), 3);
    for (i, dummy) in tails.iter().enumerate() {
        let tab = format!("{name}_{i}");
        if *dummy {
            open_mantis64_tab(&mut c, &tab, 3);
        } else {
            common::open_frames_from(&mut c, "mantis-64", &tab, 3);
        }
    }
    c.set_slow_run(2, Duration::from_secs(1));
    c.select_project(0);
    assert!(c.start_fuse());
    for i in 1..=tails.len() {
        c.select_project(i);
        assert!(c.start_fuse(), "tab {i} joins the queue");
        assert_eq!(
            c.job_view().state,
            job::RunState::Queued { position: i + 1 }
        );
    }

    settle_until_parked(&mut c);
    assert_eq!(tab_run(&mut c, 1), job::RunState::Running, "the head runs");
    assert!(c.parked_run_waiting(), "tab 0's park counts from tab 1");
    for i in 2..=tails.len() {
        assert_eq!(tab_run(&mut c, i), job::RunState::Queued { position: i });
    }
    c.select_project(0);
    assert_eq!(
        c.pending_divergence(),
        Some(&MANTIS_64_UNALIGNED.map(String::from)[..])
    );
    let answer_first = |c: &mut AppController| {
        c.select_project(0);
        if keep_first {
            c.keep_fused().expect("tab 0's park keeps");
            assert_eq!(c.checkpoint_count(), Some(1));
        } else {
            c.discard_fused();
            assert_eq!(c.checkpoint_count(), Some(0));
        }
        assert_eq!(c.pending_divergence(), None);
    };
    if answer_while_live {
        answer_first(&mut c);
    }

    settle_all(&mut c);
    assert!(c.last_refusal().is_none());
    for (i, dummy) in tails.iter().enumerate() {
        c.select_project(i + 1);
        if *dummy {
            assert_eq!(c.checkpoint_count(), Some(1), "tab {} fused", i + 1);
            assert_eq!(c.pending_divergence(), None);
        } else {
            assert_eq!(c.checkpoint_count(), Some(0));
            assert_eq!(
                c.pending_divergence(),
                Some(&MANTIS_64_UNALIGNED.map(String::from)[..]),
                "tab {} parks at its own question",
                i + 1
            );
        }
    }
    if !answer_while_live {
        assert!(c.parked_run_waiting(), "tab 0 is still waiting");
        c.select_project(0);
        assert_eq!(
            c.pending_divergence(),
            Some(&MANTIS_64_UNALIGNED.map(String::from)[..])
        );
        answer_first(&mut c);
    }
    for (i, dummy) in tails.iter().enumerate() {
        if !dummy {
            c.select_project(i + 1);
            c.keep_fused().expect("the tail's own park keeps");
            assert_eq!(c.checkpoint_count(), Some(1));
        }
    }
    assert!(!c.parked_run_waiting(), "every question is answered");
    assert!(!c.work_pending());
}

#[test]
fn queued_tab_runs_past_a_keep_question() {
    // Queue lengths 1 and 2, `dummy-align` and the default aligner on the
    // promoted tabs, Keep and Discard on tab 0, answered during and after
    // the promoted run.
    queue_behind_a_park("queue_past_park_a", &[true], true, true);
    queue_behind_a_park("queue_past_park_b", &[false], false, false);
    queue_behind_a_park("queue_past_park_c", &[true, false], true, false);
    queue_behind_a_park("queue_past_park_d", &[false, true], false, true);
}

/// Tab 0 parked, tab 1 running slowly, tabs 2 and 3 queued behind it.
fn parked_tab_with_two_queued(name: &str) -> AppController {
    let mut c = scratch_controller(name);
    common::open_frames_from(&mut c, "mantis-64", &format!("{name}_head"), 3);
    for i in 0..3 {
        open_mantis64_tab(&mut c, &format!("{name}_{i}"), 3);
    }
    c.set_slow_run(2, Duration::from_secs(1));
    c.select_project(0);
    assert!(c.start_fuse());
    for i in 1..=3 {
        c.select_project(i);
        assert!(c.start_fuse());
    }
    settle_until_parked(&mut c);
    assert_eq!(tab_run(&mut c, 1), job::RunState::Running);
    c
}

#[test]
fn queue_survives_closing_a_parked_tab() {
    let mut c = parked_tab_with_two_queued("queue_close_parked");
    c.request_close(0);
    assert!(!c.parked_run_waiting(), "closing drops the park");
    assert_eq!(c.project_tabs().len(), 3);
    assert_eq!(tab_run(&mut c, 0), job::RunState::Running);
    assert_eq!(tab_run(&mut c, 1), job::RunState::Queued { position: 2 });
    assert_eq!(tab_run(&mut c, 2), job::RunState::Queued { position: 3 });
    settle_all(&mut c);
    assert!(!c.work_pending());
    for i in 0..3 {
        c.select_project(i);
        assert_eq!(c.checkpoint_count(), Some(1), "tab {i} ran exactly once");
    }
}

#[test]
fn queue_survives_cancelling_a_queued_tab() {
    let mut c = parked_tab_with_two_queued("queue_cancel_queued");
    c.select_project(2);
    c.cancel_fuse();
    assert_eq!(c.job_view().state, job::RunState::Idle);
    assert_eq!(tab_run(&mut c, 3), job::RunState::Queued { position: 2 });
    assert!(c.parked_run_waiting(), "tab 0 still waits");
    settle_all(&mut c);
    assert!(!c.work_pending());
    for (i, runs) in [(1, 1), (2, 0), (3, 1)] {
        c.select_project(i);
        assert_eq!(c.checkpoint_count(), Some(runs), "tab {i}");
    }
    c.select_project(0);
    assert_eq!(
        c.pending_divergence(),
        Some(&MANTIS_64_UNALIGNED.map(String::from)[..])
    );
}

#[test]
fn a_clean_run_raises_no_unaligned_notice() {
    let mut controller = scratch_controller("clean_run_no_notice");
    open_mantis64_tab(&mut controller, "clean_run_no_notice", 3);
    assert!(controller.start_fuse());
    settle_all(&mut controller);
    assert!(
        controller
            .notifications()
            .iter()
            .all(|n| n.title.key != focusforge_gui::texts::TextKey::FramesNotAligned),
        "a clean run records no unaligned notice"
    );
    assert_eq!(
        controller
            .last_alignment()
            .expect("a completed run")
            .unaligned,
        0
    );
}

#[test]
fn an_unresolved_align_id_is_refused_before_any_run() {
    let mut controller = scratch_controller("unresolved_align_id");
    open_mantis64_tab(&mut controller, "unresolved_align_id", 2);
    controller.set_align_algorithm("");
    assert!(!controller.start_fuse());
    assert!(!controller.any_job_running());
    assert!(
        controller
            .last_refusal()
            .is_some_and(|m| !english(m).is_empty()),
        "the refusal must be reported"
    );
    assert_eq!(
        controller.job_view().state,
        focusforge_gui::job::RunState::Idle
    );
}

// ---------------------------------------------------------------------
// Both panes' shared geometry: one image size and one viewport, whichever
// frame is selected, however the tab is zoomed or panned, and for a frame
// added after the tab's last fuse.
// ---------------------------------------------------------------------

/// `frame_draw` and `plane_draw` return the same visible source rect and the
/// same pane-local placement -- both panes drawing through the one shared
/// [`focusforge_gui::viewport::Viewport`].
fn assert_panes_correspond(controller: &AppController, case: &str) {
    let frame = controller
        .frame_draw()
        .unwrap_or_else(|| panic!("{case}: frame_draw must draw"));
    let plane = controller
        .plane_draw()
        .unwrap_or_else(|| panic!("{case}: plane_draw must draw"));
    assert_eq!(frame.src, plane.src, "{case}: same visible source rect");
    assert_eq!(frame.dst, plane.dst, "{case}: same pane-local placement");
}

/// On a tab holding a composite, `frame_draw` and `plane_draw` return the
/// same image size and the same visible source rect for every zoom step and
/// pan, whichever frame is selected; before the first fuse the left pane
/// still uses the raw frame's size.
#[test]
fn frame_and_plane_panes_share_one_size_and_rect() {
    let mut controller = scratch_controller("shared_pane_geometry");
    open_mantis64_tab(&mut controller, "shared_pane_geometry", 3);
    let left = PaneRect {
        x: 0.0,
        y: 0.0,
        width: 300.0,
        height: 300.0,
        scale_factor: 1.0,
    };
    let right = PaneRect {
        x: 308.0,
        y: 0.0,
        width: 300.0,
        height: 300.0,
        scale_factor: 1.0,
    };
    controller.set_pane_geometry(left, right);

    assert_eq!(
        controller.frame_draw().unwrap().src,
        (0, 0, 64, 64),
        "before any fuse the left pane draws the raw frame's own size"
    );
    assert_panes_correspond(
        &controller,
        "before any fuse (no composite exists yet to actually render)",
    );

    assert!(controller.start_fuse());
    settle_all(&mut controller);
    assert_eq!(controller.checkpoint_count(), Some(1));
    // `commit_held` clears the viewport so the next fit re-derives it from
    // the new composite's own extent; re-installing the same pane geometry
    // re-fits it.
    controller.set_pane_geometry(left, right);

    for frame in 0..3 {
        controller.select_frame(frame);
        assert_panes_correspond(&controller, &format!("frame {frame} at fit"));

        while !controller.at_max_zoom() {
            controller.zoom_in();
        }
        assert_panes_correspond(&controller, &format!("frame {frame} at max zoom"));

        while !controller.at_min_zoom() {
            controller.zoom_out();
        }
        assert_panes_correspond(&controller, &format!("frame {frame} at min zoom"));

        controller.fit();
    }

    controller.zoom_in();
    controller.wheel(
        0.0,
        60.0,
        0.0,
        0.0,
        Modifiers {
            shift: true,
            ..Modifiers::NONE
        },
    );
    assert_panes_correspond(&controller, "after a pan");
}

/// A frame with no recorded transform (added to the tab after its last
/// fuse) is drawn through identity at the composite's crop, so the panes
/// still share one size.
#[test]
fn post_fuse_frame_uses_identity_at_the_composite_crop() {
    let mut controller = scratch_controller("post_fuse_frame");
    let root = open_fused_tab(&mut controller, "post_fuse_frame", 3);
    // A fuse now auto-enters Editor on the viewed tab; back out to Stacking
    // so `add_frames` below (Stacking-only) actually extends the frame set.
    controller.set_mode(ShellMode::Stacking);

    // The `editor_mode_requires_the_fused_frame_set` pattern: a missing
    // frame still lands in `tab.frames` (`apply_add_frames` runs
    // unconditionally) but refuses the re-fuse `start_fuse` would need to
    // give it its own transform, so the held checkpoint stays as it was.
    let added = root.join("post_fuse_added.tif");
    focusforge_core::io::test_frames::write_frame_with_capture_time(&added, 4, 4, None)
        .expect("a synthetic frame must write");
    common::add_and_settle(&mut controller, std::slice::from_ref(&added))
        .expect("the add must not refuse");
    fs::remove_file(&added).expect("the added frame must delete");
    assert!(
        !controller.confirm_frame_change(),
        "a missing frame refuses the re-fuse"
    );
    assert_eq!(
        controller.checkpoint_count(),
        Some(1),
        "no newer checkpoint lands"
    );

    controller.select_frame(3);
    let view = controller
        .selected_frame_view()
        .expect("a fused tab's selected frame always has a view");
    assert_eq!(
        view.transform,
        job::Transform::identity(),
        "a frame added after the fuse has no recorded transform"
    );
    let origin = controller
        .held_checkpoints()
        .last()
        .unwrap()
        .registration
        .origin();
    assert_eq!(view.origin, origin, "the composite's own crop origin");

    controller.set_pane_geometry(
        PaneRect {
            x: 0.0,
            y: 0.0,
            width: 300.0,
            height: 300.0,
            scale_factor: 1.0,
        },
        PaneRect {
            x: 308.0,
            y: 0.0,
            width: 300.0,
            height: 300.0,
            scale_factor: 1.0,
        },
    );
    controller.fit();
    assert_panes_correspond(&controller, "the added frame at identity");
}

// ---------------------------------------------------------------------
// The brush on a fused mantis-64 tab: strokes, brush controls, the cursor,
// the pipette, undo/redo, the live preview and the commit pass.
// ---------------------------------------------------------------------

use std::num::NonZeroU32;

use focusforge_core::io::{TiffSpec, TiffStack, TiffWriter};
use focusforge_core::retouch::blend;
use focusforge_core::retouch::footprint;
use focusforge_core::zmap::{NO_SOURCE, ZMapInfo, ZMapWriter};
use focusforge_gui::canvas::overlay_edited;
use focusforge_gui::input_map::{Button, Modifiers, PointerKind};
use focusforge_gui::viewport::{PaneDraw, PaneRect};

/// The mantis-64 frames' own extent, which both panes draw at before any
/// fuse. This fixture's fuse (3 frames, `dummy-align`'s integer x-shifts,
/// cropped) leaves a `MAP_WIDTH` x `MAP_HEIGHT` composite -- the frames'
/// common area, a little smaller, anchored at a non-zero crop origin --
/// which both panes draw at once the tab holds one.
const FRAME: u32 = 64;
/// The composite this fixture's fuse always produces -- measured once
/// against `open_fused_tab(name, 3)` over `mantis-64`, not re-derived per
/// test.
const MAP_WIDTH: u32 = 58;
const MAP_HEIGHT: u32 = 60;
const SCALE: f32 = 4.0;
/// Each pane is `MAP_WIDTH` x `MAP_HEIGHT` at exactly 400 %, with a `BAND`
/// px band above and below it, so every image point below that sits on a
/// quarter-pixel grid maps to and from the screen without rounding.
const PANE_WIDTH: f32 = MAP_WIDTH as f32 * SCALE;
const BAND: f32 = (320.0 - MAP_HEIGHT as f32 * SCALE) / 2.0;
const LEFT: PaneRect = PaneRect {
    x: 0.0,
    y: 0.0,
    width: PANE_WIDTH,
    height: 320.0,
    scale_factor: 1.0,
};
const RIGHT: PaneRect = PaneRect {
    x: PANE_WIDTH + 8.0,
    y: 0.0,
    width: PANE_WIDTH,
    height: 320.0,
    scale_factor: 1.0,
};
const NO_MODS: Modifiers = Modifiers::NONE;
const CTRL: Modifiers = Modifiers {
    ctrl: true,
    ..Modifiers::NONE
};
const CTRL_SHIFT: Modifiers = Modifiers {
    ctrl: true,
    shift: true,
    ..Modifiers::NONE
};
const SHIFT: Modifiers = Modifiers {
    shift: true,
    ..Modifiers::NONE
};
const ALT: Modifiers = Modifiers {
    alt: true,
    ..Modifiers::NONE
};

/// Binds `Alt + Wheel` to the brush softness in editor mode; the shipped
/// table leaves softness without a wheel binding.
fn bind_softness_to_alt_wheel(controller: &mut AppController) {
    use focusforge_gui::input_map::{Action, Binding, InputTable, Trigger};
    let mut table = InputTable::default();
    table.bindings.push(Binding {
        trigger: Trigger::Wheel(ALT),
        stacking: None,
        editor: Some(Action::BrushSoftness),
    });
    controller.install_input_table(table);
}

/// The active tab's whole fused map.
fn map_rect(controller: &AppController) -> Rect {
    let info = controller.edit_session().unwrap().info();
    Rect::new(0, 0, info.width(), info.height())
}

/// The screen point over the right pane whose paint point is image
/// `(x, y)` -- pixel centres sit on integers.
fn at(x: f32, y: f32) -> (f32, f32) {
    at_pane(RIGHT, x, y)
}

/// The screen point over `pane` whose paint point is image `(x, y)` -- both
/// panes draw at one size and one source rect, so `at`'s own formula holds
/// over either pane's rect, not just the right's.
fn at_pane(pane: PaneRect, x: f32, y: f32) -> (f32, f32) {
    (
        pane.x + (x + 0.5) * SCALE,
        pane.y + BAND + (y + 0.5) * SCALE,
    )
}

/// A fused three-frame mantis-64 tab in editor mode, both panes installed,
/// its resident display tiles 16 px so strokes cross tile edges.
fn open_editor(name: &str) -> (AppController, PathBuf) {
    open_editor_on(name, None)
}

/// [`open_editor`] over a run of fuse method `method` instead of the default.
fn open_editor_on(name: &str, method: Option<&str>) -> (AppController, PathBuf) {
    let mut controller = scratch_controller(name);
    controller.set_resident_tile_size_for_test(16);
    let root = open_fused_tab_on(&mut controller, name, 3, method);
    controller.set_pane_geometry(LEFT, RIGHT);
    assert!(controller.set_mode(ShellMode::Editor));
    let map = map_rect(&controller);
    let draw = controller.plane_draw().expect("the fused tab draws");
    assert_eq!(draw.src, (0, 0, map.width, map.height));
    assert_eq!(
        draw.dst,
        (
            0.0,
            BAND,
            map.width as f32 * SCALE,
            map.height as f32 * SCALE
        ),
        "the whole composite at 400 %"
    );
    (controller, root)
}

/// Sets `Size` through the brush flyout's logarithmic slider.
fn set_size(controller: &mut AppController, size: f32) {
    set_brush_through_flyout(controller, "size", f64::from(size));
}

fn press(controller: &mut AppController, point: (f32, f32)) {
    controller.pointer(PointerKind::Down, Button::Left, point.0, point.1, NO_MODS);
}

fn release(controller: &mut AppController, point: (f32, f32)) {
    controller.pointer(PointerKind::Up, Button::Left, point.0, point.1, NO_MODS);
}

/// A left drag through image points `path`, one motion event per point, over
/// the right pane.
fn drag(controller: &mut AppController, path: &[(f32, f32)]) {
    drag_on(controller, RIGHT, path);
}

/// A left drag through image points `path` as drawn over `pane`.
fn drag_on(controller: &mut AppController, pane: PaneRect, path: &[(f32, f32)]) {
    let screen: Vec<(f32, f32)> = path.iter().map(|&(x, y)| at_pane(pane, x, y)).collect();
    drag_screen(controller, &screen);
}

/// A left drag through screen points, one motion event per point.
fn drag_screen(controller: &mut AppController, screen: &[(f32, f32)]) {
    press(controller, screen[0]);
    for &(x, y) in &screen[1..] {
        controller.pointer_moved(x, y);
    }
    release(controller, *screen.last().unwrap());
    common::settle_region_renders(controller);
}

fn ops(controller: &AppController) -> Vec<Op> {
    controller.edit_session().unwrap().ops().cloned().collect()
}

/// `rect` of the RGB TIFF at `path`.
fn read_plane(path: &Path, rect: Rect) -> Vec<u16> {
    let stack = TiffStack::open_files(&[path.to_path_buf()]).unwrap();
    let mut plane = vec![0u16; (rect.width * rect.height * 3) as usize];
    stack.read_tile_into(0, rect, &mut plane).unwrap();
    plane
}

/// The tab's sealed planes and raw frames, read straight from disk, plus the
/// registration a stroke's own region render reads each raw frame through.
struct Sealed {
    map: Rect,
    /// The raw frames' width, the stride of `frames`.
    frame_width: u32,
    indices: Vec<u16>,
    composite: Vec<u16>,
    frames: Vec<Vec<u16>>,
    registration: job::Registration,
}

impl Sealed {
    fn read(controller: &mut AppController, root: &Path) -> Self {
        let registration = controller
            .held_checkpoints()
            .last()
            .expect("a fused tab holds at least one checkpoint")
            .registration
            .clone();
        Self::read_with(controller, root, registration)
    }

    /// [`Self::read`] for a tab whose checkpoints are saved, so the
    /// registration of the row in view is given.
    fn read_with(
        controller: &mut AppController,
        root: &Path,
        registration: job::Registration,
    ) -> Self {
        let map = map_rect(controller);
        let stack = TiffStack::open(root).expect("the tab root holds the frames");
        let (frame_width, frame_height) = stack.dimensions();
        let frame = Rect::new(0, 0, frame_width, frame_height);
        let (composite, zmap) = controller.materialize_active_tab_planes().unwrap();
        Sealed {
            map,
            frame_width,
            indices: read_whole_zmap(&zmap),
            composite: read_plane(&composite, map),
            frames: (0..stack.len())
                .map(|i| read_plane(&root.join(format!("{i:02}.tif")), frame))
                .collect(),
            registration,
        }
    }

    /// What the renderer shows at step 1 over the whole image: the
    /// controller's own resident tiles overlaid on the sealed composite.
    fn displayed(&self, controller: &AppController) -> Vec<u16> {
        let view = controller.edited_view().unwrap();
        let mut samples = self.composite.clone();
        overlay_edited(&mut samples, self.map, NonZeroU32::MIN, 3, view.tiles, None);
        samples
    }

    /// Frame `frame` over the whole map, read at its own registered
    /// transform and the crop origin, the same view a stroke blends from.
    /// `dummy-align`'s shifts are exact integer translations, so the mapped
    /// point always lands on a source pixel centre with no rounding error.
    fn frame_view(&self, frame: usize) -> Vec<u16> {
        let origin = self.registration.origin();
        let mut out = vec![0u16; (self.map.width * self.map.height * 3) as usize];
        for i in 0..(self.map.width * self.map.height) as usize {
            let (x, y) = (i as u32 % self.map.width, i as u32 / self.map.width);
            let (rx, ry) = ((x + origin.0) as f64, (y + origin.1) as f64);
            let (fx, fy) = self
                .registration
                .transform(frame)
                .map_point(rx, ry)
                .expect("dummy-align's integer shifts never cross the horizon");
            let f = ((fy.round() as u32 * self.frame_width + fx.round() as u32) * 3) as usize;
            out[i * 3..i * 3 + 3].copy_from_slice(&self.frames[frame][f..f + 3]);
        }
        out
    }

    /// `op` blended over `out`, a whole-map composite, from its frame.
    fn blend_over(&self, out: &mut [u16], op: &Op, info: ZMapInfo) {
        let frame = blend::source_frame(op).expect("only frame strokes are blended");
        let src = self.frame_view(usize::from(frame));
        blend::apply(op, info, self.map, out, self.map, &src, 3).unwrap();
    }

    /// The reference: the sealed composite with each of `ops` blended over
    /// it in order from its frame.
    fn expected(&self, ops: &[Op], info: ZMapInfo) -> Vec<u16> {
        let mut out = self.composite.clone();
        for op in ops {
            self.blend_over(&mut out, op, info);
        }
        out
    }

    fn assert_shown(&self, controller: &AppController, case: &str) {
        let info = controller.edit_session().unwrap().info();
        assert!(
            self.displayed(controller) == self.expected(&ops(controller), info),
            "{case}: the displayed composite differs from the reference"
        );
    }
}

/// What the renderer shows over the whole image: the tab's sealed composite
/// under the controller's resident tiles.
fn displayed_whole(controller: &mut AppController) -> Vec<u16> {
    let map = map_rect(controller);
    let (composite, _) = controller.materialize_active_tab_planes().unwrap();
    let mut samples = read_plane(&composite, map);
    let view = controller.edited_view().unwrap();
    overlay_edited(&mut samples, map, NonZeroU32::MIN, 3, view.tiles, None);
    samples
}

/// The head checkpoint of the saved project at `path`, rendered whole by the
/// one function every export and view goes through.
fn saved_render(path: &Path) -> Vec<u16> {
    saved_render_at(path, &saved(path).checkpoint().id.clone())
}

/// Checkpoint `id` of the saved project at `path`, rendered whole.
fn saved_render_at(path: &Path, id: &str) -> Vec<u16> {
    let mut project = saved(path);
    let image = project::CheckpointImage::prepare(&project, id).expect("the checkpoint prepares");
    let full = image.full();
    let mut out = vec![0u16; (full.width * full.height * 3) as usize];
    image
        .render(Some(&mut project), full, &mut |band: &[u16], rect: Rect| {
            let row = rect.width as usize * 3;
            for y in 0..rect.height as usize {
                let at = ((rect.y as usize + y) * full.width as usize + rect.x as usize) * 3;
                out[at..at + row].copy_from_slice(&band[y * row..(y + 1) * row]);
            }
            Ok(())
        })
        .expect("the checkpoint renders");
    out
}

/// A drag through image points `path` with a flush and a settle after every
/// motion, so each segment is a tick of its own.
fn drag_ticked(controller: &mut AppController, path: &[(f32, f32)]) {
    press(controller, at(path[0].0, path[0].1));
    for &(x, y) in &path[1..] {
        let (sx, sy) = at(x, y);
        controller.pointer_moved(sx, sy);
        controller.flush_live_stroke();
        common::settle_region_renders(controller);
    }
    let last = path[path.len() - 1];
    release(controller, at(last.0, last.1));
    common::settle_region_renders(controller);
}

fn rounded(points: &[(f32, f32)]) -> Vec<Point> {
    let mut out: Vec<Point> = Vec::new();
    for &(x, y) in points {
        let p = Point {
            x: x.round() as i32,
            y: y.round() as i32,
        };
        if out.last() != Some(&p) {
            out.push(p);
        }
    }
    out
}

#[test]
fn drag_produces_one_brush_stroke() {
    let (mut c, _) = open_editor("brush_one_stroke");
    set_size(&mut c, 8.0);
    set_brush_through_flyout(&mut c, "softness", 25.0);
    c.select_frame(2);
    let radius = c.brush_toolbar_view().size / 2.0;

    let line: Vec<(f32, f32)> = (0..=20)
        .map(|i| (10.0 + 1.5 * i as f32, 10.0 + i as f32))
        .collect();
    drag(&mut c, &line);
    assert_eq!(
        ops(&c),
        vec![Op::frame_stroke(2, rounded(&line), radius, 0.25)],
        "one op, its path the rounded trace, one point per event"
    );

    drag(&mut c, &[(20.0, 21.0)]);
    assert_eq!(
        ops(&c).last(),
        Some(&Op::frame_stroke(
            2,
            vec![Point { x: 20, y: 21 }],
            radius,
            0.25
        )),
        "a press-release with no motion is a one-point op"
    );
    assert_eq!(ops(&c).len(), 2);

    press(&mut c, (100.0, 100.0));
    c.pointer_moved(RIGHT.x + 50.0, 100.0);
    c.flush_live_stroke();
    release(&mut c, (RIGHT.x + 50.0, 100.0));
    common::settle_region_renders(&mut c);
    assert_eq!(ops(&c).len(), 3, "a drag starting on the left pane");
    assert!(
        matches!(
            ops(&c).last(),
            Some(Op::BrushStroke {
                source: StrokeSource::Frame(2),
                ..
            })
        ),
        "it paints the selected source"
    );
}

/// Opens the first two mantis-64 frames cropped to `width` x `height` as a
/// new active tab.
fn open_cropped_tab(controller: &mut AppController, name: &str, width: u32, height: u32) {
    let root = common::tree(&format!("{name}_frames"));
    let crop = Rect::new(0, 0, width, height);
    for i in 0..2 {
        let stack = TiffStack::open_files(&[common::fixture_frame("mantis-64", i)]).unwrap();
        let mut samples = vec![0u16; (width * height * 3) as usize];
        stack.read_tile_into(0, crop, &mut samples).unwrap();
        let spec = TiffSpec {
            width,
            height,
            samples_per_pixel: 3,
            description: None,
        };
        let mut writer = TiffWriter::create(&root.join(format!("{i:02}.tif")), spec).unwrap();
        writer.write_tile(crop, &samples).unwrap();
        writer.finish().unwrap();
    }
    assert!(matches!(
        common::open_and_settle(controller, &[root]),
        OpenOutcome::Opened(_)
    ));
}

#[test]
fn brush_controls_convert_to_storage_units() {
    let (mut c, _) = open_editor("brush_units");
    let size = |c: &AppController| c.brush_toolbar_view().size;
    let soft = |c: &AppController| c.brush_toolbar_view().soft;
    let map = map_rect(&c);
    let ceiling = map.width.min(map.height);
    assert!(
        ceiling < FRAME,
        "the fused image is the frames' common area"
    );
    let view = c.brush_toolbar_view();
    assert_eq!(
        (view.size_ceiling, view.size, view.soft),
        (ceiling, ceiling as f32, 30.0),
        "the ceiling is the fused image's shorter side, the default min(64, ceiling)"
    );
    let ceiling = ceiling as f32;

    c.toggle_function_flyout(FunctionId::BRUSH);
    c.flyout_fraction_changed("size", 0.5);
    let view = c.brush_toolbar_view();
    assert!((view.size - ceiling.sqrt()).abs() < 1e-3, "{}", view.size);
    assert!((view.size_fraction - 0.5).abs() < 1e-5);
    c.flyout_fraction_changed("size", 1.0);
    assert_eq!(size(&c), ceiling, "the track's right end is the ceiling");
    c.flyout_fraction_changed("size", 0.0);
    assert_eq!(size(&c), 1.0);

    let quarter_octave = 2f32.powf(0.25);
    c.flyout_fraction_changed("size", 0.5);
    let s = size(&c);
    c.wheel(0.0, 60.0, 0.0, 0.0, SHIFT);
    assert!((size(&c) - s * quarter_octave).abs() < 1e-3);
    c.wheel(0.0, -120.0, 0.0, 0.0, SHIFT);
    assert!((size(&c) - s / quarter_octave).abs() < 1e-3);
    c.flyout_fraction_changed("size", 1.0);
    c.wheel(0.0, 60.0, 0.0, 0.0, SHIFT);
    assert_eq!(size(&c), ceiling, "clamped at the ceiling");
    c.flyout_fraction_changed("size", 0.0);
    c.wheel(0.0, -60.0, 0.0, 0.0, SHIFT);
    assert_eq!(size(&c), 1.0, "clamped at 1 px");

    assert_eq!(
        {
            c.wheel(0.0, 60.0, 0.0, 0.0, ALT);
            soft(&c)
        },
        30.0,
        "the shipped table binds no wheel to softness"
    );
    bind_softness_to_alt_wheel(&mut c);
    c.wheel(0.0, 60.0, 0.0, 0.0, ALT);
    assert_eq!(soft(&c), 35.0);
    c.flyout_fraction_changed("softness", 1.0);
    c.wheel(0.0, 60.0, 0.0, 0.0, ALT);
    assert_eq!(soft(&c), 100.0, "clamped at 100");
    c.flyout_fraction_changed("softness", 0.0);
    c.wheel(0.0, -60.0, 0.0, 0.0, ALT);
    assert_eq!(soft(&c), 0.0, "clamped at 0");

    c.flyout_fraction_changed("size", 0.5);
    c.flyout_fraction_changed("softness", 0.4);
    c.close_function_flyout();
    let view = c.brush_toolbar_view();
    for press_at in [(17.0, 42.0), (17.4, 41.6)] {
        drag(&mut c, &[press_at]);
        assert_eq!(
            ops(&c).last(),
            Some(&Op::frame_stroke(
                c.brush_source().unwrap(),
                vec![Point { x: 17, y: 42 }],
                view.size / 2.0,
                view.soft / 100.0
            )),
            "pressed at {press_at:?}"
        );
    }

    c.select_frame(2);
    c.wheel(0.0, 60.0, 0.0, 0.0, CTRL);
    assert_eq!(c.brush_source(), Some(1), "Ctrl + Wheel steps the source");
    c.wheel(0.0, 120.0, 0.0, 0.0, CTRL);
    assert_eq!(
        c.source_checkpoint().as_deref(),
        Some("held:0"),
        "two rows up from frame 1 passes frame 0 and lands on the Results row"
    );
    assert_eq!(c.brush_source(), Some(1), "the frame selection is kept");

    let mut narrow = scratch_controller("brush_units_narrow");
    open_cropped_tab(&mut narrow, "brush_units_narrow", 40, 24);
    narrow.set_align_algorithm("dummy-align");
    assert!(narrow.start_fuse());
    settle_all(&mut narrow);
    let held = narrow
        .held_checkpoints()
        .last()
        .cloned()
        .expect("the narrow tab fuses");
    let narrow_ceiling = held.width.min(held.height);
    assert!(held.width > held.height, "a non-square fused image");
    let view = narrow.brush_toolbar_view();
    assert_eq!(
        (view.size_ceiling, view.size),
        (narrow_ceiling, narrow_ceiling as f32)
    );
    narrow.toggle_function_flyout(FunctionId::BRUSH);
    narrow.flyout_fraction_changed("size", 1.0);
    assert_eq!(size(&narrow), narrow_ceiling as f32);
}

#[test]
fn plain_wheel_over_the_images_list_steps_the_source_frame_in_both_modes() {
    let mut stacking = scratch_controller("images_wheel_stacking");
    open_mantis64_tab(&mut stacking, "images_wheel_stacking", 3);
    stacking.select_frame(2);
    assert!(stacking.images_list_wheel(2, 60.0));
    assert_eq!(
        stacking.frame_pane_label(),
        "01.tif",
        "plain wheel over the list steps the source in stacking mode, matching \
         Ctrl + Wheel's own direction"
    );
    assert!(stacking.images_list_wheel(1, 120.0));
    assert_eq!(
        stacking.frame_pane_label(),
        "00.tif",
        "clamped to the frame list"
    );

    let (mut editor, _) = open_editor("images_wheel_editor");
    editor.select_frame(2);
    let row = frame_row(&editor, 2);
    assert!(editor.images_list_wheel(row, 60.0));
    assert_eq!(
        editor.frame_pane_label(),
        "01.tif",
        "the same wheel steps the source in editor mode too, with no Ctrl needed"
    );
}

#[test]
fn list_stepping_crosses_between_frames_and_the_results_group() {
    let (mut c, _) = open_editor("list_step_cross");
    let edited = common::panel_selected(&c);
    let events = record_events(&mut c);
    let ckpt = [(RowKind::Checkpoint, Some("held:0".to_string()), None)];

    c.select_frame(0);
    c.select_adjacent_image_row(-1);
    assert_eq!(c.source_checkpoint().as_deref(), Some("held:0"));
    assert_eq!(
        selected_rows(&c),
        ckpt,
        "up from frame 0 lands on the Results row"
    );
    assert!(
        ops(&c).is_empty(),
        "choosing the source records no frame stroke"
    );
    assert_eq!(common::panel_selected(&c), edited, "no restore");
    assert!(!checkpoints_changed(&events));

    c.select_adjacent_image_row(-1);
    assert_eq!(selected_rows(&c), ckpt, "the first row up is a no-op");

    c.select_adjacent_image_row(1);
    assert_eq!(c.source_checkpoint(), None);
    assert_eq!(selected_rows(&c), [(RowKind::Frame, None, Some(0))]);

    c.select_frame(2);
    c.select_adjacent_image_row(1);
    assert_eq!(
        selected_rows(&c),
        [(RowKind::Frame, None, Some(2))],
        "last row down"
    );

    // A checkpoint source steps from its own row, not from the selected frame.
    c.select_image_row(checkpoint_row(&c, "held:0"));
    c.select_adjacent_image_row(1);
    assert_eq!(selected_rows(&c), [(RowKind::Frame, None, Some(0))]);
}

#[test]
fn list_stepping_reaches_every_held_row_and_skips_headings() {
    let mut c = common::controller_with_frames("list_step_held", 3);
    common::fuse(&mut c);
    common::open_session(&mut c);
    common::retouch(&mut c, &[20]);
    let keys: Vec<String> = c
        .images_panel()
        .rows
        .iter()
        .filter(|row| row.kind == RowKind::Checkpoint)
        .map(|row| row.key.clone().unwrap())
        .collect();
    assert!(keys.contains(&"held:0".to_string()) && keys.contains(&"held:1".to_string()));

    c.select_frame(0);
    for key in keys.iter().rev() {
        c.select_adjacent_image_row(-1);
        assert_eq!(c.source_checkpoint().as_ref(), Some(key));
    }
    c.select_adjacent_image_row(-1);
    assert_eq!(
        c.source_checkpoint().as_ref(),
        keys.first(),
        "Results heading is no stop"
    );
    for key in keys.iter().skip(1) {
        c.select_adjacent_image_row(1);
        assert_eq!(c.source_checkpoint().as_ref(), Some(key));
    }
    c.select_adjacent_image_row(1);
    assert_eq!(
        selected_rows(&c),
        [(RowKind::Frame, None, Some(0))],
        "Frames heading is no stop"
    );
}

#[test]
fn collapsed_results_gives_no_checkpoint_stop() {
    let (mut c, _) = open_editor("list_step_collapsed");
    c.select_frame(0);
    c.select_image_row(0);
    assert!(c.images_panel().rows[0].collapsed);
    c.select_adjacent_image_row(-1);
    assert_eq!(selected_rows(&c), [(RowKind::Frame, None, Some(0))]);
    assert_eq!(c.source_checkpoint(), None);
    let first = frame_row(&c, 0);
    assert!(
        !c.images_list_wheel(first, 60.0),
        "no row above: the list scrolls"
    );

    // A checkpoint source hidden by the fold steps from the selected frame.
    c.select_image_row(0);
    c.select_frame(1);
    c.select_image_row(checkpoint_row(&c, "held:0"));
    c.select_image_row(0);
    assert!(c.images_panel().rows[0].collapsed);
    c.select_adjacent_image_row(1);
    assert_eq!(selected_rows(&c), [(RowKind::Frame, None, Some(2))]);
    assert_eq!(c.source_checkpoint(), None);
}

#[test]
fn plain_wheel_steps_the_one_list_and_defers_to_scrolling_at_its_ends() {
    let (mut c, _) = open_editor("list_wheel_groups");
    let events = record_events(&mut c);
    let ckpt = [(RowKind::Checkpoint, Some("held:0".to_string()), None)];
    c.select_frame(0);
    let first_frame = frame_row(&c, 0);
    assert!(c.images_list_wheel(first_frame, 60.0));
    assert_eq!(selected_rows(&c), ckpt, "wheel up from frame 0");
    assert!(ops(&c).is_empty());
    assert!(!checkpoints_changed(&events));

    let at = checkpoint_row(&c, "held:0");
    assert!(
        !c.images_list_wheel(at, 60.0),
        "first row up scrolls the list"
    );
    assert_eq!(selected_rows(&c), ckpt);
    assert!(
        c.images_list_wheel(at, -30.0),
        "a sub-detent tick is consumed"
    );
    assert_eq!(selected_rows(&c), ckpt, "without stepping");
    assert!(c.images_list_wheel(at, -30.0));
    assert_eq!(selected_rows(&c), [(RowKind::Frame, None, Some(0))]);

    let rows = c.images_panel().rows;
    let frames_heading = rows
        .iter()
        .position(|row| row.kind == RowKind::FramesHeading)
        .unwrap();
    for over in [0, frames_heading, rows.len()] {
        assert!(
            !c.images_list_wheel(over, 60.0),
            "row {over} scrolls natively"
        );
        assert!(
            !c.images_list_wheel(over, -60.0),
            "row {over} scrolls natively"
        );
    }
    assert_eq!(selected_rows(&c), [(RowKind::Frame, None, Some(0))]);

    c.select_frame(2);
    let last = frame_row(&c, 2);
    assert!(
        !c.images_list_wheel(last, -60.0),
        "last row down scrolls the list"
    );
    assert_eq!(selected_rows(&c), [(RowKind::Frame, None, Some(2))]);

    // A checkpoint source steps from its own row.
    c.select_image_row(at);
    assert!(c.images_list_wheel(at, -60.0));
    assert_eq!(selected_rows(&c), [(RowKind::Frame, None, Some(0))]);
    assert_eq!(c.source_checkpoint(), None);
}

#[test]
fn plain_wheel_skips_unresolved_frames_in_stacking() {
    let mut c = scratch_controller("list_wheel_unresolved");
    let root = open_mantis64_tab(&mut c, "list_wheel_unresolved", 3);
    fs::remove_file(root.join("01.tif")).unwrap();
    assert!(!c.start_fuse(), "the missing source is refused");
    assert!(c.images_panel().rows[1].unresolved);
    assert!(
        c.images_panel()
            .rows
            .iter()
            .all(|row| row.kind == RowKind::Frame)
    );

    c.select_frame(2);
    assert!(c.images_list_wheel(2, 60.0));
    assert_eq!(
        c.frame_pane_label(),
        "00.tif",
        "the unresolved frame is no stop"
    );
    assert!(!c.images_list_wheel(0, 60.0), "first row up");
    c.select_frame(2);
    assert!(!c.images_list_wheel(2, -60.0), "last row down");
}

#[test]
fn ctrl_wheel_over_the_canvas_steps_the_one_list() {
    let (mut c, _) = open_editor("ctrl_wheel_list");
    let events = record_events(&mut c);
    let ckpt = [(RowKind::Checkpoint, Some("held:0".to_string()), None)];

    c.select_frame(0);
    c.wheel(0.0, 60.0, 0.0, 0.0, CTRL);
    assert_eq!(
        selected_rows(&c),
        ckpt,
        "up from frame 0 lands on the Results row"
    );
    assert!(ops(&c).is_empty());
    assert!(!checkpoints_changed(&events));
    c.wheel(0.0, 60.0, 0.0, 0.0, CTRL);
    assert_eq!(selected_rows(&c), ckpt, "first row: no-op");

    c.wheel(0.0, -30.0, 0.0, 0.0, CTRL);
    assert_eq!(selected_rows(&c), ckpt, "a sub-detent tick does not step");
    c.wheel(0.0, -30.0, 0.0, 0.0, CTRL);
    assert_eq!(selected_rows(&c), [(RowKind::Frame, None, Some(0))]);
    assert_eq!(c.source_checkpoint(), None);

    c.select_frame(2);
    c.wheel(0.0, -60.0, 0.0, 0.0, CTRL);
    assert_eq!(
        selected_rows(&c),
        [(RowKind::Frame, None, Some(2))],
        "last row: no-op"
    );
}

#[test]
fn image_preview_opening_a_short_list_after_a_scrolled_long_list_keeps_bounds_valid() {
    let mut controller = scratch_controller("image_preview_tab_window");
    open_many_timed_frames(&mut controller, "image_preview_first", 1_000);
    controller.install_appearance(AppearanceSettings {
        presentation: SourcePresentation::ImageList,
        ..AppearanceSettings::default()
    });
    controller.set_images_viewport_height(IMAGE_LIST_ROW_HEIGHT);
    controller.select_frame(500);
    controller.images_viewport_scrolled(500.0 * IMAGE_LIST_ROW_HEIGHT);

    open_many_timed_frames(&mut controller, "image_preview_short", 1);
    assert_eq!(controller.frame_pane_label(), "0000.tif");
    assert_eq!(controller.images_scroll_y(), 0.0);
}

#[test]
fn image_preview_opening_an_empty_list_after_a_scrolled_long_list_keeps_bounds_valid() {
    let mut controller = scratch_controller("image_preview_empty_tab_window");
    open_many_timed_frames(&mut controller, "image_preview_empty_first", 1_000);
    controller.install_appearance(AppearanceSettings {
        presentation: SourcePresentation::ImageList,
        ..AppearanceSettings::default()
    });
    controller.set_images_viewport_height(IMAGE_LIST_ROW_HEIGHT);
    controller.select_frame(500);
    controller.images_viewport_scrolled(500.0 * IMAGE_LIST_ROW_HEIGHT);

    open_many_timed_frames(&mut controller, "image_preview_empty_second", 1);
    controller.remove_frame(0);
    assert!(controller.images_panel().rows.is_empty());

    controller.select_project(0);
    controller.select_project(1);
    assert!(controller.images_panel().rows.is_empty());
    assert_eq!(controller.images_scroll_y(), 0.0);
}

#[test]
fn tab_switches_and_active_closes_reanchor_image_preview_windows() {
    let mut controller = scratch_controller("image_preview_tab_window");
    open_many_timed_frames(&mut controller, "image_preview_first", 1_000);
    controller.install_appearance(AppearanceSettings {
        presentation: SourcePresentation::ImageList,
        ..AppearanceSettings::default()
    });
    controller.set_images_viewport_height(IMAGE_LIST_ROW_HEIGHT);
    controller.select_frame(500);
    controller.images_viewport_scrolled(500.0 * IMAGE_LIST_ROW_HEIGHT);

    open_many_timed_frames(&mut controller, "image_preview_second", 1_000);
    controller.select_frame(800);
    controller.images_viewport_scrolled(800.0 * IMAGE_LIST_ROW_HEIGHT);
    controller.select_project(0);
    assert_eq!(controller.frame_pane_label(), "0500.tif");
    assert_eq!(controller.images_scroll_y(), 500.0 * IMAGE_LIST_ROW_HEIGHT);

    controller.select_project(1);
    controller.close_project(1);
    assert_eq!(controller.active_project(), Some(0));
    assert_eq!(controller.frame_pane_label(), "0500.tif");
    controller.refresh_source_previews();
    assert_eq!(controller.images_scroll_y(), 500.0 * IMAGE_LIST_ROW_HEIGHT);
}

// ---------------------------------------------------------------------
// The editor's `Images` legend and the overlay controls.
// ---------------------------------------------------------------------

use focusforge_gui::canvas::OverlayDraw;
use focusforge_gui::images::{FrameSort, IMAGE_LIST_ROW_HEIGHT, ImageRow, RowKind};

/// The frame rows of the editor list, in frame order: the Results and Frames
/// headings and the checkpoint rows between them are left out.
fn frame_rows(controller: &AppController) -> Vec<ImageRow> {
    controller
        .images_panel()
        .rows
        .into_iter()
        .filter(|row| row.kind == RowKind::Frame)
        .collect()
}

#[test]
fn legend_rows_carry_the_z_map_palette() {
    let mut c = scratch_controller("legend_palette");
    open_fused_tab(&mut c, "legend_palette", 3);
    // Excluded after the fuse: the Z-Map is unchanged, so the legend must
    // still list, number and colour this frame like any other source.
    c.toggle_frame_excluded(1);
    assert!(c.set_mode(ShellMode::Editor));

    let rows = frame_rows(&c);
    assert_eq!(rows.len(), 3);
    let table = focusforge_core::zmap::overlay_table(3, None);
    for (i, row) in rows.iter().enumerate() {
        assert_eq!(
            row.chip, table[i],
            "row {i}'s colour must come from the Z-Map palette"
        );
        assert_eq!(
            row.chip,
            focusforge_core::zmap::source_color(i as u16, 3),
            "row {i} must equal source_color(i, n) with nothing soloed"
        );
        assert_eq!(row.trailing_text, (i + 1).to_string());
    }
    assert!(
        !rows[1].excluded,
        "an exclusion made after the fuse changes no Z-Map source"
    );
}

#[test]
fn legend_header_states() {
    let mut c = scratch_controller("legend_header");
    open_fused_tab(&mut c, "legend_header", 3);
    // A fuse now auto-enters Editor on the viewed tab; back out to Stacking
    // so the "before" half of this test observes the Stacking-mode legend.
    c.set_mode(ShellMode::Stacking);
    c.toggle_frame_excluded(1);
    let stacking = c.images_panel();
    assert_eq!(stacking.header_count, 3);
    assert_eq!(
        stacking.header_excluded,
        Some(1),
        "stacking keeps the exclusion count"
    );

    assert!(c.set_mode(ShellMode::Editor));
    let legend = c.images_panel();
    assert_eq!(legend.header_count, 3);
    assert_eq!(
        legend.header_excluded, None,
        "the editor drops the exclusion count"
    );

    // `images_panel()` runs a fused tab through this same pure builder, so
    // one frame needs no real fuse.
    let one = focusforge_gui::images::build_model(
        &[PathBuf::from("00.tif")],
        &[false],
        None,
        true,
        &std::collections::HashMap::new(),
        focusforge_gui::images::ROW_HEIGHT,
        None,
    );
    assert_eq!((one.header_count, one.header_excluded), (1, None));
}

#[test]
fn legend_lists_only_frames_and_rejects_a_position_past_them() {
    let mut c = scratch_controller("legend_no_source");
    open_fused_tab(&mut c, "legend_no_source", 3);
    c.set_mode(ShellMode::Stacking);
    assert!(c.set_mode(ShellMode::Editor));
    assert_eq!(
        frame_rows(&c).len(),
        3,
        "the legend holds one row per frame"
    );

    let before = c.brush_source();
    c.select_frame(3);
    assert_eq!(
        before,
        c.brush_source(),
        "select_frame(N) past the frame list changes nothing"
    );
    // A pipette pick landing on `NO_SOURCE` leaving the source unchanged is
    // covered by `pipette_reads_and_appends_nothing`.
}

#[test]
fn legend_current_source_row_follows_all_inputs() {
    let (mut c, _) = open_editor("legend_wash");
    let selected_row = |c: &AppController| {
        let panel = c.images_panel();
        let selected: Vec<_> = panel.rows.iter().filter(|row| row.selected).collect();
        assert_eq!(selected.len(), 1, "exactly one row carries the wash");
        assert_eq!(selected[0].kind, RowKind::Frame);
        let frame = selected[0].frame.expect("a frame row names its frame");
        assert_eq!(
            Some(frame as u16),
            c.brush_source(),
            "the washed row is always the brush source"
        );
        frame
    };

    c.select_frame(2);
    assert_eq!(selected_row(&c), 2, "a row click moves the wash");

    c.wheel(0.0, 60.0, 0.0, 0.0, CTRL);
    assert_eq!(selected_row(&c), 1, "Ctrl + Wheel moves the wash");

    let map = map_rect(&c);
    let zmap = c.held_checkpoints().last().unwrap().zmap.clone();
    let indices = read_whole_zmap(&zmap);
    let differing = |current: u16| {
        (0..map.height)
            .flat_map(|y| (0..map.width).map(move |x| (x, y)))
            .find_map(|(x, y)| {
                let index = indices[(y * map.width + x) as usize];
                (index != current && index != NO_SOURCE).then_some(((x as f32, y as f32), index))
            })
            .expect("the fused map names more than one source")
    };

    let (pixel, picked) = differing(c.brush_source().unwrap());
    c.select_function(FunctionId::Pipette);
    drag(&mut c, &[pixel]);
    assert_eq!(c.brush_source(), Some(picked), "the armed click picks");
    assert_eq!(
        selected_row(&c),
        picked as usize,
        "a pipette pick moves the wash"
    );

    let (pixel, picked) = differing(c.brush_source().unwrap());
    let alt_click_point = at(pixel.0, pixel.1);
    c.pointer(
        PointerKind::Down,
        Button::Left,
        alt_click_point.0,
        alt_click_point.1,
        ALT,
    );
    c.pointer(
        PointerKind::Up,
        Button::Left,
        alt_click_point.0,
        alt_click_point.1,
        ALT,
    );
    assert_eq!(c.brush_source(), Some(picked), "Alt + click picks");
    assert_eq!(
        selected_row(&c),
        picked as usize,
        "Alt + click moves the wash"
    );
}

#[test]
fn legend_has_no_mutation_affordances() {
    let (mut c, _) = open_editor("legend_no_mutation");
    let before = c.images_panel();
    c.toggle_frame_excluded(0);
    c.remove_frame(0);
    c.move_frame(0, 1);
    c.set_frame_sort(FrameSort::Name);
    assert!(
        matches!(
            c.add_frames(&[PathBuf::from("/tmp/does-not-matter.tif")]),
            Err(focusforge_gui::entry::ImportRefused::NotStacking)
        ),
        "editor mode refuses an add outright"
    );
    assert_eq!(
        c.images_panel(),
        before,
        "no mutation reaches the legend in editor mode"
    );
    assert!(c.pending_frame_change().is_none());
}

/// The `Composite` overlay's draw for `sources` fused sources at `opacity`.
fn overlay_for(sources: u32, opacity: f32) -> OverlayDraw {
    OverlayDraw {
        table: focusforge_core::zmap::overlay_table(sources, None),
        ops: Arc::from([]),
        checkpoint_colors: Arc::default(),
        alpha: focusforge_core::display::alpha_from_opacity(opacity),
        origin: None,
        checkpoint_sources: Default::default(),
        ops_key: Default::default(),
        peaking: None,
    }
}

#[test]
fn overlay_draws_in_stacking_on_a_fused_tab() {
    let mut c = scratch_controller("overlay_stacking");
    open_fused_tab(&mut c, "overlay_stacking", 3);
    assert!(c.set_mode(ShellMode::Editor));
    c.set_overlay_opacity_fraction(0.3);
    c.set_overlay_on(true);
    let in_editor = c.overlay_draw();

    assert!(c.set_mode(ShellMode::Stacking));
    assert_eq!(c.mode(), ShellMode::Stacking);
    assert!(c.overlay_available());
    assert_eq!(c.overlay_draw(), Some(overlay_for(3, 0.3)));
    assert_eq!(
        c.overlay_draw(),
        in_editor,
        "stacking draws what editor mode draws for the same state"
    );
}

#[test]
fn overlay_unavailable_without_a_finished_fuse() {
    let mut c = scratch_controller("overlay_unavailable");
    c.set_overlay_on(true);
    assert!(!c.overlay_available(), "no tab");
    assert_eq!(c.overlay_draw(), None, "no tab, toggle on");

    open_mantis64_tab(&mut c, "overlay_unavailable", 3);
    assert_eq!(c.checkpoint_count(), Some(0));
    assert!(!c.overlay_available(), "frames added, never fused");
    assert_eq!(c.overlay_draw(), None, "no checkpoint, toggle on");

    assert!(c.start_fuse());
    assert!(!c.overlay_available(), "the first fuse is still running");
    assert_eq!(c.overlay_draw(), None, "first fuse running, toggle on");
    settle_all(&mut c);
    assert!(c.overlay_available(), "the fuse finished");
    assert!(c.overlay_draw().is_some());
}

#[test]
fn overlay_follows_the_active_tab() {
    let mut c = scratch_controller("overlay_tabs");
    open_fused_tab(&mut c, "overlay_tabs_fused", 3);
    assert!(c.set_mode(ShellMode::Stacking));
    c.set_overlay_on(true);
    assert_eq!(c.overlay_draw(), Some(overlay_for(3, 0.65)));

    open_mantis64_tab(&mut c, "overlay_tabs_unfused", 2);
    assert_eq!(c.active_project(), Some(1));
    assert!(!c.overlay_available());
    assert_eq!(c.overlay_draw(), None, "the unfused tab draws nothing");
    assert!(c.overlay_view().on, "the toggle is untouched");

    c.select_project(0);
    assert!(c.overlay_available());
    assert_eq!(
        c.overlay_draw(),
        Some(overlay_for(3, 0.65)),
        "back on the fused tab the overlay draws again"
    );
}

#[test]
fn overlay_counts_fused_sources_not_frames() {
    let mut c = scratch_controller("overlay_sources");
    open_fused_tab(&mut c, "overlay_sources", 2);
    assert!(c.set_mode(ShellMode::Stacking));
    c.set_overlay_on(true);

    common::add_and_settle(&mut c, &[common::fixture_frame("mantis-64", 2)])
        .expect("the add must not refuse");
    assert!(c.pending_frame_change().is_some(), "a checkpoint exists");
    assert!(c.confirm_frame_change());
    assert_eq!(common::frame_rows(&c).len(), 3, "the frame was added");
    assert_eq!(
        c.overlay_draw(),
        Some(overlay_for(2, 0.65)),
        "the table stays sized by the fused sources"
    );
}

#[test]
fn overlay_controls_match_the_render_parameters() {
    let mut c = scratch_controller("overlay_params");
    open_fused_tab(&mut c, "overlay_params", 3);
    assert!(c.set_mode(ShellMode::Stacking));
    assert_eq!(c.mode(), ShellMode::Stacking);
    assert_eq!(
        c.overlay_draw(),
        None,
        "stacking mode draws nothing until the toggle is on"
    );
    assert!(
        !c.overlay_view().on,
        "a fresh session opens with the overlay off"
    );
    assert_eq!(c.overlay_view().opacity, 0.65, "65% once turned on");

    assert!(c.set_mode(ShellMode::Editor));
    assert_eq!(
        c.overlay_draw(),
        None,
        "the fresh-session default stays off in editor mode too"
    );

    c.set_overlay_opacity_fraction(0.3);
    assert_eq!(c.overlay_draw(), None, "still off");

    c.set_overlay_on(true);
    assert_eq!(
        c.overlay_draw(),
        Some(OverlayDraw {
            table: focusforge_core::zmap::overlay_table(3, None),
            ops: Arc::from([]),
            checkpoint_colors: Arc::default(),
            alpha: focusforge_core::display::alpha_from_opacity(0.3),
            origin: None,
            checkpoint_sources: Default::default(),
            ops_key: Default::default(),
            peaking: None,
        }),
        "matches display::overlay_cpu's own blend, with no solo source"
    );

    c.set_overlay_on(false);
    assert_eq!(c.overlay_draw(), None, "turning it back off");
}

#[test]
fn cursor_geometry_follows_radius_softness_and_zoom() {
    let (mut c, _) = open_editor("brush_cursor");
    let ceiling = c.brush_toolbar_view().size_ceiling;
    set_brush_through_flyout(&mut c, "size", f64::from(ceiling).sqrt());
    set_brush_through_flyout(&mut c, "softness", 25.0);
    let radius = c.brush_toolbar_view().size / 2.0;
    for scale in [4.0f32, 5.0] {
        if scale == 5.0 {
            c.zoom_in();
        }
        let draw = c.plane_draw().unwrap();
        assert_eq!(draw.dst.2 / draw.src.2 as f32, scale);
        let view = c.brush_cursor_view().unwrap();
        let ring = radius * scale;
        let core = radius * 0.75 * scale;
        assert_eq!(
            view.extent,
            2.0 * (ring + 1.0).max(FRAC_1_SQRT_2 * ring + 18.0)
        );
        assert!(
            view.ring_commands
                .contains(&format!("A {ring:.2} {ring:.2}")),
            "{}",
            view.ring_commands
        );
        assert!(view.ring_commands.matches('M').count() > 1, "dashed");
        assert!(
            view.core_commands
                .contains(&format!("A {core:.2} {core:.2}")),
            "{}",
            view.core_commands
        );
    }

    set_brush_through_flyout(&mut c, "softness", 0.0);
    let view = c.brush_cursor_view().unwrap();
    let ring = radius * 5.0;
    assert!(view.ring_commands.is_empty(), "no ring at softness 0");
    assert_eq!(view.core_commands.matches('M').count(), 1);
    assert!(
        view.core_commands
            .contains(&format!("A {ring:.2} {ring:.2}"))
    );

    set_brush_through_flyout(&mut c, "softness", 50.0);
    c.pointer(
        PointerKind::Move,
        Button::Left,
        RIGHT.x + 20.0,
        60.0,
        NO_MODS,
    );
    let here = c.brush_cursor_view().unwrap();
    c.pointer(
        PointerKind::Move,
        Button::Left,
        RIGHT.x + 190.0,
        250.0,
        NO_MODS,
    );
    let moved = c.brush_cursor_view().unwrap();
    assert_eq!(moved.extent, here.extent);
    assert_eq!(moved.ring_commands, here.ring_commands);
    assert_eq!(moved.core_commands, here.core_commands);
    assert_ne!(moved.composite_position, here.composite_position);
}

/// The tag each `BrushMode` shows on the cursor.
const MODE_TAGS: [(BrushMode, &str); 4] = [
    (BrushMode::Normal, "N"),
    (BrushMode::Lighten, "L"),
    (BrushMode::Darken, "D"),
    (BrushMode::Detail, "T"),
];

fn cursor_tag(c: &AppController) -> &'static str {
    c.brush_cursor_view().unwrap().mode_tag
}

#[test]
fn brush_cursor_view_carries_the_mode_tag() {
    use focusforge_gui::input_map::{Action, InputTable};
    let (mut c, _) = open_editor("brush_cursor_tag");

    for (mode, tag) in MODE_TAGS {
        c.set_brush_mode(mode);
        assert_eq!(cursor_tag(&c), tag, "set_brush_mode({mode:?})");
    }
    for (key, (mode, tag)) in ["1", "2", "3", "4"].into_iter().zip(MODE_TAGS) {
        c.key(true, key, NO_MODS);
        assert_eq!(c.brush_toolbar_view().mode, mode, "key {key}");
        assert_eq!(cursor_tag(&c), tag, "key {key}");
    }

    // Rebinding key 1 moves the tag with it.
    let mut table = InputTable::default();
    let row = table
        .bindings
        .iter_mut()
        .find(|b| b.editor == Some(Action::BrushModeNormal))
        .unwrap();
    row.editor = Some(Action::BrushModeDarken);
    c.install_input_table(table);
    c.key(true, "1", NO_MODS);
    assert_eq!(cursor_tag(&c), "D", "key 1 rebound to Darken");

    // No tag while the pipette is armed or Alt is held.
    c.select_function(FunctionId::Pipette);
    assert_eq!(cursor_tag(&c), "", "pipette armed");
    c.select_function(FunctionId::BRUSH);
    assert_eq!(cursor_tag(&c), "D");
    let (x, y) = at(20.0, 30.0);
    c.pointer(PointerKind::Move, Button::Left, x, y, ALT);
    assert_eq!(cursor_tag(&c), "", "Alt held");
    c.pointer(PointerKind::Move, Button::Left, x, y, NO_MODS);
    assert_eq!(cursor_tag(&c), "D", "Alt released");

    // The chip sits outside the ring's 45 degree point, at two radii (chip
    // bound and ring bound) and two zooms.
    for size in [4.0f32, 120.0] {
        set_size(&mut c, size);
        let radius = c.brush_toolbar_view().size / 2.0;
        for scale in [4.0f32, 5.0] {
            if scale == 5.0 {
                c.zoom_in();
            }
            let view = c.brush_cursor_view().unwrap();
            let ring = radius * scale;
            let expected = view.extent / 2.0 + FRAC_1_SQRT_2 * ring + 2.0;
            assert!(
                (view.tag_origin - expected).abs() < 1e-3,
                "size {size} scale {scale}: {} vs {expected}",
                view.tag_origin
            );
        }
        c.zoom_out();
    }
}

#[test]
fn mode_keys_drive_the_next_stroke_but_not_the_live_one() {
    let (mut c, _) = open_editor("brush_mode_keys");
    set_size(&mut c, 6.0);
    c.select_frame(1);
    c.set_overlay_on(true);
    let opacity = c.brush_toolbar_view().opacity / 100.0;

    c.key(true, "2", NO_MODS);
    press(&mut c, at(10.0, 10.0));
    let (x, y) = at(14.0, 16.0);
    c.pointer_moved(x, y);

    c.key(true, "3", NO_MODS);
    let (x, y) = at(20.0, 20.0);
    c.pointer_moved(x, y);
    c.flush_live_stroke();

    assert_eq!(c.brush_toolbar_view().mode, BrushMode::Darken);
    assert_eq!(cursor_tag(&c), "D", "the tag follows the key mid-stroke");
    let live = c
        .edit_session()
        .unwrap()
        .stroke
        .as_ref()
        .expect("a live stroke");
    assert_eq!(
        live.mode(),
        BrushMode::Lighten,
        "the live stroke keeps its mode"
    );
    let drawn = c.overlay_draw().expect("the overlay is on").ops;
    assert_eq!(
        looks(&drawn[drawn.len() - 1..]),
        vec![(BrushMode::Lighten, opacity)],
        "the overlay op"
    );

    release(&mut c, at(20.0, 20.0));
    common::settle_region_renders(&mut c);
    assert_eq!(looks(&ops(&c)), vec![(BrushMode::Lighten, opacity)]);

    drag(&mut c, &[(40.0, 10.0), (40.0, 20.0)]);
    assert_eq!(
        looks(&ops(&c)),
        vec![(BrushMode::Lighten, opacity), (BrushMode::Darken, opacity)],
        "the next stroke carries the key-selected mode"
    );
}

#[test]
fn pipette_reads_and_appends_nothing() {
    let mut c = scratch_controller("brush_pipette");
    // Fused with a decoy tab active at settle time, so the auto-entry into
    // Editor a commit now triggers skips tab 0 (it isn't the viewed tab) --
    // its edit session must open fresh below, after the Z-Map is rewritten,
    // not stale from commit time.
    open_mantis64_tab(&mut c, "brush_pipette", 3);
    assert!(c.start_fuse());
    open_mantis64_tab(&mut c, "brush_pipette_decoy", 2);
    settle_all(&mut c);
    c.select_project(0);
    assert_eq!(c.checkpoint_count(), Some(1), "brush_pipette must fuse");
    assert_eq!(
        c.mode(),
        ShellMode::Stacking,
        "tab 0 was not the viewed tab at settle"
    );
    // An 8 x 8 block of `NO_SOURCE` in the sealed map's top-left corner.
    let zmap = c.held_checkpoints().last().unwrap().zmap.clone();
    let info = ZMapReader::open(&zmap).unwrap().info();
    let (width, height) = (info.width(), info.height());
    let mut sealed = read_whole_zmap(&zmap);
    for y in 0..8 {
        for x in 0..8 {
            sealed[(y * width + x) as usize] = NO_SOURCE;
        }
    }
    let map = Rect::new(0, 0, width, height);
    let mut writer = ZMapWriter::create(&zmap, info).unwrap();
    writer.write_tile(map, &sealed).unwrap();
    writer.finish().unwrap();
    c.set_pane_geometry(LEFT, RIGHT);
    common::enter_editor(&mut c);

    set_size(&mut c, 4.0);
    c.select_frame(1);
    drag(&mut c, &[(40.0, 40.0), (50.0, 44.0)]);
    c.select_frame(2);
    drag(&mut c, &[(20.0, 50.0), (30.0, 55.0)]);
    c.undo();
    let state = |c: &AppController| (ops(c), c.edit_session().unwrap().can_redo());
    let before = state(&c);
    assert!(before.1, "one stroke waits on the redo stack");
    let differing = |source: u16| {
        (8..height)
            .flat_map(|y| (8..width).map(move |x| (x, y)))
            .find(|&(x, y)| {
                let index = sealed[(y * width + x) as usize];
                index != source && index != NO_SOURCE
            })
            .map(|(x, y)| ((x as f32, y as f32), sealed[(y * width + x) as usize]))
            .expect("the fused map names more than one source")
    };
    let off_image = (RIGHT.x + 100.0, 8.0);

    c.select_function(FunctionId::Pipette);
    assert!(c.brush_toolbar_view().picking);
    let (pixel, picked) = differing(c.brush_source().unwrap());
    let events = record_events(&mut c);
    drag(&mut c, &[pixel]);
    assert_eq!(c.brush_source(), Some(picked), "the armed click picks");
    assert!(!c.brush_toolbar_view().picking, "and disarms the pipette");
    assert!(
        events.lock().unwrap().contains(&ShellEvent::EditorChanged),
        "the toolbar hears the disarm"
    );
    assert_eq!(state(&c), before);
    c.select_function(FunctionId::Pipette);
    drag(&mut c, &[(30.0, 30.0), (40.0, 36.0), (50.0, 30.0)]);
    assert_eq!(state(&c), before, "a drag with the pipette armed");
    assert!(!c.brush_toolbar_view().picking);
    let source = c.brush_source();
    c.select_function(FunctionId::Pipette);
    drag(&mut c, &[(3.0, 3.0)]);
    assert_eq!(c.brush_source(), source, "NO_SOURCE under the pointer");
    assert!(!c.brush_toolbar_view().picking, "a missed pick disarms too");
    c.select_function(FunctionId::Pipette);
    press(&mut c, off_image);
    release(&mut c, off_image);
    assert_eq!(c.brush_source(), source, "a point off the image");
    assert!(!c.brush_toolbar_view().picking);

    let alt_click = |c: &mut AppController, point: (f32, f32)| {
        c.pointer(PointerKind::Down, Button::Left, point.0, point.1, ALT);
        c.pointer(PointerKind::Up, Button::Left, point.0, point.1, ALT);
    };
    let (pixel, picked) = differing(c.brush_source().unwrap());
    alt_click(&mut c, at(pixel.0, pixel.1));
    assert_eq!(c.brush_source(), Some(picked), "Alt + click picks");
    assert!(!c.brush_toolbar_view().picking, "without arming");
    c.select_function(FunctionId::Pipette);
    let (pixel, picked) = differing(c.brush_source().unwrap());
    alt_click(&mut c, at(pixel.0, pixel.1));
    assert_eq!(c.brush_source(), Some(picked));
    assert!(
        c.brush_toolbar_view().picking,
        "Alt + click leaves an armed pipette armed"
    );
    c.select_function(FunctionId::BRUSH);
    alt_click(&mut c, at(3.0, 3.0));
    alt_click(&mut c, off_image);
    assert_eq!(c.brush_source(), Some(picked));
    assert_eq!(state(&c), before);

    c.key(true, "z", CTRL);
    assert!(
        ops(&c).is_empty(),
        "Ctrl + Z undoes the stroke before the picks"
    );
    assert_eq!(c.brush_source(), Some(picked), "and leaves the pick");

    c.select_function(FunctionId::Pipette);
    let (pixel, picked) = differing(c.brush_source().unwrap());
    drag(&mut c, &[pixel]);
    assert!(ops(&c).is_empty(), "the pick opens no stroke");
    drag(&mut c, &[(40.0, 40.0), (50.0, 44.0)]);
    assert!(
        matches!(
            ops(&c)[..],
            [Op::BrushStroke {
                source: StrokeSource::Frame(source_id),
                ..
            }] if source_id == picked
        ),
        "the next drag paints with the picked source: {:?}",
        ops(&c)
    );
}

/// A saved fuse row whose Z-Map blob fails to decode still renders, opens
/// the editor and takes strokes; only the overlay and the pipette's reading
/// off every stroke are lost.
#[test]
fn zmap_unreadable_leaves_the_image_working() {
    use focusforge_gui::canvas::CanvasFeed;

    let mut c = scratch_controller("zmap_unreadable");
    open_fused_tab(&mut c, "zmap_unreadable_frames", 3);
    let (path, older, _head) = common::save_two_fuses(&mut c);
    common::corrupt_blob(&path, &saved_zmap_blob(&path, &older));

    let mut c = reopen(&path, "zmap_unreadable_reopened");
    c.set_pane_geometry(LEFT, RIGHT);
    c.set_overlay_on(true);
    let row = row_index(&c, &older);
    c.select_checkpoint_row(row);
    assert!(matches!(c.canvas_feed(None), CanvasFeed::Clear));
    assert!(c.overlay_available(), "the row's planes are still pending");
    common::settle_render(&mut c);
    match c.canvas_feed(None) {
        CanvasFeed::Load {
            composite, zmap, ..
        } => {
            assert!(composite.is_file(), "the composite loads");
            assert_eq!(zmap, None, "without a Z-Map");
        }
        other => panic!("the settled row must load, got {other:?}"),
    }
    assert!(!c.overlay_available(), "no Z-Map, no overlay");
    assert_eq!(c.overlay_draw(), None);

    common::enter_editor(&mut c);
    c.select_frame(1);
    common::paint(
        &mut c,
        Op::frame_stroke(1, vec![Point { x: 20, y: 20 }], 4.0, 0.0),
    );
    assert_eq!(ops(&c).len(), 1, "a stroke appends");
    let (sx, sy) = at(50.0, 50.0);
    c.pointer(PointerKind::Down, Button::Left, sx, sy, ALT);
    c.pointer(PointerKind::Up, Button::Left, sx, sy, ALT);
    assert_eq!(
        c.brush_source(),
        Some(1),
        "a pick off every stroke reads nothing"
    );
}

#[test]
fn pipette_reads_the_overlay() {
    let (mut c, _) = open_editor("pipette_overlay");
    let zmap = c.held_checkpoints().last().unwrap().zmap.clone();
    let stored = read_whole_zmap(&zmap);
    let info = ZMapReader::open(&zmap).unwrap().info();
    let (width, height) = (info.width(), info.height());
    let (x, y, under) = (8..height - 8)
        .flat_map(|y| (8..width - 8).map(move |x| (x, y)))
        .find_map(|(x, y)| {
            let source = stored[(y * width + x) as usize];
            (source != NO_SOURCE).then_some((x, y, source))
        })
        .expect("the fused map names a source away from its edge");
    let painter = (under + 1) % 3;
    set_size(&mut c, 8.0);
    set_brush_through_flyout(&mut c, "softness", 0.0);
    c.select_frame(usize::from(painter));
    let (px, py) = (x as f32, y as f32);
    drag(&mut c, &[(px - 3.0, py), (px, py), (px + 3.0, py)]);
    assert!(
        matches!(
            ops(&c)[..],
            [Op::BrushStroke {
                source: StrokeSource::Frame(source_id),
                ..
            }] if source_id == painter
        ),
        "a stroke from another frame covers the pixel"
    );

    // A pixel clear of the stroke whose stored frame is neither the painter's
    // nor absent.
    let (ox, oy, off) = (0..height)
        .flat_map(|y| (0..width).map(move |x| (x, y)))
        .find_map(|(x, y)| {
            let source = stored[(y * width + x) as usize];
            let clear = x.abs_diff(px as u32) > 16 || y.abs_diff(py as u32) > 16;
            (clear && source != NO_SOURCE && source != painter).then_some((x, y, source))
        })
        .expect("the map names another frame clear of the stroke");
    let (off_x, off_y) = (ox as f32, oy as f32);

    let alt_click = |c: &mut AppController, (x, y): (f32, f32)| {
        let (sx, sy) = at(x, y);
        c.pointer(PointerKind::Down, Button::Left, sx, sy, ALT);
        c.pointer(PointerKind::Up, Button::Left, sx, sy, ALT);
    };
    c.select_frame(usize::from(under));
    alt_click(&mut c, (px, py));
    assert_eq!(
        c.brush_source(),
        Some(painter),
        "Alt + click over the stroke reads the frame the overlay shows"
    );
    c.select_frame(usize::from(painter));
    alt_click(&mut c, (off_x, off_y));
    assert_eq!(
        c.brush_source(),
        Some(off),
        "Alt + click off every stroke reads the stored map"
    );

    c.select_frame(usize::from(under));
    c.select_function(FunctionId::Pipette);
    let (sx, sy) = at(px, py);
    c.pointer(PointerKind::Move, Button::Left, sx, sy, NO_MODS);
    assert_eq!(
        c.brush_cursor_view().unwrap().pick_color,
        job::source_color(painter, c.frame_count().unwrap()),
        "the armed cursor previews the overlay's frame"
    );
    let (sx, sy) = at(off_x, off_y);
    c.pointer(PointerKind::Move, Button::Left, sx, sy, NO_MODS);
    assert_eq!(
        c.brush_cursor_view().unwrap().pick_color,
        job::source_color(off, c.frame_count().unwrap()),
        "off the stroke the cursor previews the stored frame"
    );
    drag(&mut c, &[(px, py)]);
    assert_eq!(c.brush_source(), Some(painter), "the armed pick");
    assert_eq!(ops(&c).len(), 1, "picking appends nothing");
}

#[test]
fn pipette_reads_beneath_a_checkpoint_stroke_without_a_colour() {
    let (mut c, _) = open_editor("pipette_checkpoint_source");
    let zmap = c.held_checkpoints().last().unwrap().zmap.clone();
    let stored = read_whole_zmap(&zmap);
    let info = ZMapReader::open(&zmap).unwrap().info();
    let (x, y, under) = (8..info.height() - 8)
        .flat_map(|y| (8..info.width() - 8).map(move |x| (x, y)))
        .find_map(|(x, y)| {
            let source = stored[(y * info.width() + x) as usize];
            (source != NO_SOURCE).then_some((x, y, source))
        })
        .expect("the fused map names a source away from its edge");
    let held = (under + 1) % 3;
    let stroke = Op::BrushStroke {
        source: StrokeSource::Checkpoint("0123456789abcdef0123456789abcdef".to_string()),
        path: vec![Point {
            x: x as i32,
            y: y as i32,
        }],
        radius: 8.0,
        softness: 0.0,
        mode: BrushMode::Normal,
        opacity: 1.0,
    };
    c.edit_session_mut()
        .unwrap()
        .append(stroke)
        .expect("a checkpoint stroke records as geometry");

    let alt_click = |c: &mut AppController| {
        let (sx, sy) = at(x as f32, y as f32);
        c.pointer(PointerKind::Down, Button::Left, sx, sy, ALT);
        c.pointer(PointerKind::Up, Button::Left, sx, sy, ALT);
    };
    c.select_frame(usize::from(held));
    alt_click(&mut c);
    assert_eq!(
        c.brush_source(),
        Some(under),
        "the pick reads the stored map beneath a checkpoint stroke it has no colour for"
    );
}

/// The overlay's colour at every pixel of the map: the active tab's
/// `overlay_draw()` over the stored indices at `zmap`.
fn overlay_pixels(c: &AppController, zmap: &Path) -> Vec<[u8; 3]> {
    let draw = c.overlay_draw().expect("the overlay is on");
    let info = ZMapReader::open(zmap).unwrap().info();
    let whole = Rect::new(0, 0, info.width(), info.height());
    draw.colors(info, whole, NonZeroU32::MIN, &read_whole_zmap(zmap))
}

/// Polls until the active tab's origin readers are open, have failed to
/// open, or are not wanted.
fn settle_origin_readers(c: &mut AppController) {
    let start = Instant::now();
    loop {
        c.ensure_origin_readers();
        if c.settle_origin_readers() {
            return;
        }
        assert!(
            start.elapsed() < Duration::from_secs(60),
            "the origin readers did not settle"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn alt_click_at(c: &mut AppController, (x, y): (u32, u32)) {
    let (sx, sy) = at(x as f32, y as f32);
    c.pointer(PointerKind::Down, Button::Left, sx, sy, ALT);
    c.pointer(PointerKind::Up, Button::Left, sx, sy, ALT);
}

/// A frame other than `not`, so a pick that changes nothing is told apart
/// from one that lands on `not`.
fn frame_other_than(not: &[u16]) -> usize {
    (0..3)
        .find(|f| !not.contains(&(*f as u16)))
        .expect("a frame outside the excluded ones")
}

/// A hard-edged single dab.
fn dab(source_id: u16, centre: (u32, u32), radius: f32, mode: BrushMode, opacity: f32) -> Op {
    Op::BrushStroke {
        source: StrokeSource::Frame(source_id),
        path: vec![Point {
            x: centre.0 as i32,
            y: centre.1 as i32,
        }],
        radius,
        softness: 0.0,
        mode,
        opacity,
    }
}

/// Whether `(x, y)` lies at least `margin` px inside the disc of `radius`
/// around `centre`.
fn deep_inside(centre: (u32, u32), radius: f32, margin: f32, (x, y): (u32, u32)) -> bool {
    let (dx, dy) = (x as f32 - centre.0 as f32, y as f32 - centre.1 as f32);
    (dx * dx + dy * dy).sqrt() <= radius - margin
}

/// The map pixels in row-major order.
fn map_pixels() -> impl Iterator<Item = (u32, u32)> {
    (0..MAP_HEIGHT).flat_map(|y| (0..MAP_WIDTH).map(move |x| (x, y)))
}

fn map_index((x, y): (u32, u32)) -> usize {
    (y * MAP_WIDTH + x) as usize
}

/// An editor holding one Lighten dab, with pixels deep inside it where it
/// changes the sealed composite and where it does not, each over a stored
/// source other than the stroke's.
struct LightenCase {
    zmap: PathBuf,
    stroke_source: u16,
    acts: ((u32, u32), u16),
    idle: ((u32, u32), u16),
}

fn lighten_case(name: &str, opacity: f32) -> (AppController, LightenCase) {
    const RADIUS: f32 = 10.0;
    let (mut c, root) = open_editor(name);
    let sealed = Sealed::read(&mut c, &root);
    let (composite, zmap) = c.materialize_active_tab_planes().unwrap();
    let stored = read_whole_zmap(&zmap);
    // The first source and place where the stroke is brighter than the
    // composite in some pixels and not in others.
    let candidates = (0..3)
        .flat_map(|source| [(16, 18), (29, 30), (42, 42)].map(move |centre| (source, centre)));
    for (stroke_source, centre) in candidates {
        let op = dab(stroke_source, centre, RADIUS, BrushMode::Lighten, opacity);
        let rendered = pending_render(&composite, &root, &sealed, vec![op.clone()]);
        let (mut acts, mut idle) = (None, None);
        for p in map_pixels() {
            let (i, source) = (map_index(p), stored[map_index(p)]);
            if !deep_inside(centre, RADIUS, 2.0, p)
                || source == NO_SOURCE
                || source == stroke_source
            {
                continue;
            }
            let changed = rendered[i * 3..i * 3 + 3] != sealed.composite[i * 3..i * 3 + 3];
            let slot = if changed { &mut acts } else { &mut idle };
            slot.get_or_insert((p, source));
        }
        if let (Some(acts), Some(idle)) = (acts, idle) {
            common::paint(&mut c, op);
            common::settle_region_renders(&mut c);
            return (
                c,
                LightenCase {
                    zmap,
                    stroke_source,
                    acts,
                    idle,
                },
            );
        }
    }
    panic!("no Lighten dab acts at some of its pixels and not at others");
}

#[test]
fn overlay_and_pipette_skip_a_lighten_stroke_where_it_does_not_act() {
    for (index, (opacity, overlay_on)) in [(1.0, true), (0.6, false)].into_iter().enumerate() {
        let (mut c, case) = lighten_case(&format!("lighten_skips_{index}"), opacity);
        let frames = c.frame_count().unwrap();
        c.set_overlay_on(overlay_on);
        if !overlay_on {
            // A pick requests the readers when the overlay is off.
            alt_click_at(&mut c, case.idle.0);
        }
        settle_origin_readers(&mut c);
        let expected = [
            (case.idle.0, case.idle.1),
            (case.acts.0, case.stroke_source),
        ];
        if overlay_on {
            let table = focusforge_core::zmap::overlay_table(frames, None);
            let pixels = overlay_pixels(&c, &case.zmap);
            for (p, shown) in expected {
                assert_eq!(
                    pixels[map_index(p)],
                    table[usize::from(shown)],
                    "opacity {opacity}: the overlay at {p:?}"
                );
            }
        }
        for (p, shown) in expected {
            c.select_frame(frame_other_than(&[shown]));
            alt_click_at(&mut c, p);
            assert_eq!(
                c.brush_source(),
                Some(shown),
                "opacity {opacity}: Alt + click at {p:?}"
            );
        }
        c.select_function(FunctionId::Pipette);
        for ((x, y), shown) in expected {
            let (sx, sy) = at(x as f32, y as f32);
            c.pointer(PointerKind::Move, Button::Left, sx, sy, NO_MODS);
            assert_eq!(
                c.brush_cursor_view().unwrap().pick_color,
                job::source_color(shown, frames),
                "opacity {opacity}: the armed cursor at ({x}, {y})"
            );
        }
    }
}

#[test]
fn pipette_keeps_source_when_condition_read_fails() {
    let (mut c, _root) = open_editor("origin_read_fails");
    let zmap = c.held_checkpoints().last().unwrap().zmap.clone();
    let stored = read_whole_zmap(&zmap);
    let table = focusforge_core::zmap::overlay_table(c.frame_count().unwrap(), None);
    c.set_overlay_on(true);
    let (normal_at, lighten_at) = ((14, 14), (40, 40));
    common::paint(&mut c, dab(2, normal_at, 5.0, BrushMode::Normal, 1.0));
    common::paint(&mut c, dab(1, lighten_at, 5.0, BrushMode::Lighten, 1.0));
    common::settle_region_renders(&mut c);
    // The session's mapped composite outlives the file; the readers open it again.
    let composite = c.materialize_active_tab_planes().unwrap().0;
    fs::remove_file(composite).unwrap();

    c.ensure_origin_readers();
    assert!(c.take_origin_started(), "the readers start opening");
    settle_origin_readers(&mut c);
    assert!(
        c.overlay_draw().unwrap().origin.is_none(),
        "the failed open leaves no readers"
    );
    let pixels = overlay_pixels(&c, &zmap);
    assert_eq!(
        pixels[map_index(lighten_at)],
        table[usize::from(stored[map_index(lighten_at)])],
        "the stored colour stays under the Lighten stroke"
    );
    assert_eq!(
        pixels[map_index(normal_at)],
        table[2],
        "a Normal stroke still shows its source"
    );

    let selected = frame_other_than(&[1, stored[map_index(lighten_at)]]);
    c.select_frame(selected);
    alt_click_at(&mut c, lighten_at);
    assert_eq!(
        c.brush_source(),
        Some(selected as u16),
        "a pick under the Lighten stroke changes nothing"
    );
    for _ in 0..3 {
        settle_origin_readers(&mut c);
        assert!(!c.take_origin_started(), "a failed open is not retried");
    }
}

/// Whether the active tab's origin readers read through `session`'s frames.
fn readers_share_sources(c: &AppController) -> bool {
    let origin = c
        .overlay_draw()
        .and_then(|draw| draw.origin)
        .expect("the origin readers are open");
    Arc::ptr_eq(
        &c.edit_session().expect("a session is open").sources,
        origin.0.sources(),
    )
}

#[test]
fn origin_readers_share_the_session_frame_reader() {
    let (mut c, _case) = lighten_case("origin_shares_reader", 1.0);
    c.set_overlay_on(true);
    settle_origin_readers(&mut c);
    assert!(c.take_origin_started(), "the readers opened once");
    assert!(readers_share_sources(&c), "after the Lighten dab");

    common::paint(&mut c, dab(0, (30, 30), 6.0, BrushMode::Darken, 0.6));
    common::settle_region_renders(&mut c);
    settle_origin_readers(&mut c);
    assert!(!c.take_origin_started(), "no second open");
    assert!(readers_share_sources(&c), "after the Darken dab");
}

/// A saved project over three `set` frames holding one Lighten dab over its
/// fuse.
fn saved_lighten_row(name: &str, set: &str) -> PathBuf {
    let mut c = scratch_controller(name);
    common::open_fixture_tab(&mut c, name, set, 3);
    c.set_param_value(
        "prepare",
        "equalize",
        focusforge_core::params::ParamValue::Bool(false),
    );
    assert!(c.start_fuse());
    settle_all(&mut c);
    common::enter_editor(&mut c);
    let path = save_to_proposed(&mut c);
    common::paint(&mut c, dab(1, (30, 30), 10.0, BrushMode::Lighten, 1.0));
    assert!(c.save_active_project(|_| None));
    path
}

/// [`saved_lighten_row`] reopened with its overlay on and its planes rendered.
fn reopened_lighten_row(path: &Path, name: &str) -> AppController {
    let mut r = reopen(path, name);
    r.set_overlay_on(true);
    assert_eq!(r.materialize_active_tab_planes(), None, "the row renders");
    common::settle_render(&mut r);
    r
}

#[test]
fn session_adopts_the_origin_readers_frame_reader() {
    let path = saved_lighten_row("origin_adopted", "mantis-64");

    let mut early = reopened_lighten_row(&path, "origin_adopted_early");
    settle_origin_readers(&mut early);
    assert!(early.overlay_draw().unwrap().origin.is_some());
    common::enter_editor(&mut early);
    assert!(readers_share_sources(&early), "readers settled first");

    let mut racing = reopened_lighten_row(&path, "origin_adopted_racing");
    racing.ensure_origin_readers();
    assert!(racing.take_origin_started(), "the readers start opening");
    assert!(racing.set_mode(ShellMode::Editor));
    assert!(
        !racing.take_session_started(),
        "the session waits for the readers instead of opening frames of its own"
    );
    settle_origin_readers(&mut racing);
    common::settle_session(&mut racing);
    assert!(racing.edit_session().is_some(), "the session opened");
    assert!(
        readers_share_sources(&racing),
        "session opened while the readers were opening"
    );
}

fn memory_cap(text: &str) -> performance_settings::PerformanceSettings {
    performance_settings::PerformanceSettings {
        max_host_memory: performance_settings::parse_cap(text).unwrap(),
        ..Default::default()
    }
}

#[test]
fn edit_session_frame_set_budget_honours_the_memory_cap() {
    let set = "mantis-64-deflate-p1-strip-ii";
    let path = saved_lighten_row("origin_capped", set);

    let mut tight = reopened_lighten_row(&path, "origin_capped_1b");
    tight.install_performance(memory_cap("1"));
    settle_origin_readers(&mut tight);
    assert!(tight.take_origin_started(), "the open was tried once");
    assert!(
        tight.overlay_draw().unwrap().origin.is_none(),
        "1 B holds no decoded segment"
    );
    for _ in 0..3 {
        settle_origin_readers(&mut tight);
        assert!(
            !tight.take_origin_started(),
            "a refused open is not retried"
        );
    }

    let mut roomy = reopened_lighten_row(&path, "origin_capped_1mib");
    roomy.install_performance(memory_cap("1048576"));
    settle_origin_readers(&mut roomy);
    assert!(
        roomy.overlay_draw().unwrap().origin.is_some(),
        "1 MiB opens the readers"
    );
}

#[test]
fn edit_session_below_the_memory_cap_drops_to_stacking() {
    let path = saved_lighten_row("session_capped", "mantis-64-deflate-p1-strip-ii");
    let mut c = reopened_lighten_row(&path, "session_capped_reopened");
    assert!(
        c.edit_session().is_none(),
        "a reopened row holds no session"
    );

    c.install_performance(memory_cap("1"));
    assert!(c.set_mode(ShellMode::Editor));
    let start = Instant::now();
    while c.mode() == ShellMode::Editor && c.edit_session().is_none() {
        assert!(
            start.elapsed() < Duration::from_secs(60),
            "the session open did not settle"
        );
        c.settle_checkpoint_render();
        c.settle_edit_session();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(c.mode(), ShellMode::Stacking, "the open was refused");
    assert!(c.edit_session().is_none());

    c.install_performance(memory_cap("1048576"));
    common::enter_editor(&mut c);
}

const DEFLATE_SET: &str = "mantis-64-deflate-p1-strip-ii";

/// Fuses a new tab over three decoded-TIFF frames and opens its editor
/// session; `cap` is the limit it opens under.
fn open_capped_session(c: &mut AppController, name: &str, cap: &str) {
    c.install_performance(memory_cap(cap));
    common::open_fixture_tab(c, name, DEFLATE_SET, 3);
    c.set_param_value(
        "prepare",
        "equalize",
        focusforge_core::params::ParamValue::Bool(false),
    );
    assert!(c.start_fuse());
    settle_all(c);
    common::enter_editor(c);
}

/// The active tab's session reader.
fn session_reader(c: &AppController) -> Arc<dyn focusforge_core::io::FrameReader> {
    Arc::clone(&c.edit_session().expect("a session is open").sources)
}

/// Every resident display sample of the active tab's session.
fn resident_samples(c: &AppController) -> Vec<u16> {
    let map = map_rect(c);
    let mut out = vec![0u16; (map.width * map.height * 3) as usize];
    c.edit_session().unwrap().tiles.overlay_into(map, &mut out);
    out
}

fn memory_warnings(c: &AppController) -> Vec<String> {
    c.notifications()
        .iter()
        .filter(|n| n.kind == focusforge_gui::notifications::Kind::Warning)
        .map(|n| focusforge_gui::texts::english(&n.message))
        .collect()
}

#[test]
fn changed_memory_limit_reopens_the_session_frames() {
    let mut c = scratch_controller("limit_reopens");
    c.set_resident_tile_size_for_test(16);
    open_capped_session(&mut c, "limit_reopens_a", "1048576");
    common::paint(&mut c, dab(1, (20, 20), 8.0, BrushMode::Normal, 1.0));
    common::paint(&mut c, dab(2, (40, 40), 8.0, BrushMode::Normal, 1.0));
    c.undo();
    common::settle_region_renders(&mut c);
    let with_one = resident_samples(&c);
    c.redo();
    common::settle_region_renders(&mut c);
    let with_both = resident_samples(&c);
    assert_ne!(with_one, with_both, "the redone stroke is visible");
    c.undo();
    common::settle_region_renders(&mut c);
    assert_eq!(resident_samples(&c), with_one);
    let old_a = session_reader(&c);

    c.set_mode(ShellMode::Stacking);
    open_capped_session(&mut c, "limit_reopens_b", "1048576");
    let old_b = session_reader(&c);

    c.set_host_memory_cap("2MiB");
    assert!(c.take_session_started(), "the re-opens started");
    common::settle_session(&mut c);

    assert!(!Arc::ptr_eq(&old_b, &session_reader(&c)), "tab B re-opened");
    c.select_project(0);
    let new_a = session_reader(&c);
    assert!(!Arc::ptr_eq(&old_a, &new_a), "tab A re-opened");
    let session = c.edit_session().unwrap();
    assert_eq!(session.op_count(), 1);
    assert!(session.can_undo() && session.can_redo());
    assert_eq!(resident_samples(&c), with_one, "resident tiles kept");
    c.redo();
    common::settle_region_renders(&mut c);
    assert_eq!(
        resident_samples(&c),
        with_both,
        "the new reader renders the same samples"
    );

    c.set_host_memory_cap("2MiB");
    assert!(!c.take_session_started(), "the same limit starts nothing");
    assert!(Arc::ptr_eq(&new_a, &session_reader(&c)));
}

#[test]
fn changed_memory_limit_keeps_origin_readers_shared() {
    let path = saved_lighten_row("limit_origin", DEFLATE_SET);
    let mut r = reopened_lighten_row(&path, "limit_origin_session");
    r.install_performance(memory_cap("1048576"));
    settle_origin_readers(&mut r);
    common::enter_editor(&mut r);
    assert!(readers_share_sources(&r));
    let (_, zmap) = r.materialize_active_tab_planes().unwrap();
    let before = overlay_pixels(&r, &zmap);
    let old = session_reader(&r);

    r.set_host_memory_cap("2MiB");
    common::settle_session(&mut r);
    assert!(
        !Arc::ptr_eq(&old, &session_reader(&r)),
        "the session re-opened"
    );
    assert!(readers_share_sources(&r), "the readers follow the swap");
    assert_eq!(overlay_pixels(&r, &zmap), before);

    let mut v = reopened_lighten_row(&path, "limit_origin_view");
    v.install_performance(memory_cap("1048576"));
    settle_origin_readers(&mut v);
    let (_, zmap) = v.materialize_active_tab_planes().unwrap();
    let before = overlay_pixels(&v, &zmap);
    let old = Arc::clone(v.overlay_draw().unwrap().origin.unwrap().0.sources());
    assert!(v.edit_session().is_none(), "readers without a session");
    v.set_host_memory_cap("2MiB");
    assert!(v.take_session_started());
    common::settle_session(&mut v);
    let new = Arc::clone(v.overlay_draw().unwrap().origin.unwrap().0.sources());
    assert!(!Arc::ptr_eq(&old, &new), "the readers' frames re-opened");
    assert_eq!(overlay_pixels(&v, &zmap), before);
}

/// Polls `settle_edit_session` to rest and returns how many different
/// readers the active tab's session held on the way, counting the first.
fn readers_installed(c: &mut AppController) -> usize {
    let mut last = c.edit_session().map(|_| session_reader(c));
    let mut changes = 0;
    let start = Instant::now();
    loop {
        let done = c.settle_edit_session();
        if c.edit_session().is_some() {
            let now = session_reader(c);
            if last.as_ref().is_none_or(|last| !Arc::ptr_eq(last, &now)) {
                changes += 1;
            }
            last = Some(now);
        }
        if done {
            return changes;
        }
        assert!(start.elapsed() < Duration::from_secs(60), "no settle");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn memory_limit_reopen_drops_stale_results() {
    // Changed while the session is still opening: it lands, then re-opens.
    let path = saved_lighten_row("limit_stale", DEFLATE_SET);
    let mut c = reopened_lighten_row(&path, "limit_stale_reopened");
    c.install_performance(memory_cap("1048576"));
    assert!(c.set_mode(ShellMode::Editor));
    assert!(c.take_session_started(), "the session is opening");
    c.set_host_memory_cap("2MiB");
    assert_eq!(readers_installed(&mut c), 2, "opened, then re-opened");
    c.take_session_started();
    c.set_host_memory_cap("2MiB");
    assert!(
        !c.take_session_started(),
        "now opened at the limit in force"
    );

    // Changed twice while the first re-open runs: only the second installs.
    c.set_host_memory_cap("3MiB");
    c.set_host_memory_cap("4MiB");
    assert_eq!(readers_installed(&mut c), 1);
    c.take_session_started();
    c.set_host_memory_cap("4MiB");
    assert!(!c.take_session_started());

    // A row change while a refused re-open runs: its result is dropped
    // without a warning.
    c.set_host_memory_cap("1");
    c.select_checkpoint_row(0);
    c.select_checkpoint_row(1);
    common::settle_session(&mut c);
    assert!(
        memory_warnings(&c).is_empty(),
        "a re-open from before the row change warned"
    );
}

#[test]
fn memory_limit_reopen_holds_back_the_session_open() {
    let path = saved_lighten_row("limit_holds", DEFLATE_SET);
    let mut r = reopened_lighten_row(&path, "limit_holds_reopened");
    r.install_performance(memory_cap("1048576"));
    settle_origin_readers(&mut r);
    r.set_host_memory_cap("2MiB");
    assert!(r.take_session_started());
    assert!(r.set_mode(ShellMode::Editor));
    assert!(
        !r.take_session_started(),
        "no session open beside the re-open"
    );
    common::enter_editor(&mut r);
    assert!(
        readers_share_sources(&r),
        "the session adopted the new frames"
    );
}

#[test]
fn refused_memory_limit_reopen_keeps_the_session() {
    let mut c = scratch_controller("limit_refused");
    c.set_resident_tile_size_for_test(16);
    open_capped_session(&mut c, "limit_refused", "1048576");
    common::paint(&mut c, dab(1, (20, 20), 8.0, BrushMode::Normal, 1.0));
    common::settle_region_renders(&mut c);
    let old = session_reader(&c);

    c.set_host_memory_cap("1");
    assert!(c.take_session_started());
    common::settle_session(&mut c);
    assert!(
        Arc::ptr_eq(&old, &session_reader(&c)),
        "the old reader stays"
    );
    assert_eq!(c.edit_session().unwrap().op_count(), 1);
    assert_eq!(c.mode(), ShellMode::Editor);
    let warnings = memory_warnings(&c);
    assert_eq!(warnings.len(), 1);
    assert!(warnings[0].contains("memory limit (1)"), "{}", warnings[0]);

    c.set_host_memory_cap("1");
    assert!(!c.take_session_started(), "the same limit starts nothing");
    assert_eq!(memory_warnings(&c).len(), 1);

    c.set_host_memory_cap("1048576");
    assert!(c.take_session_started());
    common::settle_session(&mut c);
    assert!(!Arc::ptr_eq(&old, &session_reader(&c)), "raised: re-opened");
    assert_eq!(memory_warnings(&c).len(), 1);
}

#[test]
fn overlay_waits_for_lighten_darken_samples() {
    // Open session: stored colours until the readers settle.
    let (mut c, case) = lighten_case("origin_waits", 1.0);
    let table = focusforge_core::zmap::overlay_table(c.frame_count().unwrap(), None);
    c.set_overlay_on(true);
    let (acts, acts_stored) = case.acts;
    let waiting = c.overlay_draw().unwrap();
    assert!(waiting.origin.is_none());
    assert_eq!(
        overlay_pixels(&c, &case.zmap)[map_index(acts)],
        table[usize::from(acts_stored)],
        "the stored colour shows while the readers are not open"
    );
    let selected = frame_other_than(&[case.stroke_source]);
    c.select_frame(selected);
    alt_click_at(&mut c, acts);
    assert_eq!(
        c.brush_source(),
        Some(selected as u16),
        "a pick waits for the readers too"
    );
    settle_origin_readers(&mut c);
    let ready = c.overlay_draw().unwrap();
    assert!(ready.origin.is_some());
    assert_ne!(ready, waiting, "the readers' arrival changes the draw");
    assert_eq!(
        overlay_pixels(&c, &case.zmap)[map_index(acts)],
        table[usize::from(case.stroke_source)],
        "the replayed origin shows once they are open"
    );

    // Only Normal strokes: no readers.
    let (mut normal, _) = open_editor("origin_normal_only");
    normal.set_overlay_on(true);
    common::paint(&mut normal, dab(2, (20, 20), 5.0, BrushMode::Normal, 1.0));
    normal.ensure_origin_readers();
    alt_click_at(&mut normal, (20, 20));
    assert!(!normal.take_origin_started(), "no Lighten or Darken stroke");
    assert!(normal.overlay_draw().unwrap().origin.is_none());

    saved_lighten_replays_from_the_fused_ancestor();
}

/// A saved Lighten stroke over a saved Normal one, reopened with no session
/// and no cached planes: the overlay shows its source exactly where the
/// row's render differs from its parent's.
fn saved_lighten_replays_from_the_fused_ancestor() {
    const NORMAL: ((u32, u32), f32) = ((20, 30), 14.0);
    const LIGHTEN: ((u32, u32), f32) = ((36, 30), 14.0);
    let name = "origin_saved_checkpoint";
    let mut c = scratch_controller(name);
    let root = open_fused_tab(&mut c, &format!("{name}_frames"), 3);
    common::enter_editor(&mut c);
    // Sources for which Lighten acts over the Normal stroke in some pixels
    // and rests in others.
    let sealed = Sealed::read(&mut c, &root);
    let composite = c.materialize_active_tab_planes().unwrap().0;
    let (normal_source, lighten_source) = (0..3)
        .flat_map(|n| (0..3).map(move |l| (n, l)))
        .filter(|(n, l)| n != l)
        .find(|&(n, l)| {
            let normal = dab(n, NORMAL.0, NORMAL.1, BrushMode::Normal, 0.8);
            let lighten = dab(l, LIGHTEN.0, LIGHTEN.1, BrushMode::Lighten, 1.0);
            let below = pending_render(&composite, &root, &sealed, vec![normal.clone()]);
            let above = pending_render(&composite, &root, &sealed, vec![normal, lighten]);
            let (mut acts, mut rests) = (false, false);
            for p in map_pixels().filter(|&p| deep_inside(LIGHTEN.0, LIGHTEN.1, 2.0, p)) {
                let i = map_index(p) * 3;
                let acted = above[i..i + 3] != below[i..i + 3];
                let in_normal = deep_inside(NORMAL.0, NORMAL.1, 2.0, p);
                if !in_normal && deep_inside(NORMAL.0, NORMAL.1 + 2.0, 0.0, p) {
                    continue;
                }
                match (acted, in_normal) {
                    (_, false) => {}
                    (true, true) => acts = true,
                    (false, true) => rests = true,
                }
            }
            acts && rests
        })
        .expect("sources whose Lighten stroke acts over a Normal one in some pixels and rests in others");
    let path = save_to_proposed(&mut c);
    let normal = dab(normal_source, NORMAL.0, NORMAL.1, BrushMode::Normal, 0.8);
    common::paint(&mut c, normal);
    assert!(c.save_active_project(|_| None));
    let parent = saved(&path).checkpoint().id.clone();
    let lighten = dab(
        lighten_source,
        LIGHTEN.0,
        LIGHTEN.1,
        BrushMode::Lighten,
        1.0,
    );
    common::paint(&mut c, lighten);
    assert!(c.save_active_project(|_| None));
    let row = saved(&path).checkpoint().id.clone();
    let row_render = saved_render_at(&path, &row);
    let parent_render = saved_render_at(&path, &parent);

    let mut r = reopen(&path, "origin_saved_checkpoint_reopened");
    r.set_overlay_on(true);
    assert!(r.edit_session().is_none(), "no session");
    assert_eq!(r.materialize_active_tab_planes(), None, "the row renders");
    common::settle_render(&mut r);
    let (_, zmap) = r.materialize_active_tab_planes().unwrap();
    let stored = read_whole_zmap(&zmap);
    let table = focusforge_core::zmap::overlay_table(3, None);
    let waiting = overlay_pixels(&r, &zmap);
    settle_origin_readers(&mut r);
    assert!(r.overlay_draw().unwrap().origin.is_some());
    let ready = overlay_pixels(&r, &zmap);

    let (mut acts_inside, mut idle_inside) = (0, 0);
    for p in map_pixels().filter(|&p| deep_inside(LIGHTEN.0, LIGHTEN.1, 2.0, p)) {
        let i = map_index(p);
        let in_normal = deep_inside(NORMAL.0, NORMAL.1, 2.0, p);
        let near_normal = deep_inside(NORMAL.0, NORMAL.1 + 2.0, 0.0, p);
        let below = match (in_normal, near_normal) {
            (true, _) => table[usize::from(normal_source)],
            (false, false) => table[usize::from(stored[i])],
            (false, true) => continue,
        };
        let acted = row_render[i * 3..i * 3 + 3] != parent_render[i * 3..i * 3 + 3];
        assert_eq!(
            waiting[i], below,
            "stored colours before the readers: {p:?}"
        );
        assert_eq!(
            ready[i],
            if acted {
                table[usize::from(lighten_source)]
            } else {
                below
            },
            "the replayed origin at {p:?}"
        );
        match (acted, in_normal) {
            (_, false) => {}
            (true, true) => acts_inside += 1,
            (false, true) => idle_inside += 1,
        }
    }
    assert!(acts_inside > 0, "Lighten acts over the Normal stroke");
    assert!(idle_inside > 0, "Lighten rests over the Normal stroke");
}

#[test]
fn live_overlay_follows_the_drag() {
    let (mut c, _) = open_editor("live_overlay_drag");
    let zmap = c.held_checkpoints().last().unwrap().zmap.clone();
    let info = ZMapReader::open(&zmap).unwrap().info();
    let width = info.width() as usize;
    let table = focusforge_core::zmap::overlay_table(c.frame_count().unwrap(), None);
    c.set_overlay_on(true);
    set_size(&mut c, 8.0);
    set_brush_through_flyout(&mut c, "softness", 0.0);
    let untouched = overlay_pixels(&c, &zmap);
    assert!(
        c.overlay_draw().unwrap().ops.is_empty(),
        "no strokes, no ops"
    );

    c.select_frame(2);
    press(&mut c, at(12.0, 20.0));
    let (sx, sy) = at(30.0, 20.0);
    c.pointer_moved(sx, sy);
    c.flush_live_stroke();
    common::settle_region_renders(&mut c);
    let held = c.overlay_draw().unwrap().ops;
    assert!(ops(&c).is_empty(), "the stroke is not an op while held");
    let [
        Op::BrushStroke {
            source: StrokeSource::Frame(source_id),
            path,
            ..
        },
    ] = &held[..]
    else {
        panic!("the held overlay draws the live stroke: {held:?}");
    };
    assert_eq!(*source_id, 2);
    assert_eq!(
        path.last(),
        Some(&Point { x: 30, y: 20 }),
        "its path so far"
    );
    let mid = overlay_pixels(&c, &zmap);
    assert_eq!(mid[20 * width + 25], table[2], "the core shows the painter");
    assert_eq!(mid[0], untouched[0], "far from the stroke the map shows");

    release(&mut c, at(30.0, 20.0));
    common::settle_region_renders(&mut c);
    assert_eq!(
        c.overlay_draw().unwrap().ops.to_vec(),
        c.edit_session().unwrap().drawn_ops(),
        "after release the overlay lists the session's drawn ops"
    );
    assert_eq!(ops(&c).len(), 1);

    c.select_frame(1);
    drag(&mut c, &[(24.0, 14.0), (24.0, 30.0)]);
    let both = overlay_pixels(&c, &zmap);
    assert_eq!(
        both[24 * width + 24],
        table[1],
        "the later stroke is on top"
    );
    assert_eq!(both[20 * width + 14], table[2], "the first still shows");

    c.undo();
    assert_eq!(c.overlay_draw().unwrap().ops.len(), 1);
    assert_eq!(
        overlay_pixels(&c, &zmap)[24 * width + 24],
        untouched[24 * width + 24],
        "undo takes the later stroke's colour away"
    );
    c.redo();
    assert_eq!(overlay_pixels(&c, &zmap), both, "redo restores it");
}

/// What the overlay lists for a tab with a session: its drawn ops, then the
/// stroke being dragged.
fn session_overlay_ops(c: &AppController) -> Vec<Op> {
    let session = c.edit_session().expect("the tab has a session");
    let mut ops = session.drawn_ops();
    if let Some(stroke) = &session.stroke {
        ops.push(Op::BrushStroke {
            source: stroke.source().clone(),
            path: stroke.path_so_far().to_vec(),
            radius: stroke.radius(),
            softness: stroke.softness(),
            mode: stroke.mode(),
            opacity: stroke.opacity(),
        });
    }
    ops
}

#[test]
fn overlay_draw_shares_ops_until_they_change() {
    let (mut c, _) = open_editor("overlay_shares_ops");
    c.set_overlay_on(true);
    set_size(&mut c, 8.0);
    set_brush_through_flyout(&mut c, "softness", 0.0);
    assert_eq!(
        c.overlay_draw(),
        Some(OverlayDraw::for_opacity(3, 0.65)),
        "a draw of a tab with no strokes is the plain draw"
    );

    // Two draws with nothing between them share one list; `expected` is what
    // the list holds.
    let shown = |c: &AppController, label: &str, expected: &[Op]| -> OverlayDraw {
        let first = c.overlay_draw().expect("the overlay is on");
        let again = c.overlay_draw().expect("the overlay is on");
        assert!(
            Arc::ptr_eq(&first.ops, &again.ops),
            "{label}: the op list is shared"
        );
        assert!(
            Arc::ptr_eq(&first.checkpoint_colors, &again.checkpoint_colors),
            "{label}: the checkpoint colours are shared"
        );
        assert_eq!(first, again, "{label}: the draws are equal");
        assert_eq!(&first.ops[..], expected, "{label}: the listed ops");
        first
    };
    let in_session = |c: &AppController, label: &str| {
        let expected = session_overlay_ops(c);
        shown(c, label, &expected)
    };
    let stroke = |x: i32, y: i32| {
        Op::frame_stroke(1, vec![Point { x, y }, Point { x: x + 20, y }], 6.0, 0.0)
    };

    let empty = in_session(&c, "no strokes");
    common::paint(&mut c, stroke(10, 20));
    let one = in_session(&c, "a pending op");
    assert_ne!(empty, one, "a landed op");
    common::paint(&mut c, stroke(10, 30));
    let two = in_session(&c, "two pending ops");
    assert_ne!(one, two, "another landed op");

    c.undo();
    common::settle_region_renders(&mut c);
    let undone = in_session(&c, "after an undo");
    assert_ne!(two, undone, "an undo");
    c.redo();
    common::settle_region_renders(&mut c);
    let redone = in_session(&c, "after a redo");
    assert_ne!(undone, redone, "a redo");

    // The same count of ops as before the undo, a different last op.
    c.undo();
    common::paint(&mut c, stroke(10, 44));
    let swapped = in_session(&c, "a different op in place of the undone one");
    assert_eq!(swapped.ops.len(), redone.ops.len(), "the count is equal");
    assert_ne!(redone, swapped, "an equal count is not an equal list");

    press(&mut c, at(12.0, 20.0));
    let (x, y) = at(30.0, 20.0);
    c.pointer_moved(x, y);
    c.flush_live_stroke();
    common::settle_region_renders(&mut c);
    let dragged = in_session(&c, "a dragged stroke");
    assert_ne!(swapped, dragged, "a stroke begins");
    let (x, y) = at(30.0, 34.0);
    c.pointer_moved(x, y);
    c.flush_live_stroke();
    common::settle_region_renders(&mut c);
    let grown = in_session(&c, "the dragged stroke grown");
    assert_ne!(dragged, grown, "the dragged stroke grows");
    release(&mut c, at(30.0, 34.0));
    common::settle_region_renders(&mut c);
    let landed = in_session(&c, "the stroke landed");
    assert_ne!(grown, landed, "the stroke lands as an op");
    let (id, len) = grown.ops_key.live.expect("a stroke is dragged");
    assert_eq!(
        landed.ops_key.landed,
        Some(focusforge_gui::canvas::LandedStroke {
            from: grown.ops_key.base,
            id,
            len
        }),
        "the landing names the stroke and the list it was dragged over"
    );
    assert!(
        landed.extends(&grown) && landed.lands_exactly_on(&grown),
        "the landed stroke is the dragged one on the path it drew"
    );
    c.undo();
    common::settle_region_renders(&mut c);
    let after_undo = c.overlay_draw().expect("the overlay is on");
    assert!(
        after_undo.ops_key.landed.is_none() && !after_undo.extends(&grown),
        "an undo right after the landing is not an extension"
    );
    c.redo();
    common::settle_region_renders(&mut c);

    // Rows with no session: the row's own chain.
    let chain = ops(&c);
    assert!(c.save_checkpoint());
    let ops_row = row_index(&c, "held:1");
    c.select_checkpoint_row(row_index(&c, "held:0"));
    let root = shown(&c, "the unedited row", &[]);
    c.select_checkpoint_row(ops_row);
    let with_ops = shown(&c, "a held row with no session", &chain);
    assert_ne!(root, with_ops, "a checkpoint is selected");

    // A held checkpoint added in a session, the same row selected again with
    // no session: no draw is taken in between.
    common::enter_editor(&mut c);
    common::paint(&mut c, stroke(10, 52));
    assert!(c.save_checkpoint());
    c.select_checkpoint_row(row_index(&c, "held:1"));
    let with_held = shown(&c, "a held checkpoint added", &chain);
    assert_ne!(with_ops, with_held, "a held checkpoint is added");
    assert!(
        !Arc::ptr_eq(&with_ops.ops, &with_held.ops),
        "the list is built again"
    );

    // A session over that row carries the chain's ops as its base.
    common::enter_editor(&mut c);
    let over_chain = in_session(&c, "a session holding chain ops");
    assert_eq!(&over_chain.ops[..], &chain[..], "the chain is the base");
    assert_ne!(with_held, over_chain, "a session replaces the row's list");
}

#[test]
fn live_overlay_shows_the_selected_checkpoint() {
    let (path, chain) = saved_chain("live_overlay_selected", &[20, 40]);
    let saved_ops: Vec<Op> = saved(&path)
        .history()
        .op_chain(&chain[2])
        .unwrap()
        .into_iter()
        .cloned()
        .collect();
    assert_eq!(saved_ops.len(), 2);

    let mut c = reopen(&path, "live_overlay_selected_reopened");
    c.set_overlay_on(true);
    let shown = |c: &AppController| c.overlay_draw().expect("the overlay is on").ops.to_vec();
    c.select_checkpoint_row(row_index(&c, &chain[2]));
    assert_eq!(shown(&c), saved_ops, "a saved row with no session");
    c.select_checkpoint_row(row_index(&c, &chain[1]));
    assert_eq!(shown(&c), saved_ops[..1], "its parent's chain");
    c.select_checkpoint_row(row_index(&c, &chain[0]));
    assert!(shown(&c).is_empty(), "the unedited root carries none");

    c.select_checkpoint_row(row_index(&c, &chain[2]));
    c.set_pane_geometry(LEFT, RIGHT);
    common::enter_editor(&mut c);
    assert_eq!(shown(&c), saved_ops, "entering the editor keeps them");
    set_size(&mut c, 8.0);
    c.select_frame(1);
    drag(&mut c, &[(10.0, 44.0), (30.0, 44.0)]);
    let with_new = shown(&c);
    assert_eq!(with_new.len(), 3);
    assert_eq!(with_new[..2], saved_ops[..]);
    assert!(c.save_active_project(|_| None));
    assert_eq!(shown(&c), with_new, "each stroke once after a save");

    // A held op-bearing row draws its chain through its session.
    let mut held = open_editor("live_overlay_held").0;
    held.set_overlay_on(true);
    set_size(&mut held, 8.0);
    held.select_frame(1);
    drag(&mut held, &[(12.0, 20.0), (36.0, 26.0)]);
    held.select_frame(2);
    drag(&mut held, &[(16.0, 34.0), (40.0, 30.0)]);
    let strokes = ops(&held);
    assert!(held.save_checkpoint());
    let ops_row = row_index(&held, "held:1");
    held.select_checkpoint_row(row_index(&held, "held:0"));
    held.select_checkpoint_row(ops_row);
    assert_eq!(shown(&held), strokes, "a held row with no session");
    common::enter_editor(&mut held);
    assert_eq!(shown(&held), strokes, "and through its session");
}

#[test]
fn live_overlay_never_reaches_save_or_export() {
    let scenario = |overlay: bool, name: &str| {
        let (mut c, root) = open_editor(name);
        let sealed = Sealed::read(&mut c, &root);
        set_size(&mut c, 12.0);
        set_brush_through_flyout(&mut c, "softness", 50.0);
        c.select_frame(0);
        drag(&mut c, &[(40.0, 50.0), (50.0, 54.0)]);
        let path = save_to_proposed(&mut c);
        c.select_frame(1);
        drag(&mut c, &[(10.0, 12.0), (30.0, 20.0)]);
        c.select_frame(2);
        drag(&mut c, &[(20.0, 40.0), (44.0, 30.0)]);
        let before = fs::read(&path).unwrap();
        c.set_overlay_on(true);
        c.set_overlay_opacity_fraction(0.8);
        c.set_overlay_on(false);
        assert!(
            fs::read(&path).unwrap() == before,
            "toggling the overlay writes nothing"
        );
        c.set_overlay_on(overlay);
        let shown = sealed.displayed(&c);
        assert!(c.save_active_project(|_| None));
        let render = saved_render(&path);
        assert!(
            shown == render,
            "the live view and the saved render ignore the overlay"
        );
        (render, ops(&c).len(), saved(&path).checkpoint().ops.clone())
    };
    let off = scenario(false, "live_overlay_off");
    let on = scenario(true, "live_overlay_on");
    assert!(on.0 == off.0, "the render is the same with the overlay on");
    assert_eq!(on.2, off.2, "the saved ops are the same");
    assert_eq!(on.2.len(), 2);
}

#[test]
fn held_alt_shows_the_pipette_cursor() {
    let (mut c, _) = open_editor("brush_alt_cursor");
    let hover = |c: &mut AppController, mods: Modifiers| {
        let (x, y) = at(20.0, 30.0);
        c.pointer(PointerKind::Move, Button::Left, x, y, mods);
        c.brush_cursor_view().unwrap()
    };
    let idle = hover(&mut c, NO_MODS);
    assert!(!idle.picking);

    let held = hover(&mut c, ALT);
    assert!(held.picking, "Alt held shows the pipette");
    assert!(!c.brush_toolbar_view().picking, "without arming it");
    assert_eq!(hover(&mut c, NO_MODS), idle, "Alt released");

    hover(&mut c, ALT);
    c.clear_input_modifiers();
    assert_eq!(
        c.brush_cursor_view().unwrap(),
        idle,
        "focus loss clears Alt"
    );

    c.select_function(FunctionId::Pipette);
    assert_eq!(hover(&mut c, NO_MODS), held, "the armed pipette, same view");
    assert_eq!(hover(&mut c, ALT), held);
}

/// The `Alt` key alone shows the pipette over a pixel whose source cannot be
/// read yet or at all: the cursor takes the selected source's colour.
#[test]
fn alt_cursor_does_not_wait_for_the_source_under_the_pointer() {
    const ALT_KEY: &str = "\u{12}";
    let rest_at = |c: &mut AppController, (x, y): (u32, u32)| {
        let (sx, sy) = at(x as f32, y as f32);
        c.pointer(PointerKind::Move, Button::Left, sx, sy, NO_MODS);
    };

    // A Lighten stroke under the pointer, the overlay off: the readers that
    // replay it are not open.
    let (mut c, case) = lighten_case("alt_cursor_readers_closed", 1.0);
    let frames = c.frame_count().unwrap();
    c.set_overlay_on(false);
    let selected = frame_other_than(&[case.stroke_source, case.acts.1]);
    c.select_frame(selected);
    rest_at(&mut c, case.acts.0);
    assert!(!c.brush_cursor_view().unwrap().picking);
    c.key(true, ALT_KEY, NO_MODS);
    let held = c.brush_cursor_view().unwrap();
    assert!(held.picking, "the key alone shows the pipette");
    assert_eq!(
        held.pick_color,
        job::source_color(selected as u16, frames),
        "readers not open: the selected source's colour"
    );
    c.key(false, ALT_KEY, NO_MODS);
    assert!(!c.brush_cursor_view().unwrap().picking, "the release");

    // The readers fail to open: the composite they read is gone.
    let (mut c, _root) = open_editor("alt_cursor_unreadable");
    let zmap = c.held_checkpoints().last().unwrap().zmap.clone();
    let stored = read_whole_zmap(&zmap);
    let lighten_at = (40, 40);
    c.set_overlay_on(true);
    common::paint(&mut c, dab(1, lighten_at, 5.0, BrushMode::Lighten, 1.0));
    common::settle_region_renders(&mut c);
    let composite = c.materialize_active_tab_planes().unwrap().0;
    fs::remove_file(composite).unwrap();
    c.ensure_origin_readers();
    settle_origin_readers(&mut c);
    let frames = c.frame_count().unwrap();
    let selected = frame_other_than(&[1, stored[map_index(lighten_at)]]);
    c.select_frame(selected);
    rest_at(&mut c, lighten_at);
    c.key(true, ALT_KEY, NO_MODS);
    let held = c.brush_cursor_view().unwrap();
    assert!(held.picking, "an unreadable source still shows the pipette");
    assert_eq!(
        held.pick_color,
        job::source_color(selected as u16, frames),
        "unreadable source: the selected source's colour"
    );
}

// ---------------------------------------------------------------------
// The mirrored cursor: one source point projected into each pane.
// ---------------------------------------------------------------------

/// The image coordinate `point` (a screen position) maps to through `draw`,
/// the own `PaneDraw` of the pane `pane` places it over -- the inverse of
/// `Viewport::draw`'s forward projection, read pane-locally as `image-x`/
/// `image-y` are (`FFPane`'s `Image` sits inside its own pane's rect).
fn image_coord(draw: PaneDraw, pane: PaneRect, point: (f32, f32)) -> (f64, f64) {
    let local = (point.0 - pane.x, point.1 - pane.y);
    (
        f64::from(draw.src.0)
            + f64::from(local.0 - draw.dst.0) * f64::from(draw.src.2) / f64::from(draw.dst.2),
        f64::from(draw.src.1)
            + f64::from(local.1 - draw.dst.1) * f64::from(draw.src.3) / f64::from(draw.dst.3),
    )
}

/// Hovers `point` (over pane `home`) and proves the mirrored centre --
/// the projected point in `other` -- lands inside
/// `other` and maps, through `other`'s own `PaneDraw`, to the same image
/// coordinate `home`'s own `PaneDraw` gives `point` itself.
fn assert_scene_point_matches(
    c: &mut AppController,
    home: PaneRect,
    other: PaneRect,
    point: (f32, f32),
    case: &str,
) {
    c.pointer(PointerKind::Move, Button::Left, point.0, point.1, NO_MODS);
    let cursor = c.brush_cursor_view().unwrap();
    let local = if other.x > home.x {
        cursor.composite_position
    } else {
        cursor.frame_position
    };
    let mirrored = (other.x + local.0, other.y + local.1);
    assert!(
        mirrored.0 >= other.x
            && mirrored.0 <= other.x + other.width
            && mirrored.1 >= other.y
            && mirrored.1 <= other.y + other.height,
        "{case}: mirrored centre {mirrored:?} lies outside {other:?}"
    );
    let (home_draw, other_draw) = if home.x < other.x {
        (c.frame_draw().unwrap(), c.plane_draw().unwrap())
    } else {
        (c.plane_draw().unwrap(), c.frame_draw().unwrap())
    };
    let home_point = image_coord(home_draw, home, point);
    let other_point = image_coord(other_draw, other, mirrored);
    assert!(
        (home_point.0 - other_point.0).abs() < 1e-2 && (home_point.1 - other_point.1).abs() < 1e-2,
        "{case}: home pane reads {home_point:?}, mirrored pane reads {other_point:?}"
    );
}

/// At fit, one zoom step in, after a pan and with a wider gutter, hovering
/// either pane places the other pane's mirrored centre over the same scene
/// point -- proven by mapping both back to image space through each pane's
/// own `PaneDraw`, so a hard-coded offset (rather than one following the
/// installed rects) would fail once the gutter widens.
#[test]
fn mirrored_cursor_tracks_the_same_scene_point() {
    let (mut c, _) = open_editor("mirrored_cursor_scene_point");
    let points = [(10.0_f32, 12.0_f32), (40.0, 45.0)];
    let mut right = RIGHT;

    let check_stage = |c: &mut AppController, right: PaneRect, stage: &str| {
        for &(ix, iy) in &points {
            assert_scene_point_matches(
                c,
                right,
                LEFT,
                at_pane(right, ix, iy),
                &format!("{stage}, hovering the right pane at ({ix}, {iy})"),
            );
            assert_scene_point_matches(
                c,
                LEFT,
                right,
                at_pane(LEFT, ix, iy),
                &format!("{stage}, hovering the left pane at ({ix}, {iy})"),
            );
        }
    };

    check_stage(&mut c, right, "at fit");

    c.zoom_in();
    check_stage(&mut c, right, "one zoom step in");

    c.wheel(0.0, 60.0, 0.0, 0.0, SHIFT);
    check_stage(&mut c, right, "after a pan");

    right = PaneRect {
        x: RIGHT.x + 16.0,
        ..RIGHT
    };
    c.set_pane_geometry(LEFT, right);
    check_stage(&mut c, right, "a wider gutter");
}

/// The selected frame's pixel at image `(x, y)`, read as the left pane draws it.
fn selected_frame_pixel(c: &AppController, x: u32, y: u32) -> Vec<u16> {
    let view = c
        .selected_frame_view()
        .expect("a fused, editable tab's selected frame always has a view");
    let mut source = focusforge_gui::canvas::FrameSource::default();
    source
        .set(
            &c.selected_frame_path().unwrap(),
            Some(view),
            job::host_budget(),
        )
        .expect("the selected frame opens");
    let mut pixel = vec![0u16; 3];
    source
        .read_into(Rect::new(x, y, 1, 1), NonZeroU32::MIN, &mut pixel)
        .expect("the selected frame's point reads");
    pixel
}

/// A drag over the left pane and the same drag shifted to the cursor's
/// mirrored point over the right pane append equal ops and show equal pixels,
/// at fit, one zoom step in, after a pan and with a wider gutter; the left
/// pane's frame is never written.
#[test]
fn mirrored_brush_paints_the_same_stroke_from_either_pane() {
    let (mut c, _) = open_editor("mirrored_brush_either_pane");
    set_size(&mut c, 6.0);
    c.select_frame(2);

    let check_stage = |c: &mut AppController, right: PaneRect, stage: &str| {
        let start = at_pane(LEFT, 29.0, 30.0);
        c.pointer(PointerKind::Move, Button::Left, start.0, start.1, NO_MODS);
        let mirrored = c.brush_cursor_view().unwrap().composite_position;
        let mirror_dx = right.x + mirrored.0 - start.0;
        let mirror_dy = right.y + mirrored.1 - start.1;
        let left_path: Vec<(f32, f32)> = (0..4)
            .map(|i| (start.0 + 6.0 * i as f32, start.1 + 3.0 * i as f32))
            .collect();
        let right_path: Vec<(f32, f32)> = left_path
            .iter()
            .map(|&(x, y)| (x + mirror_dx, y + mirror_dy))
            .collect();
        let ops_before = ops(c).len();

        drag_screen(c, &right_path);
        let right_ops = ops(c);
        let right_image = displayed_whole(c);
        assert_eq!(
            right_ops.len(),
            ops_before + 1,
            "{stage}: the right-pane stroke"
        );
        c.undo();
        common::settle_region_renders(c);
        assert_eq!(ops(c).len(), ops_before, "{stage}: undo");

        let frame_before = selected_frame_pixel(c, 29, 30);
        drag_screen(c, &left_path);
        assert_eq!(ops(c), right_ops, "{stage}: the left pane's op");
        assert!(
            displayed_whole(c) == right_image,
            "{stage}: the left pane's pixels"
        );
        assert_eq!(
            selected_frame_pixel(c, 29, 30),
            frame_before,
            "{stage}: the left pane's frame is unchanged"
        );
        c.undo();
        common::settle_region_renders(c);
    };

    check_stage(&mut c, RIGHT, "at fit");
    c.zoom_in();
    check_stage(&mut c, RIGHT, "one zoom step in");
    c.wheel(0.0, 60.0, 0.0, 0.0, SHIFT);
    check_stage(&mut c, RIGHT, "after a pan");
    let wider = PaneRect {
        x: RIGHT.x + 16.0,
        ..RIGHT
    };
    c.set_pane_geometry(LEFT, wider);
    check_stage(&mut c, wider, "a wider gutter");
}

/// A press in the gutter or outside both panes opens no stroke, even when the
/// drag then moves into a pane.
#[test]
fn a_press_between_the_panes_opens_no_stroke() {
    let (mut c, _) = open_editor("press_between_panes");
    set_size(&mut c, 8.0);
    c.select_frame(2);
    let before_ops = ops(&c);
    let inside = at(30.0, 30.0);

    for (case, start) in [
        ("the gutter", (LEFT.x + LEFT.width + 4.0, 160.0)),
        ("below both panes", (RIGHT.x + 50.0, 330.0)),
        (
            "right of the right pane",
            (RIGHT.x + RIGHT.width + 4.0, 160.0),
        ),
    ] {
        press(&mut c, start);
        c.pointer_moved(inside.0, inside.1);
        c.flush_live_stroke();
        release(&mut c, inside);
        common::settle_region_renders(&mut c);
        assert_eq!(ops(&c), before_ops, "a press in {case}");
    }
}

#[test]
fn mirrored_cursor_projects_into_unequal_window_shapes() {
    let (mut c, _) = open_editor("mirrored_cursor_unequal_windows");
    for (width, height) in [(80.0, 160.0), (160.0, 80.0)] {
        let detached = PaneRect {
            width,
            height,
            ..RIGHT
        };
        c.set_pane_geometry(LEFT, detached);
        c.fit();
        let left_center = (LEFT.x + LEFT.width / 2.0, LEFT.y + LEFT.height / 2.0);
        let right_center = (detached.x + width / 2.0, detached.y + height / 2.0);
        assert_scene_point_matches(&mut c, LEFT, detached, left_center, "main to detached");
        assert_scene_point_matches(&mut c, detached, LEFT, right_center, "detached to main");
    }
}

/// The one `BrushCursorView` carries both cursors' geometry: size, softness
/// and zoom change its extent/ring/core; both positions follow the pointer.
#[test]
fn mirrored_cursor_shares_geometry() {
    let (mut c, _) = open_editor("mirrored_cursor_shares_geometry");
    let before = c.brush_cursor_view().unwrap();

    set_size(&mut c, 8.0);
    let after_size = c.brush_cursor_view().unwrap();
    assert_ne!(
        after_size.extent, before.extent,
        "size changes the shared geometry"
    );
    assert_eq!(after_size.frame_position, before.frame_position);
    assert_eq!(after_size.composite_position, before.composite_position);

    set_brush_through_flyout(&mut c, "softness", 75.0);
    let after_soft = c.brush_cursor_view().unwrap();
    assert_ne!(
        after_soft.core_commands, after_size.core_commands,
        "softness changes the core"
    );
    assert_eq!(after_soft.frame_position, before.frame_position);
    assert_eq!(after_soft.composite_position, before.composite_position);

    c.zoom_in();
    let after_zoom = c.brush_cursor_view().unwrap();
    assert_ne!(
        after_zoom.extent, after_soft.extent,
        "zoom changes the shared geometry"
    );

    let (x, y) = at(5.0, 5.0);
    c.pointer(PointerKind::Move, Button::Left, x, y, NO_MODS);
    let after_pointer = c.brush_cursor_view().unwrap();
    assert_eq!(after_pointer.extent, after_zoom.extent);
    assert_eq!(after_pointer.ring_commands, after_zoom.ring_commands);
    assert_eq!(after_pointer.core_commands, after_zoom.core_commands);
    assert_ne!(after_pointer.frame_position, after_zoom.frame_position);
}

/// With the pipette armed, the left pane's hover and the right pane's hover
/// at the projected right-pane point preview the same colour, the one an
/// Alt + click at the right-pane point then commits; none of arming,
/// hovering both panes or the commit itself appends a stroke.
#[test]
fn mirrored_cursor_marks_the_pipette_point() {
    let (mut c, _) = open_editor("mirrored_cursor_pipette");
    let before = ops(&c);
    assert!(before.is_empty(), "a fresh tab has no ops yet");

    let left_point = at_pane(LEFT, 29.0, 30.0);
    c.select_function(FunctionId::Pipette);
    c.pointer(
        PointerKind::Move,
        Button::Left,
        left_point.0,
        left_point.1,
        NO_MODS,
    );
    let left_hover = c.brush_cursor_view().unwrap();
    assert!(
        left_hover.picking,
        "hovering the left pane previews the pick while armed"
    );

    let right_point = (
        RIGHT.x + left_hover.composite_position.0,
        RIGHT.y + left_hover.composite_position.1,
    );
    c.pointer(
        PointerKind::Move,
        Button::Left,
        right_point.0,
        right_point.1,
        NO_MODS,
    );
    let right_hover = c.brush_cursor_view().unwrap();
    assert_eq!(
        right_hover.pick_color, left_hover.pick_color,
        "the left point and its mirrored right point preview the same colour"
    );
    assert_eq!(
        ops(&c),
        before,
        "arming and hovering both panes appends nothing"
    );

    c.pointer(
        PointerKind::Down,
        Button::Left,
        right_point.0,
        right_point.1,
        ALT,
    );
    c.pointer(
        PointerKind::Up,
        Button::Left,
        right_point.0,
        right_point.1,
        ALT,
    );
    let picked = c.brush_source().expect("Alt + click commits a pick");
    assert_eq!(
        left_hover.pick_color,
        job::source_color(picked, c.frame_count().unwrap()),
        "the preview matches the source the click commits"
    );
    assert_eq!(ops(&c), before, "the pick itself opens no stroke");

    // An Alt + click leaves the pipette armed; a plain press picks and disarms.
    assert!(c.brush_cursor_view().unwrap().picking, "still armed");
    let other_point = at_pane(LEFT, 5.0, 50.0);
    c.pointer(
        PointerKind::Move,
        Button::Left,
        other_point.0,
        other_point.1,
        NO_MODS,
    );
    let other_hover = c.brush_cursor_view().unwrap();
    press(&mut c, other_point);
    release(&mut c, other_point);
    let picked = c.brush_source().expect("a left-pane press commits a pick");
    assert_eq!(
        other_hover.pick_color,
        job::source_color(picked, c.frame_count().unwrap()),
        "the left-pane press commits the previewed source"
    );
    assert!(
        !c.brush_cursor_view().unwrap().picking,
        "the pick disarms the pipette"
    );
    assert_eq!(ops(&c), before, "a left-pane pick opens no stroke");
}

/// `brush_cursor_view` is `None` with no active tab, and stays `None` once a
/// tab is active but before its first `set_pane_geometry` -- the one call
/// that both fits the viewport and installs the panes, so a fresh tab covers
/// the unfitted-viewport case and the no-panes-installed case at once.
#[test]
fn mirrored_cursor_absent_without_geometry() {
    let mut c = scratch_controller("mirrored_cursor_absent");
    assert!(c.brush_cursor_view().is_none(), "no active tab");

    open_fused_tab(&mut c, "mirrored_cursor_absent", 3);
    assert!(
        c.brush_cursor_view().is_none(),
        "an active tab before its first set_pane_geometry"
    );
}

#[test]
fn undo_redo_bindings_and_silent_discard() {
    let (mut c, root) = open_editor("brush_undo_redo");
    let sealed = Sealed::read(&mut c, &root);
    set_size(&mut c, 6.0);
    c.select_frame(1);
    drag(&mut c, &[(10.0, 10.0), (30.0, 20.0)]);
    c.select_frame(2);
    drag(&mut c, &[(20.0, 40.0), (44.0, 30.0)]);
    let both = ops(&c);
    common::settle_region_renders(&mut c);
    let after_both = sealed.displayed(&c);

    for (undo_key, redo_key) in [("z", "Z"), ("Z", "z")] {
        c.key(true, undo_key, CTRL);
        assert_eq!(ops(&c), both[..1], "undo as {undo_key:?}");
        assert!(c.brush_toolbar_view().can_redo);
        c.key(true, redo_key, CTRL_SHIFT);
        assert_eq!(ops(&c), both, "redo as {redo_key:?}");
        common::settle_region_renders(&mut c);
        assert!(sealed.displayed(&c) == after_both, "redo as {redo_key:?}");
    }

    c.key(true, "z", CTRL);
    c.key(true, "z", CTRL);
    assert!(ops(&c).is_empty(), "undo is exact");
    common::settle_region_renders(&mut c);
    assert!(
        sealed.displayed(&c) == sealed.composite,
        "the original composite"
    );
    c.key(true, "z", CTRL_SHIFT);
    assert_eq!(ops(&c), both[..1]);
    assert!(c.edit_session().unwrap().can_redo());

    common::settle_thumbnails(&mut c);
    c.take_thumbnails_started();
    let events = record_events(&mut c);
    drag(&mut c, &[(12.0, 50.0), (20.0, 54.0)]);
    assert!(
        !c.take_thumbnails_started(),
        "a new stroke starts no picture decode"
    );
    assert!(
        !c.edit_session().unwrap().can_redo(),
        "a new stroke drops redo"
    );
    assert!(!c.brush_toolbar_view().can_redo);
    // A worker wakes after parking its picture, so the wake of a decode
    // started before recording may still arrive.
    let said: Vec<ShellEvent> = events
        .lock()
        .unwrap()
        .iter()
        .filter(|event| {
            !matches!(
                event,
                ShellEvent::Input(_) | ShellEvent::RegionRenderReady | ShellEvent::ThumbnailsReady
            )
        })
        .cloned()
        .collect();
    assert_eq!(
        said,
        vec![ShellEvent::EditorChanged],
        "nothing announces it"
    );

    let now = ops(&c);
    c.key(true, "z", CTRL_SHIFT);
    assert_eq!(ops(&c), now, "nothing left to redo");
    common::settle_region_renders(&mut c);
    sealed.assert_shown(&c, "after the new stroke");
}

/// Whether the open session holds no pre-drag samples.
fn snapshot_is_empty(controller: &AppController) -> bool {
    let none = focusforge_gui::canvas::ResidentTiles::new(16, 1, 1, 3);
    controller
        .edit_session()
        .unwrap()
        .drag_snapshot()
        .shares_tiles_with(&none)
}

/// The 16 px tiles of `map` that any of `rects` meets, by position.
fn tiles_meeting(rects: &[Rect], map: Rect) -> Vec<Rect> {
    let mut cells = std::collections::BTreeSet::new();
    for r in rects {
        for tx in r.x / 16..=(r.x + r.width - 1) / 16 {
            for ty in r.y / 16..=(r.y + r.height - 1) / 16 {
                cells.insert((tx, ty));
            }
        }
    }
    cells
        .into_iter()
        .map(|(tx, ty)| {
            Rect::new(
                tx * 16,
                ty * 16,
                16.min(map.width - tx * 16),
                16.min(map.height - ty * 16),
            )
        })
        .collect()
}

/// Presses at the first of `screen`, moves through the rest with a flush and a
/// settle after each, and returns the regions those ticks rendered. The
/// button stays down.
fn press_and_tick(c: &mut AppController, screen: &[(f32, f32)]) -> Vec<Rect> {
    press(c, screen[0]);
    for &(x, y) in &screen[1..] {
        c.pointer_moved(x, y);
        c.flush_live_stroke();
        common::settle_region_renders(c);
    }
    c.take_rendered_regions()
}

#[test]
fn settle_render_area_does_not_grow_with_stroke_length() {
    let (mut c, root) = open_editor("brush_settle_area");
    let sealed = Sealed::read(&mut c, &root);
    set_size(&mut c, 20.0);
    set_brush_through_flyout(&mut c, "softness", 30.0);
    c.select_frame(1);
    let info = c.edit_session().unwrap().info();

    // Zig-zag runs of about 1.7 px, drifting diagonally across several 16 px
    // tiles: 6 ticks, then 60 of the same brush.
    let zigzag = |ticks: usize| -> Vec<(f32, f32)> {
        (0..=ticks)
            .map(|i| {
                let t = i as f32;
                at(6.0 + 0.6 * t, 20.0 + 0.4 * t + (i % 2) as f32 * 1.6)
            })
            .collect()
    };
    for ticks in [6, 60] {
        let screen = zigzag(ticks);
        let painted = press_and_tick(&mut c, &screen);
        assert_eq!(painted.len(), ticks, "one region render per flush");
        release(&mut c, *screen.last().unwrap());
        common::settle_region_renders(&mut c);
        assert!(
            c.take_rendered_regions().is_empty(),
            "{ticks} ticks: the release renders no region"
        );
        assert!(snapshot_is_empty(&c), "{ticks} ticks: the snapshot drops");
        sealed.assert_shown(&c, &format!("{ticks} ticks, after release"));
    }

    // Undo and redo of the long stroke each render its footprint.
    let bbox = footprint(&ops(&c).pop().unwrap(), info).unwrap().unwrap();
    c.undo();
    common::settle_region_renders(&mut c);
    assert_eq!(
        c.take_rendered_regions(),
        vec![bbox],
        "undo renders its region"
    );
    sealed.assert_shown(&c, "after undo");
    c.redo();
    common::settle_region_renders(&mut c);
    assert_eq!(
        c.take_rendered_regions(),
        vec![bbox],
        "redo renders its region"
    );
    sealed.assert_shown(&c, "after redo");

    // A press with no motion paints no tick: its footprint is all the
    // release renders, not the tiles around it.
    set_size(&mut c, 9.0);
    drag(&mut c, &[(50.0, 50.0)]);
    let dab = footprint(&ops(&c).pop().unwrap(), info).unwrap().unwrap();
    assert_eq!(
        c.take_rendered_regions(),
        vec![dab],
        "the dab's footprint alone"
    );
    assert!(snapshot_is_empty(&c), "the dab drops the snapshot");
    sealed.assert_shown(&c, "after the dab");
}

#[test]
fn released_without_footprint_restores_pre_drag_samples() {
    let (mut c, root) = open_editor("brush_no_footprint");
    let sealed = Sealed::read(&mut c, &root);
    let map = map_rect(&c);
    set_size(&mut c, 6.0);
    c.select_frame(1);
    // A stroke first, so the samples to come back to are not the composite.
    drag(&mut c, &[(30.0, 30.0), (42.0, 38.0)]);
    let before = displayed_whole(&mut c);
    let held = ops(&c);
    c.take_rendered_regions();

    // Wholly off the image, in the band above it: one run inside the pane and
    // a long one across it.
    set_size(&mut c, 1.0);
    for off in [
        vec![(RIGHT.x + 100.0, 8.0), (RIGHT.x + 140.0, 20.0)],
        vec![
            (RIGHT.x + 10.0, 5.0),
            (RIGHT.x + 60.0, 30.0),
            (RIGHT.x + 200.0, 12.0),
            (RIGHT.x + 20.0, 25.0),
        ],
    ] {
        let ticked = press_and_tick(&mut c, &off);
        release(&mut c, *off.last().unwrap());
        common::settle_region_renders(&mut c);
        assert!(ticked.is_empty(), "{off:?}: no tick paints");
        assert!(
            c.take_rendered_regions().is_empty(),
            "{off:?}: nothing renders"
        );
        assert_eq!(ops(&c), held, "{off:?}: no op");
        assert!(snapshot_is_empty(&c), "{off:?}: no snapshot");
        assert!(
            displayed_whole(&mut c) == before,
            "{off:?}: display as before"
        );
    }

    // Painted by ticks, then discarded by leaving the editor mid-drag: inside
    // one tile, then across tile borders. Each touched tile is restored.
    set_size(&mut c, 6.0);
    for trace in [
        vec![(22.0, 22.0), (24.0, 23.0), (26.0, 24.0)],
        vec![(10.0, 10.0), (20.0, 18.0), (30.0, 30.0), (42.0, 44.0)],
    ] {
        let screen: Vec<(f32, f32)> = trace.iter().map(|&(x, y)| at(x, y)).collect();
        let ticks = press_and_tick(&mut c, &screen);
        assert_eq!(
            ticks.len(),
            trace.len() - 1,
            "{trace:?}: every segment ticks"
        );
        assert!(
            displayed_whole(&mut c) != before,
            "{trace:?}: the ticks painted"
        );
        assert!(c.set_mode(ShellMode::Stacking));
        common::settle_region_renders(&mut c);
        let mut restored = c.take_rendered_regions();
        restored.sort_by_key(|r| (r.x, r.y));
        assert_eq!(
            restored,
            tiles_meeting(&ticks, map),
            "{trace:?}: the touched tiles"
        );
        assert!(
            displayed_whole(&mut c) == before,
            "{trace:?}: restored sample for sample"
        );
        assert_eq!(ops(&c), held, "{trace:?}: no op");
        assert!(snapshot_is_empty(&c), "{trace:?}: no snapshot");
        assert!(c.set_mode(ShellMode::Editor));
    }
    sealed.assert_shown(&c, "at the end");
}

#[test]
fn queuing_a_region_render_leaves_the_generation_unchanged() {
    let (mut c, _root) = open_editor("region_queue_generation");
    let gate = Gate::install(&mut c);
    set_size(&mut c, 12.0);
    c.select_frame(1);
    let generation =
        |c: &AppController| c.edited_view().expect("an edit session").tiles.generation();
    let start = generation(&c);

    let screen: Vec<(f32, f32)> = (0..12)
        .map(|i| at(8.0 + 3.0 * i as f32, 20.0 + i as f32))
        .collect();
    press(&mut c, screen[0]);
    for &(x, y) in &screen[1..] {
        c.pointer_moved(x, y);
    }
    c.flush_live_stroke();
    assert_eq!(generation(&c), start, "a queued live tick");
    release(&mut c, *screen.last().unwrap());
    assert_eq!(generation(&c), start, "a release queuing its snapshot drop");
    assert!(c.take_rendered_regions().is_empty(), "nothing is logged");

    gate.open();
    common::settle_region_renders(&mut c);
    assert_eq!(
        c.take_rendered_regions().len(),
        1,
        "the tick installed, the release installs nothing"
    );
    assert_eq!(generation(&c), start + 1, "one bump, the tick's");
}

#[test]
fn every_edit_has_a_cli_equivalent() {
    let (mut c, root) = open_editor("brush_cli");
    let sealed = Sealed::read(&mut c, &root);
    set_size(&mut c, 6.0);
    c.select_frame(1);
    drag(&mut c, &[(10.0, 10.0), (30.0, 25.0), (12.0, 40.0)]);
    c.select_frame(2);
    drag(&mut c, &[(45.0, 45.0)]);
    c.undo();
    c.select_frame(0);
    drag(&mut c, &[(50.0, 8.0), (20.0, 58.0)]);
    let ops = ops(&c);
    assert_eq!(ops.len(), 2);
    common::settle_region_renders(&mut c);

    let json = serde_json::to_string(&ops).unwrap();
    let parsed: Vec<Op> = serde_json::from_str(&json).unwrap();
    assert_eq!(parsed, ops);

    let info = c.edit_session().unwrap().info();
    assert!(
        sealed.displayed(&c) == sealed.expected(&parsed, info),
        "the serialized ops replay to the displayed image"
    );
}

#[test]
fn live_stroke_previews_each_new_segment() {
    let (mut c, root) = open_editor("brush_live");
    let sealed = Sealed::read(&mut c, &root);
    set_size(&mut c, 10.0);
    set_brush_through_flyout(&mut c, "softness", 30.0);
    c.select_frame(2);
    drag(&mut c, &[(50.0, 10.0), (56.0, 14.0)]);
    drag(&mut c, &[(8.0, 56.0)]);
    c.undo();
    c.select_frame(1);
    common::settle_region_renders(&mut c);
    c.take_rendered_regions();
    let session = |c: &AppController| {
        let s = c.edit_session().unwrap();
        (
            s.op_count(),
            s.ops().cloned().collect::<Vec<_>>(),
            s.can_redo(),
        )
    };
    bind_softness_to_alt_wheel(&mut c);
    let before = session(&c);
    assert!(before.2, "one stroke waits on the redo stack");
    let view = c.brush_toolbar_view();
    let (source, radius, softness) = (1u16, view.size / 2.0, view.soft / 100.0);
    let info = c.edit_session().unwrap().info();
    let stroke = |path: Vec<Point>| Op::frame_stroke(source, path, radius, softness);

    // A quarter-pixel trace, some steps sub-pixel, wandering across tiles.
    let trace: Vec<(f32, f32)> = (0..45)
        .map(|i| {
            let t = i as f32;
            let jog = if i % 3 == 0 { 1.25 } else { 0.0 };
            (10.0 + 0.75 * t, 12.0 + 0.5 * (t * 0.5).floor() + jog)
        })
        .collect();
    press(&mut c, at(trace[0].0, trace[0].1));
    c.flush_live_stroke();
    common::settle_region_renders(&mut c);
    assert!(
        c.take_rendered_regions().is_empty(),
        "a flush with no motion renders nothing"
    );

    let mut flushed = 0;
    for (k, end) in [4usize, 5, 13, 21, 22, 30, 44].into_iter().enumerate() {
        for &(x, y) in &trace[flushed + 1..=end] {
            let (sx, sy) = at(x, y);
            c.pointer_moved(sx, sy);
        }
        if k == 2 {
            let held = sealed.displayed(&c);
            c.key(true, "z", CTRL);
            c.key(true, "z", CTRL_SHIFT);
            assert!(
                sealed.displayed(&c) == held,
                "undo/redo mid-drag change nothing"
            );
            assert_eq!(session(&c), before);
            c.wheel(0.0, 60.0, 0.0, 0.0, SHIFT);
            c.wheel(0.0, 60.0, 0.0, 0.0, ALT);
            c.wheel(0.0, 60.0, 0.0, 0.0, CTRL);
            assert_ne!(c.brush_toolbar_view().size, view.size);
            assert_ne!(c.brush_toolbar_view().soft, view.soft);
            assert_ne!(c.brush_source(), Some(source));
        }
        c.flush_live_stroke();
        common::settle_region_renders(&mut c);
        let segment = stroke(rounded(&trace[flushed..=end]));
        let region = footprint(&segment, info).unwrap();
        assert_eq!(
            c.take_rendered_regions(),
            region.into_iter().collect::<Vec<_>>(),
            "flush {k}: exactly the new segment's footprint, once"
        );
        let mut shown = sealed.expected(&before.1, info);
        sealed.blend_over(&mut shown, &stroke(rounded(&trace[..=end])), info);
        assert!(
            sealed.displayed(&c) == shown,
            "flush {k}: the blended trace so far over the pre-stroke samples"
        );
        assert_eq!(
            session(&c),
            before,
            "flush {k}: the op list waits for release"
        );
        c.flush_live_stroke();
        common::settle_region_renders(&mut c);
        assert!(
            c.take_rendered_regions().is_empty(),
            "flush {k}: nothing new"
        );
        flushed = end;
    }

    release(&mut c, at(trace[44].0, trace[44].1));
    common::settle_region_renders(&mut c);
    let committed = stroke(rounded(&trace));
    let (count, ops, can_redo) = session(&c);
    assert_eq!(count, before.0 + 1, "exactly one op on release");
    assert!(!can_redo);
    assert_eq!(
        ops.last(),
        Some(&committed),
        "the frozen source, radius and softness"
    );
    sealed.assert_shown(&c, "after release");
}

/// A brush stroke that paints frame `i` renders the composite from the
/// frame-as-fused view -- the pixel under the stroke equals a
/// [`FrameSource`] read of that frame through `selected_frame_view` at the
/// same point.
///
/// [`FrameSource`]: focusforge_gui::canvas::FrameSource
#[test]
fn stroke_matches_left_pane() {
    // The Z-Map names the source of every pixel only for a method that
    // selects pixels; a pyramid blend mixes neighbours at coarse levels.
    let (mut c, root) = open_editor_on("stroke_matches_left_pane", Some("depth-map"));
    c.select_frame(2);
    set_size(&mut c, 8.0);
    drag(&mut c, &[(20.0, 20.0)]);

    let sealed = Sealed::read(&mut c, &root);
    let point = (20 * sealed.map.width + 20) as usize;
    let stroked = sealed.displayed(&c)[point * 3..point * 3 + 3].to_vec();

    let view = c
        .selected_frame_view()
        .expect("a fused, editable tab's selected frame always has a view");
    let mut source = focusforge_gui::canvas::FrameSource::default();
    source
        .set(
            &c.selected_frame_path().unwrap(),
            Some(view),
            job::host_budget(),
        )
        .expect("the selected frame opens");
    let mut left_pixel = vec![0u16; 3];
    source
        .read_into(Rect::new(20, 20, 1, 1), NonZeroU32::MIN, &mut left_pixel)
        .expect("the left pane's own point reads");

    assert_eq!(
        stroked, left_pixel,
        "the stroked pixel must equal the left pane's own read at the same point"
    );
}

/// Fuses `count` mantis-64 frames on `depth-map` with equalization on, then
/// opens the editor over the run.
fn open_equalized_editor(name: &str, count: usize) -> AppController {
    use focusforge_core::params::ParamValue;

    let mut controller = scratch_controller(name);
    controller.set_resident_tile_size_for_test(16);
    open_mantis64_tab(&mut controller, name, count);
    controller.set_fuse_algorithm("depth-map");
    controller.set_param_value("prepare", "equalize", ParamValue::Bool(true));
    assert!(controller.start_fuse());
    settle_all(&mut controller);
    assert_eq!(controller.checkpoint_count(), Some(1), "{name} must fuse");
    controller.set_pane_geometry(LEFT, RIGHT);
    assert!(controller.set_mode(ShellMode::Editor));
    controller
}

/// The prepare section lists the equalization switch (off), its bound and its
/// target; a default run is not equalized, and switching it on records an
/// equalized run with the bound and target the panel holds.
#[test]
fn equalize_rows_reach_the_run() {
    use focusforge_core::params::ParamValue;

    let mut controller = common::controller_with_frames("equalize_rows", 3);
    controller.toggle_section_more("prepare");
    let rows: Vec<_> = controller
        .settings_panel()
        .rows
        .into_iter()
        .filter(|r| r.section == "prepare")
        .collect();
    let row = |id: &str| {
        rows.iter()
            .find(|r| r.id == id)
            .unwrap_or_else(|| panic!("no {id} row"))
    };
    assert_eq!(row("equalize").selected, "false", "off by default");
    assert_eq!(row("equalize-max-gain").value_text, "1.25");

    assert!(controller.start_fuse());
    common::wait_for_settle(&mut controller, SETTLE);
    let default_run = controller.held_checkpoints().last().cloned().unwrap();
    assert_eq!(
        default_run.registration.equalization, None,
        "a default run is not equalized"
    );

    controller.set_param_value("prepare", "equalize", ParamValue::Bool(true));
    controller.set_param_value("prepare", "equalize-max-gain", ParamValue::Float(1.5));
    controller.set_param_value("prepare", "equalize-target", ParamValue::Float(0.3));
    assert!(controller.start_fuse());
    common::wait_for_settle(&mut controller, SETTLE);
    let on = controller.held_checkpoints().last().cloned().unwrap();
    let recorded = on.registration.equalization.expect("the run was equalized");
    assert_eq!(recorded.max_gain, 1.5);
    assert_eq!(recorded.target_stops, 0.3, "the target reaches the run");
    assert_eq!(recorded.gains.len(), 3, "one gain per frame");
}

/// The job request carries defect settings only while `defect-removal` is on,
/// with the panel's threshold and grow radius and no mask file.
#[test]
fn job_request_carries_defect_removal() {
    use focusforge_core::defect_repair::DefectSettings;
    use focusforge_core::params::ParamValue;

    let mut controller = common::controller_with_frames("defect_removal_request", 3);
    let defects = |controller: &AppController| controller.job_request_for(0).unwrap().defects;
    assert_eq!(defects(&controller), None, "off by default");

    controller.set_param_value("prepare", "defect-removal", ParamValue::Bool(true));
    controller.set_param_value("prepare", "hot-pixel-threshold", ParamValue::Float(9.5));
    controller.set_param_value("prepare", "defect-grow-radius", ParamValue::Int(3));
    assert_eq!(
        defects(&controller),
        Some(DefectSettings {
            hot_pixel_threshold: Some(9.5),
            mask: None,
            grow_radius: 3,
        })
    );

    controller.set_param_value("prepare", "defect-removal", ParamValue::Bool(false));
    assert_eq!(defects(&controller), None, "off again");
}

/// A frame the equalization bound clamps is reported as a record naming its
/// file in plain words; a bound wide enough for the stack raises nothing.
#[test]
fn settings_journey_equalization_reports_a_clamped_frame() {
    use focusforge_core::equalize::UNIT_GAIN;
    use focusforge_core::params::ParamValue;

    let mut controller = common::controller_with_frames("equalize_clamped_notice", 3);
    controller.set_param_value("prepare", "equalize", ParamValue::Bool(true));
    assert!(controller.start_fuse());
    common::wait_for_settle(&mut controller, SETTLE);
    assert_eq!(
        controller.held_checkpoints().len(),
        1,
        "the default run holds"
    );
    assert!(
        controller.notifications().is_empty(),
        "the default bound 1.25 covers the stack"
    );

    controller.set_param_value("prepare", "equalize-max-gain", ParamValue::Float(1.01));
    assert!(controller.start_fuse());
    common::wait_for_settle(&mut controller, SETTLE);
    assert_eq!(
        controller.held_checkpoints().len(),
        2,
        "the tight run holds"
    );
    let notices = controller.notifications();
    assert!(notices.len() > 1, "each clamped frame has its own record");
    let notice = &notices[0];
    let file = notice
        .frame
        .as_deref()
        .expect("the record names its frame file");
    assert_eq!(
        focusforge_gui::texts::english(&notice.title),
        "Brightness not fully matched"
    );
    assert_eq!(
        focusforge_gui::texts::english(&notice.message),
        format!("{file} could not be brought to the same brightness as the other frames.")
    );

    let named: usize = file
        .strip_suffix(".tif")
        .and_then(|index| index.parse().ok())
        .unwrap_or_else(|| panic!("the frame file is its index: {file}"));
    let recorded = controller
        .held_checkpoints()
        .last()
        .and_then(|held| held.registration.equalization.clone())
        .expect("the tight run was equalized");
    let gain = f64::from(recorded.gains[named]) / f64::from(UNIT_GAIN);
    assert!(
        (gain - 1.01).abs() < 1e-3 || (gain - 1.0 / 1.01).abs() < 1e-3,
        "frame {named} sits at the bound, got {gain}"
    );
}

/// Three fuses on one tab, one per method: each held checkpoint carries its
/// own method, its own advanced value and the equalization bound, and no
/// method's value leaks into another's run.
#[test]
fn settings_journey_fuses_each_method_with_its_settings() {
    use focusforge_core::params::ParamValue;

    let mut controller = common::controller_with_frames("journey_each_method", 3);
    controller.toggle_section_more("fuse");
    controller.toggle_section_more("prepare");
    let methods = [
        ("laplacian", "levels", ParamValue::Int(4)),
        ("weighted-average", "radius", ParamValue::Int(6)),
        ("depth-map", "score-radius", ParamValue::Int(5)),
    ];

    for (index, (id, field, value)) in methods.iter().enumerate() {
        controller.set_fuse_algorithm(id);
        controller.set_param_value("fuse", field, value.clone());
        if *id != "depth-map" {
            controller.set_param_value("prepare", "equalize", ParamValue::Bool(true));
        }
        controller.set_param_value("prepare", "equalize-max-gain", ParamValue::Float(1.01));
        assert!(controller.start_fuse(), "{id} starts");
        common::wait_for_settle(&mut controller, SETTLE);
        let held = controller.held_checkpoints();
        assert_eq!(held.len(), index + 1, "{id} holds one more checkpoint");
        let run = held.last().unwrap();
        assert_eq!(run.algorithm, *id);
        assert_eq!(run.params.get(*field), Some(value), "{id}: {field}");
        for (other, other_field, _) in &methods {
            if other != id {
                assert_eq!(
                    run.params.get(*other_field),
                    None,
                    "{id} has no {other_field}"
                );
            }
        }
        let recorded = run
            .registration
            .equalization
            .as_ref()
            .unwrap_or_else(|| panic!("{id} was equalized"));
        assert_eq!(recorded.max_gain, 1.01, "{id}");
    }
}

/// A `depth-map` run is not equalized while the switch is untouched; turning
/// the switch on records an equalized run.
#[test]
fn focus_map_run_is_unequalized_by_default_and_an_explicit_on_wins() {
    use focusforge_core::params::ParamValue;

    let mut controller = common::controller_with_frames("focus_map_equalize_default", 3);
    controller.set_fuse_algorithm("depth-map");
    assert!(controller.start_fuse());
    common::wait_for_settle(&mut controller, SETTLE);
    let off = controller.held_checkpoints().last().cloned().unwrap();
    assert_eq!(
        off.registration.equalization, None,
        "not equalized by default"
    );

    controller.set_param_value("prepare", "equalize", ParamValue::Bool(true));
    assert!(controller.start_fuse());
    common::wait_for_settle(&mut controller, SETTLE);
    let on = controller.held_checkpoints().last().cloned().unwrap();
    assert!(
        on.registration.equalization.is_some(),
        "an explicit on wins"
    );
}

/// On an equalized `depth-map` tab a stroke's rendered pixel is the left
/// pane's read of that frame, and that read carries the frame's gain.
#[test]
fn equalized_stroke_matches_left_pane() {
    use focusforge_core::equalize::UNIT_GAIN;
    use focusforge_gui::canvas::{FrameSource, FrameView};

    let mut c = open_equalized_editor("equalized_stroke", 3);
    let held = c.held_checkpoints().last().cloned().unwrap();
    let gains = held.registration.equalization.expect("equalized run").gains;
    assert_ne!(gains[2], UNIT_GAIN, "frame 2 has a gain to apply");

    // A point the fuse took from another frame, so the stroke has to
    // render it rather than keep the sealed pixel.
    let root = held.sources[0].parent().unwrap().to_path_buf();
    let sealed = Sealed::read(&mut c, &root);
    let width = sealed.map.width as usize;
    let at_index = sealed
        .indices
        .iter()
        .position(|&i| i != 2)
        .expect("the fuse took some pixel from another frame");
    let (px, py) = (at_index % width, at_index / width);
    c.select_frame(2);
    set_size(&mut c, 8.0);
    drag(&mut c, &[(px as f32, py as f32)]);
    let stroked = sealed.displayed(&c)[at_index * 3..at_index * 3 + 3].to_vec();

    let view = c
        .selected_frame_view()
        .expect("a fused tab's frame has a view");
    let read = |view: FrameView| {
        let mut source = FrameSource::default();
        source
            .set(
                &c.selected_frame_path().unwrap(),
                Some(view),
                job::host_budget(),
            )
            .expect("the selected frame opens");
        let mut pixel = vec![0u16; 3];
        let rect = Rect::new(px as u32, py as u32, 1, 1);
        source
            .read_into(rect, NonZeroU32::MIN, &mut pixel)
            .expect("the point reads");
        pixel
    };
    assert_eq!(stroked, read(view), "stroke and left pane agree");
    let ungained = read(FrameView {
        gain: UNIT_GAIN,
        ..view
    });
    assert_ne!(stroked, ungained, "the pixel carries the frame's gain");
}

// ---------------------------------------------------------------------
// Region renders run on a worker; the controller installs what they render.
// ---------------------------------------------------------------------

use focusforge_core::algorithm::{AlgorithmError, ReadReq, TileReader};
use focusforge_core::io::{FrameDesc, FrameReader};

/// What a [`GatedReader`] does with a read it serves off the test thread.
#[derive(Clone, Copy)]
enum Fault {
    None,
    Error,
    Panic,
}

/// A reader over a session's own frames that records the thread of every
/// read and holds a read made off the test thread until its gate opens, for
/// at most ten seconds, so a read that runs on the calling thread is
/// recorded and never blocks the test.
struct GatedReader {
    inner: Arc<dyn FrameReader>,
    owner: std::thread::ThreadId,
    gate: Arc<(Mutex<bool>, std::sync::Condvar)>,
    fault: Arc<Mutex<Fault>>,
    reads: Arc<Mutex<Vec<std::thread::ThreadId>>>,
}

/// The test's handle on a [`GatedReader`] it installed.
struct Gate {
    gate: Arc<(Mutex<bool>, std::sync::Condvar)>,
    fault: Arc<Mutex<Fault>>,
    reads: Arc<Mutex<Vec<std::thread::ThreadId>>>,
}

impl Gate {
    /// Swaps the active session's frame reader for a closed gate over it.
    fn install(controller: &mut AppController) -> Gate {
        let edit = controller
            .edit_session_mut()
            .expect("the tab has an edit session");
        let gate = Gate {
            gate: Arc::new((Mutex::new(false), std::sync::Condvar::new())),
            fault: Arc::new(Mutex::new(Fault::None)),
            reads: Arc::new(Mutex::new(Vec::new())),
        };
        edit.sources = Arc::new(GatedReader {
            inner: edit.sources.clone(),
            owner: std::thread::current().id(),
            gate: gate.gate.clone(),
            fault: gate.fault.clone(),
            reads: gate.reads.clone(),
        });
        gate
    }

    fn open(&self) {
        *self.gate.0.lock().unwrap() = true;
        self.gate.1.notify_all();
    }

    fn set_fault(&self, fault: Fault) {
        *self.fault.lock().unwrap() = fault;
    }

    fn read_threads(&self) -> Vec<std::thread::ThreadId> {
        self.reads.lock().unwrap().clone()
    }

    /// How many reads a worker served.
    fn off_thread_reads(&self) -> usize {
        let me = std::thread::current().id();
        self.read_threads().iter().filter(|id| **id != me).count()
    }
}

impl TileReader for GatedReader {
    fn read_plain(&self, frame: usize, rect: Rect, out: &mut [u16]) -> Result<(), AlgorithmError> {
        let me = std::thread::current().id();
        self.reads.lock().unwrap().push(me);
        if me != self.owner {
            let (open, changed) = &*self.gate;
            let (open, timeout) = changed
                .wait_timeout_while(open.lock().unwrap(), Duration::from_secs(10), |open| !*open)
                .unwrap();
            let timed_out = timeout.timed_out() && !*open;
            drop(open);
            if timed_out {
                return Err(AlgorithmError::Failed {
                    algorithm: "gated reader".to_string(),
                    detail: "the gate never opened".to_string(),
                });
            }
            let fault = *self.fault.lock().unwrap();
            match fault {
                Fault::None => {}
                Fault::Error => {
                    return Err(AlgorithmError::Failed {
                        algorithm: "gated reader".to_string(),
                        detail: "injected read failure".to_string(),
                    });
                }
                Fault::Panic => panic!("injected reader panic"),
            }
        }
        self.inner
            .read(ReadReq::plain(frame, rect), out.into())
            .map(drop)
    }
}

impl FrameReader for GatedReader {
    fn len(&self) -> usize {
        self.inner.len()
    }

    fn dimensions(&self) -> (u32, u32) {
        self.inner.dimensions()
    }

    fn frame(&self, index: usize) -> &FrameDesc {
        self.inner.frame(index)
    }
}

/// [`drag`] without settling: the stroke commits, its regions stay queued.
fn drag_unsettled(controller: &mut AppController, path: &[(f32, f32)]) {
    let screen: Vec<(f32, f32)> = path.iter().map(|&(x, y)| at(x, y)).collect();
    press(controller, screen[0]);
    for &(x, y) in &screen[1..] {
        controller.pointer_moved(x, y);
    }
    release(controller, *screen.last().unwrap());
}

/// The thread rendering the open session's regions.
fn session_worker(controller: &AppController) -> std::sync::Weak<()> {
    controller
        .edit_session()
        .unwrap()
        .region_worker()
        .expect("a worker serves the session")
}

/// Waits until a replaced session's region worker has exited, whether it
/// parked its batch first or found the session gone on waking.
fn wait_for_exit(worker: &std::sync::Weak<()>) {
    let start = Instant::now();
    while worker.upgrade().is_some() {
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "the worker outlived its session"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Waits until `events` holds `parks` `RegionRenderReady` events, i.e. a
/// worker has parked that many batches.
fn wait_for_region_render_ready(events: &Mutex<Vec<ShellEvent>>, parks: usize) {
    let start = Instant::now();
    while events
        .lock()
        .unwrap()
        .iter()
        .filter(|event| matches!(event, ShellEvent::RegionRenderReady))
        .count()
        < parks
    {
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "no worker parked a result"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Waits until a worker has begun reading frames through `gate`, so the job
/// it took is running and holds there.
fn wait_for_worker_read(gate: &Gate) {
    let start = Instant::now();
    while gate.off_thread_reads() == 0 {
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "no worker began a render"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// One live tick of the stroke in progress: motion to image point `to`, then
/// the repaint's flush.
fn tick_to(controller: &mut AppController, to: (f32, f32)) {
    let (x, y) = at(to.0, to.1);
    controller.pointer_moved(x, y);
    controller.flush_live_stroke();
}

/// Whether no two of `rects` share a pixel.
fn pairwise_disjoint(rects: &[Rect]) -> bool {
    rects
        .iter()
        .enumerate()
        .all(|(i, a)| rects[i + 1..].iter().all(|b| a.intersect(*b).is_none()))
}

/// Every pixel any of `rects` covers.
fn pixels_of(rects: &[Rect]) -> std::collections::BTreeSet<(u32, u32)> {
    rects
        .iter()
        .flat_map(|r| {
            (r.y..r.y + r.height).flat_map(move |y| (r.x..r.x + r.width).map(move |x| (x, y)))
        })
        .collect()
}

#[test]
fn a_stroke_renders_off_the_ui_thread() {
    let (mut c, root) = open_editor("region_render_off_thread");
    let sealed = Sealed::read(&mut c, &root);
    let gate = Gate::install(&mut c);
    set_size(&mut c, 12.0);
    c.select_frame(1);

    // A live tick: queued for a worker, so nothing shows and nothing is gathered yet.
    let path: Vec<(f32, f32)> = (0..12)
        .map(|i| (8.0 + 3.0 * i as f32, 20.0 + i as f32))
        .collect();
    let screen: Vec<(f32, f32)> = path.iter().map(|&(x, y)| at(x, y)).collect();
    press(&mut c, screen[0]);
    for &(x, y) in &screen[1..] {
        c.pointer_moved(x, y);
    }
    c.flush_live_stroke();
    assert!(ops(&c).is_empty(), "the tick records no op");
    assert!(
        sealed.displayed(&c) == sealed.composite,
        "the tick shows nothing until a worker installs it"
    );
    assert!(
        c.take_rendered_regions().is_empty(),
        "the tick gathered nothing"
    );

    // The commit and the undo return the same way.
    release(&mut c, *screen.last().unwrap());
    assert_eq!(ops(&c).len(), 1);
    assert!(
        c.take_rendered_regions().is_empty(),
        "the commit gathered nothing"
    );
    let info = c.edit_session().unwrap().info();
    let bbox = footprint(&ops(&c)[0], info).unwrap().unwrap();
    c.undo();
    assert!(ops(&c).is_empty(), "the undo stepped at once");
    assert!(c.edit_session().unwrap().can_redo());
    assert!(
        c.take_rendered_regions().is_empty(),
        "the undo gathered nothing"
    );

    gate.open();
    common::settle_region_renders(&mut c);
    let log = c.take_rendered_regions();
    // The tick's region, then the undo's: the release renders no region.
    assert_eq!(log, vec![log[0], bbox], "tick, undo");
    assert!(gate.off_thread_reads() > 0, "the worker read the frames");
    assert_eq!(
        gate.off_thread_reads(),
        gate.read_threads().len(),
        "no read ran on the calling thread"
    );
    sealed.assert_shown(&c, "after the undo settles");
}

/// Edits count as settled only with no live stroke and no region render
/// queued or in flight; a settle after the last install makes them settled.
#[test]
fn edits_settle_after_the_last_region_render() {
    let (mut c, _root) = open_editor("edits_settle");
    let gate = Gate::install(&mut c);
    set_size(&mut c, 12.0);
    c.select_frame(1);
    assert!(c.edits_settled(), "an untouched session is settled");

    let path: Vec<(f32, f32)> = (0..12)
        .map(|i| (8.0 + 3.0 * i as f32, 20.0 + i as f32))
        .collect();
    let screen: Vec<(f32, f32)> = path.iter().map(|&(x, y)| at(x, y)).collect();
    press(&mut c, screen[0]);
    assert!(!c.edits_settled(), "a live stroke is not settled");
    for &(x, y) in &screen[1..] {
        c.pointer_moved(x, y);
    }
    c.flush_live_stroke();
    assert!(
        !c.edits_settled(),
        "a stroke tick with its region render in flight is not settled"
    );

    release(&mut c, *screen.last().unwrap());
    assert!(
        !c.edits_settled(),
        "a committed stroke whose region render is unfinished is not settled"
    );
    assert!(
        !c.settle_region_renders(),
        "the gated worker has not parked its result"
    );
    assert!(!c.edits_settled(), "still in flight after a settle poll");

    gate.open();
    common::settle_region_renders(&mut c);
    assert!(c.edits_settled(), "settled after the last install");

    drag(&mut c, &[(10.0, 10.0), (30.0, 20.0)]);
    assert!(c.edits_settled(), "a settled drag leaves nothing pending");
}

#[test]
fn background_region_render_matches_the_synchronous_one() {
    let name = "region_render_matches_sync";
    let (mut c, root) = open_editor(name);
    let sealed = Sealed::read(&mut c, &root);
    let (composite, zmap) = c.materialize_active_tab_planes().unwrap();
    let registration = sealed.registration.clone();
    let gate = Gate::install(&mut c);
    set_size(&mut c, 14.0);

    // Queued without settling between them, so later regions batch behind
    // the first: three sources, an undo, a redo, then a stroke across the
    // undone area.
    c.select_frame(1);
    drag_unsettled(&mut c, &[(8.0, 10.0), (30.0, 18.0)]);
    c.select_frame(2);
    drag_unsettled(&mut c, &[(40.0, 12.0), (20.0, 30.0)]);
    c.select_frame(0);
    drag_unsettled(&mut c, &[(10.0, 40.0), (46.0, 44.0)]);
    let info = c.edit_session().unwrap().info();
    let strokes = ops(&c);
    let bbox = |i: usize| footprint(&strokes[i], info).unwrap().unwrap();
    c.undo();
    c.undo();
    c.redo();
    c.select_frame(2);
    drag_unsettled(&mut c, &[(5.0, 36.0), (50.0, 46.0)]);
    gate.open();
    common::settle_region_renders(&mut c);

    let regions = c.take_rendered_regions();
    assert!(
        regions.windows(3).any(|w| w == [bbox(2), bbox(1), bbox(1)]),
        "the undos and the redo install their regions in order: {regions:?}"
    );
    sealed.assert_shown(&c, "after every region settled");

    // The same final ops composed synchronously: opened as a chain over the
    // same composite and frames.
    let mut fresh = job::open_edit_session(
        Some(&zmap),
        &composite,
        job::FrameSource::Open {
            frames: (0..3).map(|i| root.join(format!("{i:02}.tif"))).collect(),
            budget: job::host_budget(),
            precision: Default::default(),
        },
        registration,
        16,
        Vec::new(),
        ops(&c),
        std::collections::HashMap::new(),
    )
    .expect("a second session over the same frames opens");
    assert_eq!(fresh.stack_ops(), ops(&c), "the same op list");
    fresh.tiles.take_rendered_regions();

    let view = c.edited_view().unwrap();
    let shown = |tiles: &focusforge_gui::canvas::ResidentTiles| {
        let mut samples = sealed.composite.clone();
        overlay_edited(&mut samples, sealed.map, NonZeroU32::MIN, 3, tiles, None);
        samples
    };
    assert!(
        shown(view.tiles) == shown(&fresh.tiles),
        "the displayed image equals the synchronous render's"
    );
}

#[test]
fn a_region_render_for_a_replaced_session_is_dropped() {
    // (a) A row restored while a stroke's regions are in flight.
    let name = "region_render_restored";
    let (mut c, root) = open_editor(name);
    let sealed = Sealed::read(&mut c, &root);
    let gate = Gate::install(&mut c);
    set_size(&mut c, 8.0);
    c.select_frame(2);
    drag_unsettled(&mut c, &[(40.0, 30.0), (50.0, 44.0)]);
    let worker = session_worker(&c);
    assert!(c.save_checkpoint());
    c.select_checkpoint_row(row_index(&c, "held:0"));
    common::settle_session(&mut c);
    assert!(
        c.edit_session().unwrap().stack_ops().is_empty(),
        "the restored row's own chain"
    );
    gate.open();
    wait_for_exit(&worker);
    common::settle_region_renders(&mut c);
    assert!(
        c.take_rendered_regions().is_empty(),
        "the replaced session's regions never reach the new one"
    );
    assert!(sealed.displayed(&c) == sealed.composite);

    // (b) A tab closed while its regions are in flight.
    let name = "region_render_closed";
    let (mut c, _) = open_editor(name);
    let gate = Gate::install(&mut c);
    set_size(&mut c, 8.0);
    c.select_frame(1);
    drag_unsettled(&mut c, &[(10.0, 10.0), (30.0, 20.0)]);
    let worker = session_worker(&c);
    c.close_project(0);
    gate.open();
    wait_for_exit(&worker);
    common::settle_region_renders(&mut c);
    assert!(c.edit_session().is_none());

    // (c) A plain save is not a replacement: its regions land.
    let name = "region_render_saved";
    let (mut c, _) = open_editor(name);
    let gate = Gate::install(&mut c);
    set_size(&mut c, 8.0);
    c.select_frame(1);
    drag_unsettled(&mut c, &[(10.0, 10.0), (30.0, 20.0)]);
    save_to_proposed(&mut c);
    gate.open();
    common::settle_region_renders(&mut c);
    assert!(
        !c.take_rendered_regions().is_empty(),
        "the save kept the session, so its regions land"
    );
    assert!(!c.edit_session().unwrap().stack_ops().is_empty());

    // (d) A result for a switched-away tab lands on its own tab.
    let name = "region_render_switched";
    let (mut c, _) = open_editor(name);
    let events = record_events(&mut c);
    let gate = Gate::install(&mut c);
    set_size(&mut c, 8.0);
    c.select_frame(1);
    drag_unsettled(&mut c, &[(10.0, 10.0), (30.0, 20.0)]);
    open_mantis64_tab(&mut c, &format!("{name}_other"), 2);
    gate.open();
    wait_for_region_render_ready(&events, 1);
    common::settle_region_renders(&mut c);
    assert!(
        c.take_rendered_regions().is_empty(),
        "nothing lands on the active tab"
    );
    c.select_project(0);
    assert!(
        !c.take_rendered_regions().is_empty(),
        "the first tab's tiles took its own regions"
    );
}

#[test]
fn a_failed_background_region_render_keeps_the_edit() {
    let (mut c, root) = open_editor("region_render_fails");
    let sealed = Sealed::read(&mut c, &root);
    let gate = Gate::install(&mut c);
    gate.open();
    set_size(&mut c, 10.0);
    c.select_frame(1);

    for (fault, case) in [(Fault::Error, "a failed read"), (Fault::Panic, "a panic")] {
        gate.set_fault(fault);
        let before = ops(&c).len();
        drag(&mut c, &[(8.0, 12.0 + 8.0 * before as f32), (40.0, 20.0)]);
        assert_eq!(ops(&c).len(), before + 1, "{case}: the stroke stays");
        assert!(
            c.take_rendered_regions().is_empty(),
            "{case}: nothing installed"
        );
        assert!(
            sealed.displayed(&c) == sealed.composite,
            "{case}: the pane keeps its previous pixels"
        );
    }
    assert_eq!(ops(&c).len(), 2);

    c.undo();
    assert_eq!(ops(&c).len(), 1, "undo still steps the history");
    common::settle_region_renders(&mut c);
    c.take_rendered_regions();

    gate.set_fault(Fault::None);
    drag(&mut c, &[(10.0, 50.0), (44.0, 54.0)]);
    assert!(
        !c.take_rendered_regions().is_empty(),
        "later strokes settle"
    );
    c.redo();
    c.undo();
    c.undo();
    c.undo();
    common::settle_region_renders(&mut c);
    sealed.assert_shown(&c, "after the history unwinds");

    let workers: std::collections::HashSet<_> = gate.read_threads().into_iter().collect();
    assert_eq!(
        workers.len(),
        1,
        "the faulted strokes and the clean ones render on one worker thread"
    );
}

/// Ticks queued while a worker holds an earlier one render as one pass over
/// the union of their footprints: disjoint regions, each pixel once.
#[test]
fn queued_live_ticks_render_once_over_their_union() {
    let (mut c, root) = open_editor("queued_ticks_union");
    let sealed = Sealed::read(&mut c, &root);
    let events = record_events(&mut c);
    let gate = Gate::install(&mut c);
    set_size(&mut c, 8.0);
    c.select_frame(1);
    let view = c.brush_toolbar_view();
    let (radius, softness) = (view.size / 2.0, view.soft / 100.0);
    let info = c.edit_session().unwrap().info();

    // The worker holds the first tick at the closed gate; four more queue
    // behind it. Neighbouring ticks overlap; the second and fourth leave a
    // gap, the second and fifth touch along an edge.
    let trace = [
        (8.0, 10.0),
        (14.0, 10.0),
        (24.0, 10.0),
        (34.0, 24.0),
        (24.0, 38.0),
        (24.0, 20.0),
    ];
    press(&mut c, at(trace[0].0, trace[0].1));
    tick_to(&mut c, trace[1]);
    wait_for_worker_read(&gate);
    for &point in &trace[2..] {
        tick_to(&mut c, point);
    }
    let ticks = c
        .edit_session()
        .unwrap()
        .stroke
        .as_ref()
        .expect("the stroke is live")
        .tick_rects
        .clone();
    assert_eq!(ticks.len(), 5);
    assert!(ticks[1].intersect(ticks[2]).is_some());
    assert!(ticks[2].intersect(ticks[3]).is_some());
    assert!(ticks[3].intersect(ticks[4]).is_some());
    assert!(ticks[1].intersect(ticks[3]).is_none());
    assert!(ticks[1].intersect(ticks[4]).is_none());
    assert_eq!(ticks[1].y + ticks[1].height, ticks[4].y, "adjacent");

    gate.open();
    wait_for_region_render_ready(&events, 2);
    assert!(c.settle_region_renders(), "both batches installed at once");
    let log = c.take_rendered_regions();
    assert_eq!(log[0], ticks[0], "the first tick renders alone");
    let merged = &log[1..];
    assert!(pairwise_disjoint(merged), "regions overlap: {merged:?}");
    assert!(
        pixels_of(merged) == pixels_of(&ticks[1..]),
        "the merged regions cover the four footprints and nothing else: {merged:?}"
    );

    let stroke = Op::frame_stroke(1, rounded(&trace), radius, softness);
    assert!(
        sealed.displayed(&c) == sealed.expected(&[stroke], info),
        "the trace so far over the pre-stroke samples"
    );
}

/// A bound the worker meets however slowly a debug build renders.
const AMPLE_BOUND: Duration = Duration::from_secs(10);

/// A live tick's result is installed by the bounded settle that follows its
/// flush, with no wake served: a segment of each length, in a mode that
/// replaces and one that compares, so a fixed region cannot pass.
#[test]
fn live_tick_result_is_settled_before_the_next_frame() {
    for (mode, percent) in [(BrushMode::Normal, 100), (BrushMode::Lighten, 60)] {
        let (mut c, root) = open_editor(&format!("live_tick_settled_{mode:?}"));
        let sealed = Sealed::read(&mut c, &root);
        set_size(&mut c, 10.0);
        c.select_frame(1);
        set_look(&mut c, mode, percent);
        press(&mut c, at(8.0, 20.0));
        let mut generation = c.edit_session().unwrap().tiles.generation();
        let mut regions = Vec::new();
        for to in [(16.0, 20.0), (44.0, 34.0)] {
            let (x, y) = at(to.0, to.1);
            c.pointer_moved(x, y);
            assert!(c.flush_live_stroke(), "{mode:?}: the motion queues a tick");
            assert!(
                c.settle_live_tick(AMPLE_BOUND),
                "{mode:?}: the tick is the only render and it is installed"
            );
            let tick = *c
                .edit_session()
                .unwrap()
                .stroke
                .as_ref()
                .expect("the stroke is live")
                .tick_rects
                .last()
                .unwrap();
            assert_eq!(
                c.take_rendered_regions(),
                vec![tick],
                "{mode:?}: the install log holds the tick's region"
            );
            generation += 1;
            assert_eq!(
                c.edit_session().unwrap().tiles.generation(),
                generation,
                "{mode:?}: the install bumped the generation once"
            );
            regions.push(tick);
        }
        assert_ne!(
            (regions[0].width, regions[0].height),
            (regions[1].width, regions[1].height),
            "{mode:?}: the segments differ in length"
        );
        assert!(
            sealed.displayed(&c) != sealed.composite,
            "{mode:?}: the pane shows the tick"
        );
    }
}

/// A worker that has not parked within the bound leaves the settle empty
/// handed and returning; the tick lands through the wake once the worker
/// parks, and a second wake finds nothing to install. A worker that panics
/// fails its tick alone.
#[test]
fn live_tick_slower_than_the_bound_lands_on_the_next_wake() {
    let (mut c, root) = open_editor("live_tick_slower_than_the_bound");
    let sealed = Sealed::read(&mut c, &root);
    let events = record_events(&mut c);
    let gate = Gate::install(&mut c);
    set_size(&mut c, 10.0);
    c.select_frame(1);
    let trace = [(8.0, 20.0), (20.0, 24.0), (30.0, 40.0)];
    press(&mut c, at(trace[0].0, trace[0].1));
    tick_to(&mut c, trace[1]);
    wait_for_worker_read(&gate);

    let start = Instant::now();
    assert!(
        !c.settle_live_tick(Duration::from_millis(20)),
        "the held worker has parked nothing"
    );
    assert!(
        start.elapsed() < Duration::from_secs(5),
        "the settle waits for the bound, not for the worker"
    );
    assert!(c.take_rendered_regions().is_empty(), "nothing installed");
    assert!(sealed.displayed(&c) == sealed.composite, "nothing shown");

    gate.open();
    wait_for_region_render_ready(&events, 1);
    assert!(
        c.install_parked_region_renders(),
        "the wake finds the batch"
    );
    assert_eq!(c.take_rendered_regions().len(), 1, "the tick landed");
    assert!(
        !c.install_parked_region_renders(),
        "a wake whose batch is settled finds nothing"
    );
    assert!(
        c.take_rendered_regions().is_empty(),
        "nothing installed twice"
    );

    // The rest of the stroke lands; the released view is the saved render.
    tick_to(&mut c, trace[2]);
    assert!(c.settle_live_tick(AMPLE_BOUND), "the next tick lands");
    release(&mut c, at(trace[2].0, trace[2].1));
    common::settle_region_renders(&mut c);
    let shown = displayed_whole(&mut c);
    let path = save_to_proposed(&mut c);
    assert!(
        shown == saved_render(&path),
        "the view differs from the save"
    );

    // A tick that panics fails alone; the next tick and the release land.
    c.take_rendered_regions();
    gate.set_fault(Fault::Panic);
    press(&mut c, at(8.0, 52.0));
    tick_to(&mut c, (20.0, 52.0));
    assert!(
        c.settle_live_tick(AMPLE_BOUND),
        "the failed batch is parked and taken"
    );
    assert!(
        c.take_rendered_regions().is_empty(),
        "the panicked tick installed nothing"
    );
    gate.set_fault(Fault::None);
    tick_to(&mut c, (34.0, 56.0));
    assert!(c.settle_live_tick(AMPLE_BOUND), "the next tick lands");
    assert_eq!(
        c.take_rendered_regions().len(),
        1,
        "the next tick installed"
    );
    release(&mut c, at(34.0, 56.0));
    common::settle_region_renders(&mut c);
    assert_eq!(ops(&c).len(), 1, "the release kept the second stroke");
}

/// A pass over merged ticks installs the samples that rendering them one at
/// a time does, in every blend mode, and both show the whole path so far over
/// the pre-stroke samples. The trace returns to its start across segments that
/// do not reach it, so the late ticks overlap early paint.
#[test]
fn merged_live_ticks_match_in_order_rendering() {
    let trace = [
        (8.0, 14.0),
        (16.0, 14.0),
        (26.0, 16.0),
        (36.0, 26.0),
        (28.0, 38.0),
        (18.0, 44.0),
        (8.0, 36.0),
        (6.0, 22.0),
        (12.0, 15.0),
    ];
    for mode in [
        BrushMode::Normal,
        BrushMode::Lighten,
        BrushMode::Darken,
        BrushMode::Detail,
    ] {
        let case = format!("{mode:?}");
        let (mut ordered, ordered_root) = open_editor(&format!("merged_ticks_{case}_ordered"));
        let (mut merged, merged_root) = open_editor(&format!("merged_ticks_{case}_merged"));
        let sealed = [
            Sealed::read(&mut ordered, &ordered_root),
            Sealed::read(&mut merged, &merged_root),
        ];
        let info = ordered.edit_session().unwrap().info();
        let events = record_events(&mut merged);
        let gate = Gate::install(&mut merged);
        for c in [&mut ordered, &mut merged] {
            set_size(c, 8.0);
            set_look(c, mode, 60);
            c.select_frame(1);
            press(c, at(trace[0].0, trace[0].1));
        }
        let view = ordered.brush_toolbar_view();
        let path_to = |end: usize| Op::BrushStroke {
            source: StrokeSource::Frame(1),
            path: rounded(&trace[..=end]),
            radius: view.size / 2.0,
            softness: view.soft / 100.0,
            mode,
            opacity: view.opacity / 100.0,
        };

        for (end, &point) in trace.iter().enumerate().skip(1) {
            tick_to(&mut ordered, point);
            common::settle_region_renders(&mut ordered);
            assert!(
                sealed[0].displayed(&ordered) == sealed[0].expected(&[path_to(end)], info),
                "{case} tick {end}: the path so far over the pre-stroke samples"
            );
        }
        tick_to(&mut merged, trace[1]);
        wait_for_worker_read(&gate);
        for &point in &trace[2..] {
            tick_to(&mut merged, point);
        }
        gate.open();
        wait_for_region_render_ready(&events, 2);
        common::settle_region_renders(&mut merged);
        let log = merged.take_rendered_regions();
        assert!(
            pairwise_disjoint(&log[1..]),
            "{case}: the queued ticks overlap: {log:?}"
        );
        assert!(
            displayed_whole(&mut merged) == displayed_whole(&mut ordered),
            "{case}: the live view of merged ticks differs from in-order rendering"
        );
        assert!(
            sealed[1].displayed(&merged) == sealed[1].expected(&[path_to(trace.len() - 1)], info),
            "{case}: the merged ticks show the whole path over the pre-stroke samples"
        );

        let last = trace[trace.len() - 1];
        for c in [&mut ordered, &mut merged] {
            release(c, at(last.0, last.1));
            common::settle_region_renders(c);
        }
        let shown = displayed_whole(&mut merged);
        assert!(
            shown == displayed_whole(&mut ordered),
            "{case}: the released views differ"
        );
        let saved = saved_render(&save_to_proposed(&mut merged));
        assert!(
            shown == saved,
            "{case}: the released view differs from the saved render"
        );
    }
}

/// The worker starts the next batch while the previous one waits to be
/// installed, and that batch reads what the previous one rendered.
#[test]
fn next_region_batch_starts_before_the_previous_is_installed() {
    let (mut c, root) = open_editor("next_batch_before_install");
    let sealed = Sealed::read(&mut c, &root);
    let events = record_events(&mut c);
    set_size(&mut c, 10.0);
    set_look(&mut c, BrushMode::Normal, 50);
    c.select_frame(1);
    drag(&mut c, &[(10.0, 12.0), (34.0, 20.0)]);
    sealed.assert_shown(&c, "the settled stroke");
    c.take_rendered_regions();
    events.lock().unwrap().clear();

    c.undo();
    wait_for_region_render_ready(&events, 1);
    c.redo();
    wait_for_region_render_ready(&events, 2);
    assert!(
        c.take_rendered_regions().is_empty(),
        "both batches wait to be installed"
    );
    common::settle_region_renders(&mut c);
    sealed.assert_shown(&c, "after one settle");
    assert_eq!(ops(&c).len(), 1);
}

/// One worker thread serves a session from its first render until the tab
/// closes.
#[test]
fn one_region_worker_serves_a_session() {
    let (mut c, _root) = open_editor("one_region_worker");
    let gate = Gate::install(&mut c);
    gate.open();
    set_size(&mut c, 6.0);
    c.select_frame(1);
    let path: Vec<(f32, f32)> = (0..40)
        .map(|i| (6.0 + 1.2 * i as f32, 14.0 + 0.8 * i as f32))
        .collect();
    drag_ticked(&mut c, &path);

    let threads: std::collections::HashSet<_> = gate.read_threads().into_iter().collect();
    assert_eq!(threads.len(), 1, "every read ran on one thread");
    assert!(!threads.contains(&std::thread::current().id()));
    let worker = c
        .edit_session()
        .unwrap()
        .region_worker()
        .expect("a worker serves the session");
    assert!(
        worker.upgrade().is_some(),
        "the worker runs while the tab is open"
    );

    c.close_project(0);
    let start = Instant::now();
    while worker.upgrade().is_some() {
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "the worker outlived its session"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

// ---------------------------------------------------------------------
// A modal or the Projects overlay hides the brush cursor and blocks the
// canvas beneath it.
// ---------------------------------------------------------------------

/// Raises the one grouping question from two single-frame subfolders --
/// the same ambiguous shape a real folder scan produces, small fixture
/// frames standing in for a user's own subject folders.
fn raise_question(controller: &mut AppController, name: &str) {
    let root = common::tree(&format!("{name}_question"));
    for (subject, frame) in [("subject-a", 0usize), ("subject-b", 1)] {
        let dir = root.join(subject);
        fs::create_dir_all(&dir).unwrap();
        fs::copy(
            common::fixture_frame("mantis-64", frame),
            dir.join("00.tif"),
        )
        .unwrap();
    }
    assert!(matches!(
        common::open_and_settle(controller, &[root]),
        OpenOutcome::Question(..)
    ));
}

/// Raises the "No frames here" refusal from an empty folder -- whether
/// classification refuses it synchronously or a worker settles it, either
/// way [`AppController::last_refusal`] ends up `Some`.
fn raise_refusal(controller: &mut AppController, name: &str) {
    let root = common::tree(&format!("{name}_refusal"));
    if let Some(handle) = controller.open_paths(&[root]) {
        handle.join().expect("the load worker must not panic");
        assert!(matches!(
            controller.settle_open(),
            Some(OpenOutcome::Refused(_))
        ));
    }
    assert!(
        controller.last_refusal().is_some(),
        "an empty folder must refuse"
    );
}

#[test]
fn brush_cursor_hidden_under_every_modal() {
    // Settings.
    {
        let (mut c, _) = open_editor("cursor_settings");
        assert!(c.brush_cursor_view().is_some(), "settings: visible before");
        c.open_settings();
        assert!(c.brush_cursor_view().is_none(), "settings: armed=false");
        c.select_function(FunctionId::Pipette);
        assert!(c.brush_cursor_view().is_none(), "settings: armed=true");
        c.select_function(FunctionId::BRUSH);
        c.close_settings();
        assert!(
            c.brush_cursor_view().is_some(),
            "settings: visible after close"
        );
    }
    // The close guard.
    {
        let (mut c, _) = open_editor("cursor_close_guard");
        assert!(
            c.brush_cursor_view().is_some(),
            "close guard: visible before"
        );
        let index = c.active_project().unwrap();
        c.request_close(index);
        assert!(c.pending_close().is_some());
        assert!(c.brush_cursor_view().is_none(), "close guard: armed=false");
        c.select_function(FunctionId::Pipette);
        assert!(c.brush_cursor_view().is_none(), "close guard: armed=true");
        c.select_function(FunctionId::BRUSH);
        c.cancel_close();
        assert!(
            c.brush_cursor_view().is_some(),
            "close guard: visible after close"
        );
    }
    // The frame-set warning -- raised from Stacking mode (the only mode
    // `remove_frame` accepts), cleared back into Editor before the checks:
    // `brush_cursor_view` has no mode check of its own.
    {
        let (mut c, _) = open_editor("cursor_frame_warning");
        assert!(
            c.brush_cursor_view().is_some(),
            "frame warning: visible before"
        );
        c.set_mode(ShellMode::Stacking);
        c.remove_frame(0);
        assert!(c.pending_frame_change().is_some());
        assert!(c.set_mode(ShellMode::Editor));
        assert!(
            c.brush_cursor_view().is_none(),
            "frame warning: armed=false"
        );
        c.select_function(FunctionId::Pipette);
        assert!(c.brush_cursor_view().is_none(), "frame warning: armed=true");
        c.select_function(FunctionId::BRUSH);
        c.cancel_frame_change();
        assert!(
            c.brush_cursor_view().is_some(),
            "frame warning: visible after close"
        );
    }
    // The grouping question.
    {
        let (mut c, _) = open_editor("cursor_question");
        assert!(c.brush_cursor_view().is_some(), "question: visible before");
        raise_question(&mut c, "cursor_question");
        assert!(c.brush_cursor_view().is_none(), "question: armed=false");
        c.select_function(FunctionId::Pipette);
        assert!(c.brush_cursor_view().is_none(), "question: armed=true");
        c.select_function(FunctionId::BRUSH);
        c.cancel_question();
        assert!(
            c.brush_cursor_view().is_some(),
            "question: visible after close"
        );
    }
    // The refusal dialog.
    {
        let (mut c, _) = open_editor("cursor_refusal");
        assert!(c.brush_cursor_view().is_some(), "refusal: visible before");
        raise_refusal(&mut c, "cursor_refusal");
        assert!(c.brush_cursor_view().is_none(), "refusal: armed=false");
        c.select_function(FunctionId::Pipette);
        assert!(c.brush_cursor_view().is_none(), "refusal: armed=true");
        c.select_function(FunctionId::BRUSH);
        c.dismiss_refusal();
        assert!(
            c.brush_cursor_view().is_some(),
            "refusal: visible after close"
        );
    }
    // The Projects overlay.
    {
        let (mut c, _) = open_editor("cursor_overlay");
        assert!(c.brush_cursor_view().is_some(), "overlay: visible before");
        c.toggle_projects_overlay();
        assert!(c.brush_cursor_view().is_none(), "overlay: armed=false");
        c.select_function(FunctionId::Pipette);
        assert!(c.brush_cursor_view().is_none(), "overlay: armed=true");
        c.select_function(FunctionId::BRUSH);
        c.toggle_projects_overlay();
        assert!(
            c.brush_cursor_view().is_some(),
            "overlay: visible after close"
        );
    }
    // Keep/Discard divergence, on a Stacking-mode tab: no test hook parks a
    // divergent run on a tab already holding a checkpoint, and
    // `brush_cursor_view` has no mode check either way.
    {
        let mut c = scratch_controller("cursor_divergence");
        common::open_frames_from(&mut c, "mantis-64", "cursor_divergence", 3);
        c.set_pane_geometry(LEFT, RIGHT);
        assert!(
            c.brush_cursor_view().is_some(),
            "divergence: visible before"
        );
        assert!(c.start_fuse());
        settle_all(&mut c);
        assert!(c.pending_divergence().is_some());
        assert!(c.brush_cursor_view().is_none(), "divergence: armed=false");
        c.select_function(FunctionId::Pipette);
        assert!(c.brush_cursor_view().is_none(), "divergence: armed=true");
        c.select_function(FunctionId::BRUSH);
        assert!(c.keep_fused().is_some());
        assert!(c.pending_divergence().is_none());
        // `keep_fused` clears the viewport for a refit against the new
        // checkpoint's own extent -- `fit_if_unfitted` is what every real
        // repaint runs before drawing a cursor over it.
        c.fit_if_unfitted();
        assert!(
            c.brush_cursor_view().is_some(),
            "divergence: visible after Keep"
        );
    }
}

/// Records everything a canvas-blocking modal must leave untouched: zoom,
/// pan, the selected source and the pipette's armed state.
fn assert_wheel_key_pipette_blocked(c: &mut AppController, case: &str) {
    let draw = c.plane_draw();
    c.wheel(0.0, 60.0, 0.0, 0.0, NO_MODS);
    assert_eq!(
        c.plane_draw(),
        draw,
        "{case}: a plain wheel must not zoom or pan"
    );

    let source = c.brush_source();
    c.wheel(0.0, 60.0, 0.0, 0.0, CTRL);
    assert_eq!(
        c.brush_source(),
        source,
        "{case}: Ctrl + wheel must not step the source"
    );

    let ops_before = c.edit_session().map(|session| session.ops().count());
    c.key(true, "z", CTRL);
    c.key(true, "Z", CTRL_SHIFT);
    assert_eq!(
        c.edit_session().map(|session| session.ops().count()),
        ops_before,
        "{case}: Ctrl + Z / Ctrl + Shift + Z must step nothing"
    );

    // The pipette arms only while the editor is enabled; a pending
    // divergence leaves it muted.
    c.select_function(FunctionId::Pipette);
    let armed = c.brush_toolbar_view().picking;
    assert_eq!(
        armed,
        c.editor_enabled(),
        "{case}: the pipette arms or is muted"
    );
    press(c, at(30.0, 30.0));
    release(c, at(30.0, 30.0));
    assert_eq!(
        c.brush_toolbar_view().picking,
        armed,
        "{case}: a blocked click must not disarm the pipette"
    );
    c.select_function(FunctionId::BRUSH);
}

/// A brush drag over either pane, blocked: neither pane's press starts a
/// stroke, so the edit session's op list and the displayed image stay exactly
/// as they were.
fn assert_drag_blocked(c: &mut AppController, case: &str) {
    let before_ops = ops(c);
    let before_image = displayed_whole(c);
    press(c, at_pane(LEFT, 10.0, 10.0));
    c.pointer_moved(at_pane(LEFT, 20.0, 15.0).0, at_pane(LEFT, 20.0, 15.0).1);
    release(c, at_pane(LEFT, 20.0, 15.0));
    press(c, at(10.0, 10.0));
    c.pointer_moved(at(20.0, 15.0).0, at(20.0, 15.0).1);
    release(c, at(20.0, 15.0));
    assert_eq!(ops(c), before_ops, "{case}: a blocked drag must add no op");
    common::settle_region_renders(c);
    assert!(
        displayed_whole(c) == before_image,
        "{case}: a blocked drag must not touch the image"
    );
}

#[test]
fn canvas_input_blocked_under_every_modal() {
    {
        let (mut c, _) = open_editor("blocked_settings");
        c.open_settings();
        assert_drag_blocked(&mut c, "settings");
        assert_wheel_key_pipette_blocked(&mut c, "settings");
        c.close_settings();
    }
    {
        let (mut c, _) = open_editor("blocked_close_guard");
        let index = c.active_project().unwrap();
        c.request_close(index);
        assert!(c.pending_close().is_some());
        assert_drag_blocked(&mut c, "close guard");
        assert_wheel_key_pipette_blocked(&mut c, "close guard");
        c.cancel_close();
    }
    {
        let (mut c, _) = open_editor("blocked_frame_warning");
        c.set_mode(ShellMode::Stacking);
        c.remove_frame(0);
        assert!(c.pending_frame_change().is_some());
        assert!(c.set_mode(ShellMode::Editor));
        assert_drag_blocked(&mut c, "frame warning");
        assert_wheel_key_pipette_blocked(&mut c, "frame warning");
        c.cancel_frame_change();
    }
    {
        let (mut c, _) = open_editor("blocked_question");
        raise_question(&mut c, "blocked_question");
        assert_drag_blocked(&mut c, "grouping question");
        assert_wheel_key_pipette_blocked(&mut c, "grouping question");
        c.cancel_question();
    }
    {
        let (mut c, _) = open_editor("blocked_refusal");
        raise_refusal(&mut c, "blocked_refusal");
        assert_drag_blocked(&mut c, "refusal");
        assert_wheel_key_pipette_blocked(&mut c, "refusal");
        c.dismiss_refusal();
    }
    {
        let (mut c, _) = open_editor("blocked_overlay");
        c.toggle_projects_overlay();
        assert_drag_blocked(&mut c, "projects overlay");
        assert_wheel_key_pipette_blocked(&mut c, "projects overlay");
        c.toggle_projects_overlay();
    }
    {
        let mut c = scratch_controller("blocked_divergence");
        common::open_frames_from(&mut c, "mantis-64", "blocked_divergence", 3);
        c.set_pane_geometry(LEFT, RIGHT);
        assert!(c.start_fuse());
        settle_all(&mut c);
        assert!(c.pending_divergence().is_some());
        assert_wheel_key_pipette_blocked(&mut c, "divergence");
        assert!(c.keep_fused().is_some());
    }
}

#[test]
fn modal_opening_mid_stroke_leaves_no_live_drag() {
    let (mut c, _) = open_editor("modal_mid_stroke");
    set_size(&mut c, 8.0);
    c.select_frame(1);

    // A live stroke, half drawn, then a modal opens mid-drag.
    press(&mut c, at(10.0, 10.0));
    c.pointer_moved(at(20.0, 15.0).0, at(20.0, 15.0).1);
    c.open_settings();
    // Further motion while blocked commits no further stamp.
    c.pointer_moved(at(50.0, 40.0).0, at(50.0, 40.0).1);
    release(&mut c, at(50.0, 40.0));
    assert_eq!(
        ops(&c),
        vec![Op::frame_stroke(
            1,
            vec![Point { x: 10, y: 10 }, Point { x: 20, y: 15 }],
            c.brush_toolbar_view().size / 2.0,
            c.brush_toolbar_view().soft_fraction
        )],
        "the stroke ends on the next pointer-up, with nothing added after the modal opened"
    );

    // A press that arrives while the modal is still open starts no drag,
    // so nothing is left live once it closes.
    let before = ops(&c);
    press(&mut c, at(30.0, 30.0));
    c.pointer_moved(at(35.0, 32.0).0, at(35.0, 32.0).1);
    release(&mut c, at(35.0, 32.0));
    c.close_settings();
    assert_eq!(
        ops(&c),
        before,
        "a press under a modal must start no drag, and closing it must not resume one"
    );
}

#[test]
fn refusal_dialog_counts_as_modal() {
    let mut controller = scratch_controller("refusal_modal");
    open_mantis64_tab(&mut controller, "refusal_modal", 2);
    controller.set_align_algorithm("");
    assert!(!controller.modal_open(), "nothing raised yet");
    assert!(!controller.canvas_blocked());

    assert!(!controller.start_fuse());
    assert!(
        controller
            .last_refusal()
            .is_some_and(|m| !english(m).is_empty()),
        "the refusal must be reported"
    );
    assert!(
        controller.modal_open(),
        "a raised refusal counts as an open modal"
    );
    assert!(controller.canvas_blocked());

    controller.dismiss_refusal();
    assert!(!controller.modal_open(), "answering clears it");
    assert!(!controller.canvas_blocked());
}

#[test]
fn refusal_dismissed_without_picker() {
    use focusforge_gui::ChromeKey;
    use focusforge_gui::input_map::Modifiers;
    let escape = |c: &mut AppController| c.chrome_key("\u{1b}", Modifiers::NONE);

    let mut controller = AppController::new();
    raise_refusal(&mut controller, "refusal_escape_folder_empty");
    assert!(controller.modal_open());
    assert_eq!(escape(&mut controller), ChromeKey::RefusalDismissed);
    assert!(
        !controller.modal_open(),
        "Escape closes the folder-empty refusal"
    );

    let dir = common::fixture_copy("projects", "refusal_escape_titled");
    assert!(matches!(
        common::open_and_settle(&mut controller, &[dir.join("corrupt.ffp")]),
        OpenOutcome::Refused(_)
    ));
    assert!(controller.refusal_title().is_some(), "a titled refusal");
    assert!(controller.modal_open());
    assert_eq!(escape(&mut controller), ChromeKey::RefusalDismissed);
    assert!(!controller.modal_open(), "Escape closes a titled refusal");

    controller.toggle_projects_overlay();
    raise_refusal(&mut controller, "refusal_escape_over_overlay");
    assert_eq!(escape(&mut controller), ChromeKey::RefusalDismissed);
    assert!(!controller.modal_open());
    assert!(
        controller.projects_overlay_open(),
        "the refusal closes first; the overlay stays open"
    );
    assert_eq!(escape(&mut controller), ChromeKey::Consumed);
    assert!(!controller.projects_overlay_open());
}

// ---------------------------------------------------------------------
// In-memory checkpoints and the project save.
// ---------------------------------------------------------------------

/// The active tab's current checkpoint row, by its list id.
fn current_row(controller: &AppController) -> Option<String> {
    controller
        .checkpoints_panel()
        .entries
        .iter()
        .find(|entry| entry.selected)
        .and_then(|entry| entry.id.clone())
}

fn row_index(controller: &AppController, id: &str) -> usize {
    controller
        .checkpoints_panel()
        .entries
        .iter()
        .position(|entry| entry.id.as_deref() == Some(id))
        .unwrap_or_else(|| panic!("no row for {id}"))
}

/// A stroke at column `x` that changes the map there: the source the pixel
/// does not show yet.
fn paint(controller: &mut AppController, x: i32) {
    let session = controller
        .edit_session_mut()
        .expect("the tab has an edit session");
    let shown = session
        .stored_source(x as u32, 20)
        .expect("the column lies inside the map");
    session
        .append(Op::frame_stroke(
            u16::from(shown == 0),
            vec![Point { x, y: 20 }],
            4.0,
            0.0,
        ))
        .expect("a dab inside the map applies");
}

fn reopen(path: &Path, name: &str) -> AppController {
    let mut controller = scratch_controller(name);
    assert!(matches!(
        common::open_and_settle(&mut controller, &[path.to_path_buf()]),
        OpenOutcome::Opened(_)
    ));
    controller
}

fn saved(path: &Path) -> Project {
    Project::open(path).expect("the saved project opens")
}

/// `id`'s Z-Map blob in the saved project.
fn saved_zmap_blob(path: &Path, id: &str) -> String {
    saved(path)
        .history()
        .get(id)
        .expect("the checkpoint is saved")
        .zmap_blob
        .clone()
}

fn saved_ids(path: &Path) -> Vec<String> {
    saved(path)
        .history()
        .all()
        .iter()
        .map(|c| c.id.clone())
        .collect()
}

/// The one saved checkpoint of `path` that is not in `known`.
fn added_checkpoint(path: &Path, known: &[String]) -> project::Checkpoint {
    let project = saved(path);
    let added: Vec<&project::Checkpoint> = project
        .history()
        .all()
        .into_iter()
        .filter(|c| !known.contains(&c.id))
        .collect();
    assert_eq!(added.len(), 1, "exactly one checkpoint is new");
    added[0].clone()
}

/// Fuses two frames, saves, then paints and saves once more per entry of
/// `strokes`. Returns the project file and its checkpoint ids, oldest first.
fn saved_chain(name: &str, strokes: &[i32]) -> (PathBuf, Vec<String>) {
    let mut controller = scratch_controller(name);
    open_fused_tab(&mut controller, &format!("{name}_frames"), 2);
    let path = save_to_proposed(&mut controller);
    let mut chain = vec![saved(&path).checkpoint().id.clone()];
    for &x in strokes {
        paint(&mut controller, x);
        assert!(controller.save_active_project(|_| None));
        chain.push(saved(&path).checkpoint().id.clone());
    }
    (path, chain)
}

#[test]
fn saving_a_modified_live_writes_an_automatic_checkpoint_first() {
    // A never-saved project: fuse, paint, save.
    let mut controller = scratch_controller("auto_checkpoint_new");
    open_fused_tab(&mut controller, "auto_checkpoint_new_frames", 2);
    paint(&mut controller, 20);
    let painted_ops = ops(&controller);
    let path = save_to_proposed(&mut controller);

    let project = saved(&path);
    assert_eq!(project.history().all().len(), 2, "root plus one child");
    let child = project.checkpoint().clone();
    let root = project
        .history()
        .get(child.parent.as_deref().unwrap())
        .unwrap();
    assert!(root.parent.is_none() && root.ops.is_empty());
    assert_eq!(
        child.ops.len(),
        1,
        "the automatic checkpoint carries the stroke"
    );
    assert_eq!(child.ops, painted_ops);
    assert_eq!(child.zmap_blob, root.zmap_blob, "the fused ancestor's map");
    assert_eq!(current_row(&controller), Some(child.id.clone()));
    let session = controller.edit_session().expect("the session survives");
    assert_eq!((session.op_count(), session.stack_ops()), (0, painted_ops));
    assert!(!controller.save_enabled());

    // An opened project painted on its older, non-head row.
    let (path, chain) = saved_chain("auto_checkpoint_older", &[20]);
    let mut controller = reopen(&path, "auto_checkpoint_older_reopened");
    assert_eq!(current_row(&controller), Some(chain[1].clone()));
    let root_row = row_index(&controller, &chain[0]);
    controller.select_checkpoint_row(root_row);
    common::enter_editor(&mut controller);
    paint(&mut controller, 40);
    let painted_ops = ops(&controller);
    assert!(controller.save_enabled());
    assert!(controller.save_active_project(|_| None));

    let added = added_checkpoint(&path, &chain);
    assert_eq!(
        added.parent.as_deref(),
        Some(chain[0].as_str()),
        "not the head"
    );
    assert_eq!(added.ops, painted_ops);
    assert_eq!(added.zmap_blob, saved_zmap_blob(&path, &chain[0]));
    assert_eq!(current_row(&controller), Some(added.id));
    let session = controller.edit_session().expect("the session survives");
    assert_eq!((session.op_count(), session.stack_ops()), (0, painted_ops));
    assert!(!controller.save_enabled());
}

#[test]
fn a_fuse_records_the_current_row_as_its_parent() {
    let (path, chain) = saved_chain("fuse_parent", &[20]);
    let mut controller = reopen(&path, "fuse_parent_reopened");
    controller.set_align_algorithm("dummy-align");
    let root_row = row_index(&controller, &chain[0]);
    controller.select_checkpoint_row(root_row);
    assert!(controller.start_fuse());
    settle_all(&mut controller);
    assert_eq!(controller.held_checkpoints().len(), 1);
    assert!(controller.save_active_project(|_| None));

    let fused = added_checkpoint(&path, &chain);
    assert!(fused.ops.is_empty());
    assert_eq!(
        fused.parent.as_deref(),
        Some(chain[0].as_str()),
        "not the head"
    );
    let project = saved(&path);
    assert_eq!(
        project.history().get(&chain[1]).unwrap().parent.as_deref(),
        Some(chain[0].as_str())
    );
}

#[test]
fn save_is_enabled_only_with_something_to_write() {
    let mut controller = scratch_controller("save_enabled_rule");
    open_mantis64_tab(&mut controller, "save_enabled_rule_frames", 2);
    assert!(!controller.save_enabled(), "never fused");

    assert!(controller.start_fuse());
    settle_all(&mut controller);
    assert!(controller.save_enabled(), "the first fuse has finished");
    let path = save_to_proposed(&mut controller);
    assert!(!controller.save_enabled(), "nothing left to write");

    let mut opened = reopen(&path, "save_enabled_rule_reopened");
    assert!(!opened.save_enabled(), "an unmodified opened project");
    common::enter_editor(&mut opened);
    assert!(!opened.save_enabled(), "an open session with no stroke");
    paint(&mut opened, 20);
    assert!(opened.save_enabled(), "a modified live");
    assert!(opened.edit_session_mut().unwrap().undo().is_some());
    assert!(!opened.save_enabled(), "undo brought live back to zero ops");
}

#[test]
fn a_pending_delete_is_applied_by_the_project_save() {
    let (path, chain) = saved_chain("pending_delete", &[20, 40]);
    let b = &chain[2];
    let mut controller = reopen(&path, "pending_delete_reopened");
    assert_eq!(current_row(&controller), Some(b.clone()));
    assert!(!controller.save_enabled());

    assert!(!controller.queue_checkpoint_delete("no-such-checkpoint"));
    assert!(!controller.save_enabled(), "refusals change nothing");

    assert!(controller.queue_checkpoint_delete(b));
    assert!(!controller.queue_checkpoint_delete(b), "already queued");
    assert!(
        controller.save_enabled(),
        "a pending delete is something to write"
    );
    let before = fs::read(&path).unwrap();

    // A save that cannot write keeps the delete and leaves the file alone.
    let mut perms = fs::metadata(&path).unwrap().permissions();
    perms.set_readonly(true);
    fs::set_permissions(&path, perms.clone()).unwrap();
    assert!(!controller.save_active_project(|_| None));
    assert_eq!(fs::read(&path).unwrap(), before, "the file is untouched");
    assert!(controller.save_enabled(), "the delete is still queued");
    #[allow(clippy::permissions_set_readonly_false)]
    perms.set_readonly(false);
    fs::set_permissions(&path, perms).unwrap();

    // The current row's delete leaves it stored hidden and unlisted.
    assert!(controller.save_active_project(|_| None));
    assert_eq!(saved_ids(&path).len(), 3);
    let project = saved(&path);
    assert!(project.history().get(b).unwrap().hidden);
    assert!(project.history().visible().iter().all(|c| &c.id != b));
    assert_eq!(current_row(&controller), None);
    assert!(!controller.save_enabled());

    // The root is deletable; the last listed row is not.
    let (path, chain) = saved_chain("pending_delete_root", &[20, 40]);
    let mut controller = reopen(&path, "pending_delete_root_reopened");
    assert!(controller.queue_checkpoint_delete(&chain[0]));
    assert!(controller.queue_checkpoint_delete(&chain[1]));
    assert!(
        !controller.queue_checkpoint_delete(&chain[2]),
        "the last listed row stays"
    );
    assert!(controller.save_active_project(|_| None));
    assert_eq!(saved_ids(&path).len(), 3);
    let project = saved(&path);
    let visible: Vec<&str> = project
        .history()
        .visible()
        .iter()
        .map(|c| c.id.as_str())
        .collect();
    assert_eq!(visible, [chain[2].as_str()]);

    // A delete leaves the edit session open.
    let (path, chain) = saved_chain("pending_delete_session", &[20]);
    let mut controller = reopen(&path, "pending_delete_session_reopened");
    common::enter_editor(&mut controller);
    assert!(controller.queue_checkpoint_delete(&chain[1]));
    assert!(controller.save_active_project(|_| None));
    assert!(controller.edit_session().is_some());
    assert_eq!(current_row(&controller), None);
    // Live still stands on the deleted row: a stroke lands under it.
    paint(&mut controller, 50);
    assert!(controller.save_active_project(|_| None));
    assert_eq!(
        saved(&path).checkpoint().parent.as_deref(),
        Some(chain[1].as_str())
    );

    // A checkpoint an in-memory entry sits under is deletable; the save
    // writes the entry under it.
    let (path, chain) = saved_chain("pending_delete_entry", &[20, 40]);
    let mut controller = reopen(&path, "pending_delete_entry_reopened");
    common::enter_editor(&mut controller);
    paint(&mut controller, 30);
    assert!(controller.snapshot_live(0));
    assert!(controller.queue_checkpoint_delete(&chain[1]));
    assert!(controller.save_active_project(|_| None));
    assert_eq!(saved_ids(&path).len(), 4);
    assert!(saved(&path).history().get(&chain[1]).unwrap().hidden);

    // A fuse finishing on a pending-deleted row lands under it; the save
    // hides the row and keeps it.
    let (path, chain) = saved_chain("pending_delete_fuse", &[20]);
    let mut controller = reopen(&path, "pending_delete_fuse_reopened");
    controller.set_align_algorithm("dummy-align");
    assert!(controller.queue_checkpoint_delete(&chain[1]));
    assert!(controller.start_fuse());
    settle_all(&mut controller);
    assert!(controller.save_active_project(|_| None));
    let project = saved(&path);
    assert_eq!(project.history().all().len(), 3);
    assert!(
        project.history().get(&chain[1]).unwrap().hidden,
        "the delete applied and the row stays stored"
    );
    assert_eq!(
        project.checkpoint().parent.as_deref(),
        Some(chain[1].as_str())
    );
}

#[test]
fn edits_on_a_row_queued_for_delete_are_saved_under_it() {
    let (path, chain) = saved_chain("deleted_origin", &[20, 40]);
    let mut controller = reopen(&path, "deleted_origin_reopened");
    common::enter_editor(&mut controller);
    assert!(controller.queue_checkpoint_delete(&chain[2]));
    paint(&mut controller, 50);
    let painted_ops = ops(&controller);
    assert!(controller.save_active_project(|_| None));

    let project = saved(&path);
    assert!(
        project.history().get(&chain[2]).unwrap().hidden,
        "the origin is hidden and stays stored"
    );
    assert!(project.history().visible().iter().all(|c| c.id != chain[2]));
    assert_eq!(project.history().all().len(), 4);
    let added = project.checkpoint().clone();
    assert_eq!(added.parent.as_deref(), Some(chain[2].as_str()));
    assert_eq!(added.ops, painted_ops, "an op list over the hidden row");
    assert_eq!(added.zmap_blob, saved_zmap_blob(&path, &chain[0]));
    assert_eq!(current_row(&controller), Some(added.id));
    assert_eq!(controller.edit_session().unwrap().op_count(), 0);
}

#[test]
fn a_snapshot_during_a_fuse_holds_no_files() {
    let (path, chain) = saved_chain("snapshot_during_fuse", &[20]);
    let mut controller = reopen(&path, "snapshot_during_fuse_reopened");
    controller.set_align_algorithm("dummy-align");
    common::enter_editor(&mut controller);
    assert!(controller.queue_checkpoint_delete(&chain[1]));

    assert!(controller.start_fuse());
    paint(&mut controller, 40);
    assert!(controller.snapshot_live(0), "an op-bearing entry is taken");
    settle_all(&mut controller);

    let held = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("snapshot_during_fuse_reopened_scratch")
        .join("held");
    let tab_dirs: Vec<_> = fs::read_dir(&held)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(tab_dirs.len(), 1, "one tab holds files");
    assert_eq!(
        fs::read_dir(&tab_dirs[0]).unwrap().count(),
        1,
        "only the fuse owns a directory"
    );
}

#[test]
fn a_save_that_does_not_write_loses_nothing() {
    let mut controller = scratch_controller("save_loses_nothing");
    open_fused_tab(&mut controller, "save_loses_nothing_frames", 2);
    paint(&mut controller, 20);
    let painted_ops = ops(&controller);

    assert!(!controller.save_active_project(|_| None));
    assert_eq!(
        controller.checkpoint_count(),
        Some(1),
        "no automatic checkpoint"
    );
    assert_eq!(controller.edit_session().unwrap().op_count(), 1);
    assert!(controller.save_enabled());

    let missing = common::tree("save_loses_nothing_target")
        .join("gone")
        .join("p.ffp");
    assert!(!controller.save_active_project(|_| Some(missing.clone())));
    assert_eq!(
        controller.notifications().len(),
        1,
        "the failed save is recorded"
    );
    assert_eq!(
        controller.checkpoint_count(),
        Some(2),
        "the automatic checkpoint stays"
    );
    assert_eq!(current_row(&controller), Some("held:1".to_string()));
    let session = controller.edit_session().unwrap();
    assert_eq!((session.op_count(), session.stack_ops()), (0, painted_ops));
    assert!(controller.save_enabled());

    let path = save_to_proposed(&mut controller);
    assert_eq!(saved_ids(&path).len(), 2, "a retry writes the same history");
}

/// Editing from an older, non-head checkpoint renders through that
/// checkpoint's own registration: the head here was fused without alignment
/// or crop, the root with both.
#[test]
fn an_older_checkpoint_edits_through_its_own_registration() {
    let name = "older_registration";
    let mut controller = scratch_controller(name);
    let frames = open_fused_tab(&mut controller, name, 3);
    let path = save_to_proposed(&mut controller);
    let mut controller = reopen(&path, "older_registration_reopened");
    controller.set_align_algorithm("pyramidal-ecc");
    assert!(controller.start_fuse());
    settle_all(&mut controller);
    // The real aligner cannot register these frames, so its result waits on
    // the Keep/Discard question.
    assert!(controller.pending_divergence().is_some());
    controller.keep_fused().expect("the parked result is kept");
    assert!(controller.save_active_project(|_| None));

    let project = saved(&path);
    let head = project.checkpoint().clone();
    let root = head.parent.clone().expect("the second fuse is a child");
    let root_registration = project.fuse_state(&root).unwrap().registration;
    let head_registration = project.fuse_state(&head.id).unwrap().registration;
    assert_ne!(
        root_registration, head_registration,
        "the two checkpoints are registered apart"
    );

    controller.set_resident_tile_size_for_test(16);
    controller.set_pane_geometry(LEFT, RIGHT);
    controller.select_checkpoint_row(row_index(&controller, &root));
    controller.fit();
    common::enter_editor(&mut controller);
    assert_eq!(map_rect(&controller).width, MAP_WIDTH, "the root's own map");
    controller.select_frame(1);
    let view = controller.selected_frame_view().unwrap();
    assert_eq!(view.origin, root_registration.origin());

    let sealed = Sealed::read_with(&mut controller, &frames, root_registration);
    set_size(&mut controller, 6.0);
    drag(&mut controller, &[(10.0, 10.0), (30.0, 20.0)]);
    assert_eq!(ops(&controller).len(), 1, "the stroke is appended");
    sealed.assert_shown(&controller, "an older checkpoint's edit");

    // The head's registration would have drawn something else.
    let wrong = Sealed::read_with(&mut controller, &frames, head_registration);
    assert!(
        wrong.displayed(&controller)
            != wrong.expected(&ops(&controller), controller.edit_session().unwrap().info()),
        "the check can tell the two registrations apart"
    );
}

/// Fuses `name`'s frames twice, then selects the older held row in
/// Stacking: a fused row whose session is dropped and not reopened.
fn fused_twice_without_session(controller: &mut AppController, name: &str) {
    open_fused_tab(controller, name, 2);
    assert!(controller.start_fuse());
    settle_all(controller);
    assert!(controller.set_mode(ShellMode::Stacking));
    controller.select_checkpoint_row(row_index(controller, "held:0"));
    assert!(
        controller.edit_session().is_none(),
        "{name}: no session yet"
    );
}

/// How many times `events` holds an `EditorChanged`.
fn editor_changes(events: &Mutex<Vec<ShellEvent>>) -> usize {
    events
        .lock()
        .unwrap()
        .iter()
        .filter(|event| matches!(event, ShellEvent::EditorChanged))
        .count()
}

#[test]
fn entering_the_editor_opens_its_session_off_thread() {
    let name = "session_off_thread";
    let mut controller = scratch_controller(name);
    controller.set_resident_tile_size_for_test(16);
    fused_twice_without_session(&mut controller, name);
    let (_, zmap) = controller
        .materialize_active_tab_planes()
        .expect("a held fused row has planes");
    let events = record_events(&mut controller);

    // A plain fused row: the click switches, the settle installs.
    assert!(controller.set_mode(ShellMode::Editor));
    assert_eq!(controller.mode(), ShellMode::Editor);
    assert_eq!(take_mode_changes(&events), vec![ShellMode::Editor]);
    assert!(
        controller.edit_session().is_none(),
        "the session is not open until the settle"
    );
    common::settle_session(&mut controller);
    let session = controller.edit_session().expect("the settle installs it");
    assert_eq!(session.info(), stored_info(&zmap));
    assert!(session.stack_ops().is_empty());
    assert_eq!(session.op_count(), 0);
    let plain = displayed_whole(&mut controller);

    // Two op-bearing rows, the second built on the first, strokes either
    // side of a 16 px tile edge.
    paint(&mut controller, 14);
    assert!(controller.save_checkpoint());
    paint(&mut controller, 33);
    assert!(controller.save_checkpoint());
    let chained = controller.edit_session().unwrap().stack_ops();
    assert_eq!(chained.len(), 2);
    assert!(controller.set_mode(ShellMode::Stacking));
    controller.select_checkpoint_row(row_index(&controller, "held:0"));
    assert!(controller.edit_session().is_none());
    take_mode_changes(&events);

    controller.select_checkpoint_row(row_index(&controller, "held:3"));
    assert!(
        controller.edit_session().is_none(),
        "an op-bearing row opens off the selecting call too"
    );
    assert!(controller.set_mode(ShellMode::Editor));
    assert_eq!(take_mode_changes(&events), vec![ShellMode::Editor]);
    assert!(controller.edit_session().is_none());
    common::settle_session(&mut controller);
    let session = controller.edit_session().expect("the settle installs it");
    assert_eq!(session.stack_ops(), chained, "the chain is applied");
    assert_eq!(session.op_count(), 0, "the replay is rebased away");
    assert!(
        !controller.take_rendered_regions().is_empty(),
        "the replay filled the resident tiles"
    );
    common::settle_region_renders(&mut controller);
    assert!(
        displayed_whole(&mut controller) != plain,
        "the replay painted the chain's pixels"
    );
}

#[test]
fn a_session_lands_only_on_its_own_tab_and_generation() {
    // Closing the tab mid-open drops the result.
    let name = "session_closed_tab";
    let mut controller = scratch_controller(name);
    fused_twice_without_session(&mut controller, name);
    let events = record_events(&mut controller);
    assert!(controller.set_mode(ShellMode::Editor));
    controller.close_project(0);
    common::settle_session(&mut controller);
    assert!(controller.edit_session().is_none());
    assert_eq!(editor_changes(&events), 0, "nothing was installed");

    // Restoring another row mid-open drops the result; the replacement
    // installs.
    let name = "session_restored_row";
    let mut controller = scratch_controller(name);
    open_fused_tab(&mut controller, name, 2);
    paint(&mut controller, 20);
    let painted_ops = ops(&controller);
    assert!(controller.save_checkpoint());
    assert!(controller.set_mode(ShellMode::Stacking));
    controller.select_checkpoint_row(row_index(&controller, "held:0"));
    let events = record_events(&mut controller);
    assert!(controller.set_mode(ShellMode::Editor));
    controller.select_checkpoint_row(row_index(&controller, "held:1"));
    assert!(controller.edit_session().is_none());
    common::settle_session(&mut controller);
    assert_eq!(
        controller
            .edit_session()
            .expect("the replacement lands")
            .stack_ops(),
        painted_ops,
        "the row selected last owns the session"
    );
    assert_eq!(
        editor_changes(&events),
        1,
        "the overtaken result is dropped"
    );

    // A tab switch mid-open leaves the new tab without a session; the first
    // tab keeps its own.
    let name = "session_switched_tab";
    let mut controller = scratch_controller(name);
    fused_twice_without_session(&mut controller, name);
    open_mantis64_tab(&mut controller, &format!("{name}_unfused"), 2);
    controller.select_project(0);
    assert!(controller.set_mode(ShellMode::Editor));
    controller.select_project(1);
    common::settle_session(&mut controller);
    assert!(
        controller.edit_session().is_none(),
        "the newly active tab got nothing"
    );
    controller.select_project(0);
    assert!(
        controller.edit_session().is_some(),
        "the first tab kept its own"
    );
}

#[test]
fn a_failed_session_open_drops_back_to_stacking() {
    let name = "session_open_fails";
    let mut controller = scratch_controller(name);
    fused_twice_without_session(&mut controller, name);
    let (composite, _) = controller
        .materialize_active_tab_planes()
        .expect("a held fused row has planes");
    fs::OpenOptions::new()
        .write(true)
        .open(&composite)
        .unwrap()
        .set_len(0)
        .unwrap();
    let events = record_events(&mut controller);

    assert!(controller.set_mode(ShellMode::Editor));
    common::settle_session(&mut controller);
    assert_eq!(controller.mode(), ShellMode::Stacking);
    assert!(controller.edit_session().is_none());
    assert_eq!(
        take_mode_changes(&events),
        vec![ShellMode::Editor, ShellMode::Stacking]
    );
}

#[test]
fn a_save_settling_mid_open_restarts_the_session() {
    let name = "session_save_mid_open";
    let mut controller = scratch_controller(name);
    fused_twice_without_session(&mut controller, name);
    let events = record_events(&mut controller);
    assert!(controller.set_mode(ShellMode::Editor));
    save_to_proposed(&mut controller);

    common::settle_session(&mut controller);
    assert_eq!(controller.mode(), ShellMode::Editor);
    assert!(
        controller.edit_session().is_some(),
        "the restarted open reads the saved row"
    );
    assert_eq!(editor_changes(&events), 1, "the overtaken open is dropped");
}

/// The fuse row `id`'s shown value on the active tab.
fn active_fuse_value(controller: &AppController, id: &str) -> String {
    controller
        .settings_panel()
        .rows
        .into_iter()
        .find(|r| r.section == "fuse" && r.id == id)
        .unwrap_or_else(|| panic!("no fuse row {id}"))
        .value_text
}

/// The finish section's `auto-crop` toggle on the active tab.
fn active_crop_selected(controller: &AppController) -> String {
    controller
        .settings_panel()
        .rows
        .into_iter()
        .find(|r| r.section == "finish" && r.id == "auto-crop")
        .expect("the finish section has an auto-crop row")
        .selected
}

#[test]
fn duplicated_tab_keeps_crop_and_remembered_values() {
    use focusforge_core::params::ParamValue;

    let mut controller = common::controller_with_frames("duplicate_keeps_remembered", 2);
    controller.set_fuse_algorithm("weighted-average");
    controller.set_param_value("fuse", "weight-exponent", ParamValue::Float(4.0));
    controller.set_fuse_algorithm("depth-map");
    controller.set_param_value("fuse", "score-radius", ParamValue::Int(7));
    controller.set_param_value("finish", "auto-crop", ParamValue::Bool(false));
    assert!(controller.start_fuse());
    common::wait_for_settle(&mut controller, std::time::Duration::from_secs(120));

    assert_eq!(controller.checkpoint_count(), Some(1), "the run completed");
    assert!(controller.set_mode(ShellMode::Stacking));
    controller.remove_frame(0);
    assert!(controller.pending_frame_change().is_some());
    assert!(controller.new_project_instead());
    assert_eq!(controller.project_tabs().len(), 2);

    assert_eq!(
        active_crop_selected(&controller),
        "false",
        "the copy keeps the crop choice"
    );
    controller.toggle_section_more("fuse");
    assert_eq!(active_fuse_value(&controller, "score-radius"), "7");
    controller.set_fuse_algorithm("weighted-average");
    assert_eq!(
        active_fuse_value(&controller, "weight-exponent"),
        "4.0",
        "the copy carries the values remembered for other methods"
    );
    controller.set_param_value("fuse", "weight-exponent", ParamValue::Float(6.0));

    controller.select_project(0);
    controller.toggle_section_more("fuse");
    assert_eq!(active_fuse_value(&controller, "score-radius"), "7");
    controller.set_fuse_algorithm("weighted-average");
    assert_eq!(
        active_fuse_value(&controller, "weight-exponent"),
        "4.0",
        "editing the copy leaves the original's remembered values alone"
    );
}

// ---------------------------------------------------------------------
// The live view goes through the soft blend: the dithered index brush
// never paints what the canvas shows.
// ---------------------------------------------------------------------

/// The blend mode and opacity percentage of each scripted stroke, in
/// drawing order: every mode, every opacity below 100 %.
const SCRIPTED_LOOKS: [(BrushMode, u32); 6] = [
    (BrushMode::Lighten, 70),
    (BrushMode::Darken, 40),
    (BrushMode::Detail, 55),
    (BrushMode::Normal, 85),
    (BrushMode::Lighten, 25),
    (BrushMode::Detail, 60),
];

/// Picks the brush's mode and an opacity of `percent` through the brush
/// flyout's slider.
fn set_look(c: &mut AppController, mode: BrushMode, percent: u32) {
    c.set_brush_mode(mode);
    set_brush_through_flyout(c, "opacity", f64::from(percent));
}

/// The mode and opacity each op of `ops` carries.
fn looks(ops: &[Op]) -> Vec<(BrushMode, f32)> {
    ops.iter()
        .map(|Op::BrushStroke { mode, opacity, .. }| (*mode, *opacity))
        .collect()
}

/// The strokes the live-view tests paint: three softness classes, each a
/// press-and-release dab then a ticked drag from another frame, every
/// stroke in its own mode and opacity.
fn paint_scripted_strokes(c: &mut AppController) {
    set_size(c, 10.0);
    for (i, softness) in [0.0, 50.0, 100.0].into_iter().enumerate() {
        set_brush_through_flyout(c, "softness", softness);
        c.select_frame((i + 1) % 3);
        let x = 8.0 + 16.0 * i as f32;
        let (mode, percent) = SCRIPTED_LOOKS[2 * i];
        set_look(c, mode, percent);
        drag(c, &[(x, 10.0)]);
        let (mode, percent) = SCRIPTED_LOOKS[2 * i + 1];
        set_look(c, mode, percent);
        drag_ticked(
            c,
            &[
                (x - 4.0, 24.0),
                (x + 4.0, 32.0),
                (x - 3.0, 40.0),
                (x + 5.0, 52.0),
            ],
        );
    }
    assert_eq!(ops(c).len(), 6);
    let expected: Vec<(BrushMode, f32)> = SCRIPTED_LOOKS
        .iter()
        .map(|&(mode, percent)| (mode, percent as f32 / 100.0))
        .collect();
    assert_eq!(looks(&ops(c)), expected, "each stroke carries its own look");
}

/// Gives `c` the blend kernel on `device`, when there is one.
fn attach_blend_device(c: &mut AppController, device: Option<&SharedDevice>) {
    if let Some(shared) = device {
        c.attach_blender(Blender::new(shared.device(), shared.queue()));
    }
}

/// The head checkpoint exported as a TIFF under `name`, read back whole.
fn exported_render(c: &mut AppController, name: &str) -> Vec<u16> {
    c.checkpoint_export_requested();
    c.export_select_format("TIFF");
    let target = common::tree(&format!("{name}_export")).join("out.tif");
    c.export_confirmed(|_| Some(target.clone()));
    assert!(c.take_export_started(), "{name}: the export starts");
    let start = Instant::now();
    while !c.settle_export() {
        assert!(
            start.elapsed() < Duration::from_secs(60),
            "{name}: the export did not settle"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    read_plane(&target, map_rect(c))
}

/// Paints [`paint_scripted_strokes`] in an editor over three frames, equalized
/// or not, and checks the released live view against the saved render and the
/// export; then paints a stroke from the saved base checkpoint and checks
/// the same again.
fn live_view_matches_saved_render(prefix: &str, device: Option<&SharedDevice>) {
    for equalized in [false, true] {
        let name = format!("{prefix}{}", if equalized { "_equalized" } else { "" });
        let mut c = if equalized {
            open_equalized_editor(&name, 3)
        } else {
            open_editor(&name).0
        };
        attach_blend_device(&mut c, device);
        paint_scripted_strokes(&mut c);
        let shown = displayed_whole(&mut c);
        let path = save_to_proposed(&mut c);
        assert!(
            shown == saved_render(&path),
            "equalized {equalized}: the live view differs from the saved render"
        );
        assert!(
            shown == exported_render(&mut c, &name),
            "equalized {equalized}: the live view differs from the export"
        );

        common::open_session(&mut c);
        let base = checkpoint_keys(&c)[0].clone();
        select_checkpoint_source(&mut c, &base);
        set_size(&mut c, 12.0);
        set_brush_through_flyout(&mut c, "softness", 50.0);
        set_look(&mut c, BrushMode::Normal, 90);
        drag_ticked(
            &mut c,
            &[(10.0, 20.0), (40.0, 26.0), (14.0, 30.0), (44.0, 40.0)],
        );
        let shown = session_view(&c);
        assert!(
            common::save_and_settle(&mut c, |_| None),
            "a saved tab saves again"
        );
        assert!(
            shown == saved_render(&path),
            "equalized {equalized}: a checkpoint-source stroke differs from the saved render"
        );
        assert!(
            shown == exported_render(&mut c, &format!("{name}_checkpoint")),
            "equalized {equalized}: a checkpoint-source stroke differs from the export"
        );
    }
}

#[test]
fn live_view_after_release_equals_the_saved_render() {
    live_view_matches_saved_render("live_equals_saved", None);
}

#[cfg(feature = "gpu-tests")]
#[test]
fn live_stroke_on_the_device_matches_the_saved_render() {
    let Some(shared) = shared_device_or_skip() else {
        return;
    };
    live_view_matches_saved_render("live_equals_saved_device", Some(shared));
}

/// Rows above and below the map in the `mantis-512` editor's panes.
const MANTIS_512_BAND: f32 = 16.0;

/// A fused three-frame `mantis-512` tab in editor mode with 128 px resident
/// tiles. Both panes draw the whole map at exactly 100 % with a band above and
/// below, so image point `(x, y)` is screen point [`at_512`].
///
/// The fuse runs on `dummy-align`: the claim under test is real content across
/// tile edges, not registration, and the default aligner parks on this fixture.
fn open_mantis512_editor(name: &str) -> (AppController, PathBuf) {
    let mut c = scratch_controller(name);
    c.set_resident_tile_size_for_test(128);
    let root = common::open_fixture_tab(&mut c, name, "mantis-512", 3);
    fuse_to_one_checkpoint(&mut c, name);
    // The map's size is known once the editor opens, so the panes start at
    // the frame's size and are set again to the map's.
    let probe = PaneRect {
        x: 0.0,
        y: 0.0,
        width: 512.0,
        height: 512.0 + 2.0 * MANTIS_512_BAND,
        scale_factor: 1.0,
    };
    c.set_pane_geometry(probe, probe);
    assert!(c.set_mode(ShellMode::Editor));
    let map = map_rect(&c);
    let left = PaneRect {
        width: map.width as f32,
        height: map.height as f32 + 2.0 * MANTIS_512_BAND,
        ..probe
    };
    let right = PaneRect {
        x: map.width as f32 + 8.0,
        ..left
    };
    c.set_pane_geometry(left, right);
    let draw = c.plane_draw().expect("the fused tab draws");
    assert_eq!(draw.src, (0, 0, map.width, map.height));
    assert_eq!(
        draw.dst,
        (0.0, MANTIS_512_BAND, map.width as f32, map.height as f32),
        "the whole map at 100 %"
    );
    (c, root)
}

/// The screen point over the right pane of [`open_mantis512_editor`] whose
/// paint point is image `(x, y)`.
fn at_512(map: Rect, (x, y): (f32, f32)) -> (f32, f32) {
    (map.width as f32 + 8.0 + x + 0.5, MANTIS_512_BAND + y + 0.5)
}

/// One frame stroke of [`live_view_matches_saved_and_export`].
struct Mantis512Stroke {
    name: &'static str,
    mode: BrushMode,
    percent: u32,
    size: f32,
    path: Vec<(f32, f32)>,
}

/// On `mantis-512`, every ticked frame stroke shows the pre-stroke samples
/// under the path so far; after release the display, the saved render and the
/// export are the same samples. Strokes cross the 128 px tile edges, run past
/// the right and bottom edges, and, at size 300, cover regions of at least
/// `job::DEVICE_BLEND_MIN_SAMPLES` samples: that size is what sends an attached
/// device's tick down the device path (the size filter in `job::render_samples`).
fn live_view_matches_saved_and_export(prefix: &str, device: Option<&SharedDevice>) {
    let (mut c, root) = open_mantis512_editor(prefix);
    attach_blend_device(&mut c, device);
    let sealed = Sealed::read(&mut c, &root);
    let info = c.edit_session().unwrap().info();
    let map = sealed.map;
    let (w, h) = (map.width as f32, map.height as f32);
    let (cx, cy) = (w / 2.0, h / 2.0);

    let mut strokes: Vec<Mantis512Stroke> = [
        ("lighten", BrushMode::Lighten, 70),
        ("darken", BrushMode::Darken, 40),
        ("detail", BrushMode::Detail, 55),
        ("normal", BrushMode::Normal, 85),
    ]
    .into_iter()
    .enumerate()
    .map(|(i, (name, mode, percent))| {
        let y = 40.0 * i as f32;
        Mantis512Stroke {
            name,
            mode,
            percent,
            size: 24.0,
            path: along(
                &[
                    (60.0, 100.0 + y),
                    (200.0, 140.0 + y),
                    (330.0, 200.0 + y),
                    (420.0, 260.0 + y),
                    (300.0, 330.0 + y),
                ],
                40.0,
            ),
        }
    })
    .collect();
    strokes.push(Mantis512Stroke {
        name: "off the right and bottom edges",
        mode: BrushMode::Darken,
        percent: 60,
        size: 24.0,
        path: along(
            &[
                (w - 60.0, h / 3.0),
                (w + 30.0, h / 3.0 + 10.0),
                (w + 26.0, h + 30.0),
                (w - 90.0, h - 50.0),
            ],
            40.0,
        ),
    });
    for (name, mode, percent, dx) in [
        ("large normal", BrushMode::Normal, 85, 0.0),
        ("large detail", BrushMode::Detail, 60, 25.0),
    ] {
        strokes.push(Mantis512Stroke {
            name,
            mode,
            percent,
            size: 300.0,
            path: along(
                &[
                    (cx - 30.0 + dx, cy - 20.0),
                    (cx + 30.0 + dx, cy + 10.0),
                    (cx + 5.0 + dx, cy + 35.0),
                    (cx - 25.0 + dx, cy + 5.0),
                ],
                40.0,
            ),
        });
    }

    for (i, s) in strokes.iter().enumerate() {
        set_size(&mut c, s.size);
        set_brush_through_flyout(&mut c, "softness", 50.0);
        set_look(&mut c, s.mode, s.percent);
        let frame = ((i + 1) % 3) as u16;
        c.select_frame(usize::from(frame));
        let toolbar = c.brush_toolbar_view();
        let stroke = |path: Vec<Point>| Op::BrushStroke {
            source: StrokeSource::Frame(frame),
            path,
            radius: toolbar.size / 2.0,
            softness: toolbar.soft / 100.0,
            mode: s.mode,
            opacity: toolbar.opacity / 100.0,
        };

        let pre = sealed.expected(&ops(&c), info);
        c.take_rendered_regions();
        let mut largest = 0usize;
        press(&mut c, at_512(map, s.path[0]));
        for end in 1..s.path.len() {
            let (sx, sy) = at_512(map, s.path[end]);
            c.pointer_moved(sx, sy);
            c.flush_live_stroke();
            common::settle_region_renders(&mut c);
            for r in c.take_rendered_regions() {
                largest = largest.max(r.width as usize * r.height as usize * 3);
            }
            let mut expected = pre.clone();
            sealed.blend_over(&mut expected, &stroke(rounded(&s.path[..=end])), info);
            assert!(
                sealed.displayed(&c) == expected,
                "{} tick {end}: the path so far over the pre-stroke samples",
                s.name
            );
        }
        let (lx, ly) = at_512(map, s.path[s.path.len() - 1]);
        release(&mut c, (lx, ly));
        common::settle_region_renders(&mut c);
        sealed.assert_shown(&c, s.name);
        if s.size >= 300.0 {
            assert!(
                largest >= job::DEVICE_BLEND_MIN_SAMPLES,
                "{}: its largest tick region holds {largest} samples, under the device threshold",
                s.name
            );
        }
    }
    assert_eq!(ops(&c).len(), strokes.len(), "one op per stroke");

    let shown = displayed_whole(&mut c);
    let path = save_to_proposed(&mut c);
    assert!(
        shown == saved_render(&path),
        "the live view differs from the saved render"
    );
    assert!(
        shown == exported_render(&mut c, prefix),
        "the live view differs from the export"
    );
}

#[test]
fn live_view_matches_saved_and_export_on_mantis_512() {
    live_view_matches_saved_and_export("live_equals_saved_512", None);
}

#[cfg(feature = "gpu-tests")]
#[test]
fn live_stroke_on_the_device_matches_saved_and_export_on_mantis_512() {
    let Some(shared) = shared_device_or_skip() else {
        return;
    };
    live_view_matches_saved_and_export("live_equals_saved_512_device", Some(shared));
}

/// A frame stroke of size 300 across the middle of `mantis-512`, large
/// enough that its region blends on the attached device.
#[cfg(feature = "gpu-tests")]
fn large_stroke(c: &mut AppController, map: Rect, frame: usize, dx: f32) -> usize {
    let (cx, cy) = (map.width as f32 / 2.0, map.height as f32 / 2.0);
    set_size(c, 300.0);
    set_brush_through_flyout(c, "softness", 50.0);
    set_look(c, BrushMode::Normal, 85);
    c.select_frame(frame);
    let path = along(
        &[
            (cx - 30.0 + dx, cy - 20.0),
            (cx + 30.0 + dx, cy + 10.0),
            (cx + 5.0 + dx, cy + 35.0),
            (cx - 25.0 + dx, cy + 5.0),
        ],
        40.0,
    );
    c.take_rendered_regions();
    let mut largest = 0usize;
    press(c, at_512(map, path[0]));
    for &point in &path[1..] {
        let (sx, sy) = at_512(map, point);
        c.pointer_moved(sx, sy);
        c.flush_live_stroke();
        common::settle_region_renders(c);
        for r in c.take_rendered_regions() {
            largest = largest.max(r.width as usize * r.height as usize * 3);
        }
    }
    release(c, at_512(map, path[path.len() - 1]));
    common::settle_region_renders(c);
    largest
}

/// A second device-sized stroke whose every blend upload is refused: both
/// strokes stay listed and the project saves, and the displayed samples equal
/// the saved render, since the refused blend is redone on the host. Its own
/// child process, since the refusal is process-wide.
#[cfg(feature = "gpu-tests")]
#[test]
fn retouch_strokes_after_out_of_memory() {
    if common::ran_in_child("controller::retouch_strokes_after_out_of_memory") {
        return;
    }
    let Some(shared) = shared_device_or_skip() else {
        return;
    };
    let (mut c, _root) = open_mantis512_editor("retouch_strokes_after_oom");
    attach_blend_device(&mut c, Some(shared));
    let map = map_rect(&c);
    let first = large_stroke(&mut c, map, 1, 0.0);
    assert!(
        first >= job::DEVICE_BLEND_MIN_SAMPLES,
        "the first stroke blends on the device"
    );

    focusforge_gpu::harness::refuse_uploads(Some(0));
    let second = large_stroke(&mut c, map, 2, 25.0);
    focusforge_gpu::harness::refuse_uploads(None);
    assert!(
        second >= job::DEVICE_BLEND_MIN_SAMPLES,
        "the refused stroke blends on the device"
    );

    let listed = ops(&c).len();
    let shown = displayed_whole(&mut c);
    let path = save_to_proposed(&mut c);
    let differs = shown != saved_render(&path);
    c.poll_rig();
    c.poll_rig();
    let notices = memory_notices(&c);
    println!(
        "outcome: gui-retouch-refused-upload listed={listed} saved=yes displayed-differs-from-saved={differs} memory-notices={notices}"
    );
    assert_eq!((listed, differs, notices), (2, false, 1));
}

/// How many notifications carry the graphics-memory notice for the editor.
#[cfg(feature = "gpu-tests")]
fn memory_notices(c: &AppController) -> usize {
    c.notifications()
        .iter()
        .filter(|n| n.message == Text::new(TextKey::GraphicsOutOfMemory))
        .count()
}

/// One refused display render per episode raises one Warning, and a refusal
/// after a successful render raises another. Its own child process, since the
/// refusal is process-wide.
#[cfg(feature = "gpu-tests")]
#[test]
fn memory_notice_once_per_refusal() {
    use focusforge_gpu::display::{DisplayRenderer, DisplayTexture};

    if common::ran_in_child("controller::memory_notice_once_per_refusal") {
        return;
    }
    let Some(shared) = shared_device_or_skip() else {
        return;
    };
    let mut c = AppController::new();
    let mut renderer = DisplayRenderer::new(shared.device());
    let target = DisplayTexture::new(shared.device(), 64, 48);
    let src: Vec<u16> = (0..64 * 48 * 3).map(|i| (i * 37 % 60_000) as u16).collect();
    let mut render = || renderer.render(shared.device(), shared.queue(), &target, &src, 3, 0);

    focusforge_gpu::harness::refuse_uploads(Some(0));
    assert!(render().is_err(), "the first render is refused");
    c.poll_rig();
    let first = memory_notices(&c);
    assert!(render().is_err(), "the second render is refused");
    c.poll_rig();
    let second = memory_notices(&c);
    focusforge_gpu::harness::refuse_uploads(None);
    render().expect("a render succeeds once uploads are accepted");
    focusforge_gpu::harness::refuse_uploads(Some(0));
    assert!(render().is_err(), "a render after the success is refused");
    c.poll_rig();
    let third = memory_notices(&c);
    focusforge_gpu::harness::refuse_uploads(None);

    println!("outcome: gui-memory-notice first={first} second={second} third={third}");
    assert_eq!((first, second, third), (1, 1, 2));
    let notice = &c.notifications()[0];
    assert_eq!(notice.kind, focusforge_gui::notifications::Kind::Warning);
    assert_eq!(notice.title, Text::new(TextKey::PreviewNotUpdated));
}

#[cfg(feature = "gpu-tests")]
use slint::wgpu_30::wgpu;

/// A device of its own on the shared adapter, so a test can lose it without
/// taking the shared one with it, with its limits as `adjust` leaves them.
#[cfg(feature = "gpu-tests")]
fn spare_device(
    shared: &SharedDevice,
    adjust: impl FnOnce(&mut wgpu::Limits),
) -> (wgpu::Device, wgpu::Queue) {
    let mut limits = focusforge_gpu::limits::device_limits(&shared.adapter().limits());
    adjust(&mut limits);
    let waker = std::task::Waker::noop();
    let mut context = std::task::Context::from_waker(waker);
    let mut request = std::pin::pin!(shared.adapter().request_device(&wgpu::DeviceDescriptor {
        label: Some("spare device"),
        required_features: focusforge_gpu::limits::REQUIRED_FEATURES,
        required_limits: limits,
        experimental_features: wgpu::ExperimentalFeatures::disabled(),
        memory_hints: wgpu::MemoryHints::default(),
        trace: wgpu::Trace::default(),
    }));
    loop {
        if let std::task::Poll::Ready(device) = request.as_mut().poll(&mut context) {
            return device.expect("the adapter serves a second device");
        }
        std::thread::yield_now();
    }
}

/// A device destroyed between two ticks of a stroke with a blender attached:
/// the later ticks still land through the worker's wake, and the released view
/// is the saved render. A region of fewer than `job::DEVICE_BLEND_MIN_SAMPLES`
/// samples, every region of this image, blends on the CPU either way.
#[cfg(feature = "gpu-tests")]
#[test]
fn live_tick_on_a_lost_device_lands_on_the_next_wake() {
    let Some(shared) = shared_device_or_skip() else {
        return;
    };
    let (mut c, _root) = open_editor("live_tick_on_a_lost_device");
    let events = record_events(&mut c);
    let (device, queue) = spare_device(shared, |_| {});
    c.attach_blender(Blender::new(&device, &queue));
    set_size(&mut c, 12.0);
    c.select_frame(1);
    let trace = [(8.0, 20.0), (24.0, 26.0), (40.0, 40.0), (14.0, 44.0)];
    press(&mut c, at(trace[0].0, trace[0].1));
    tick_to(&mut c, trace[1]);
    assert!(
        c.settle_live_tick(AMPLE_BOUND),
        "the first tick is installed"
    );
    c.take_rendered_regions();

    device.destroy();
    for (at_tick, &to) in trace[2..].iter().enumerate() {
        tick_to(&mut c, to);
        wait_for_region_render_ready(&events, at_tick + 2);
        common::settle_region_renders(&mut c);
        assert_eq!(
            c.take_rendered_regions().len(),
            1,
            "the tick landed on a lost device"
        );
    }
    let last = trace[trace.len() - 1];
    release(&mut c, at(last.0, last.1));
    common::settle_region_renders(&mut c);
    let shown = displayed_whole(&mut c);
    let path = save_to_proposed(&mut c);
    assert!(
        shown == saved_render(&path),
        "the view differs from the save"
    );
}

/// Three large overlapping strokes on mantis-512, then an undo and a redo of
/// the second through its retained image and of the third, kept without one,
/// through the render from the base, which blends regions past
/// `job::DEVICE_BLEND_MIN_SAMPLES`. Returns the whole view after each stroke,
/// undo and redo, and the readbacks the fallback made.
#[cfg(feature = "gpu-tests")]
fn undo_redo_views(name: &str, blender: Option<Blender>) -> (Vec<Vec<u16>>, u64) {
    let (mut c, _root) = open_mantis512_editor(name);
    if let Some(blender) = blender {
        c.attach_blender(blender);
    }
    let map = map_rect(&c);
    let mut views = Vec::new();
    let mut step = |c: &mut AppController, undo: Option<bool>| {
        match undo {
            Some(true) => c.undo(),
            Some(false) => c.redo(),
            None => {}
        }
        common::settle_region_renders(c);
        views.push(displayed_whole(c));
    };
    set_size(&mut c, 300.0);
    for (frame, path) in [
        (1, [(150.0, 200.0), (300.0, 260.0)]),
        (2, [(200.0, 300.0), (330.0, 220.0)]),
        (0, [(180.0, 240.0), (340.0, 300.0)]),
    ] {
        if frame == 0 {
            c.edit_session_mut().unwrap().set_retained_budget(0);
        }
        c.select_frame(frame);
        let screen: Vec<(f32, f32)> = along(&path, 20.0)
            .into_iter()
            .map(|point| at_512(map, point))
            .collect();
        drag_screen(&mut c, &screen);
        step(&mut c, None);
        if frame == 2 {
            step(&mut c, Some(true));
            step(&mut c, Some(false));
        }
    }
    let before = focusforge_gpu::transfer::readback_count();
    step(&mut c, Some(true));
    step(&mut c, Some(false));
    (views, focusforge_gpu::transfer::readback_count() - before)
}

#[cfg(feature = "gpu-tests")]
#[test]
fn undo_and_redo_on_the_device() {
    let Some(shared) = shared_device_or_skip() else {
        return;
    };
    let (cpu, _) = undo_redo_views("undo_redo_cpu", None);
    let (device, readbacks) = undo_redo_views(
        "undo_redo_device",
        Some(Blender::new(shared.device(), shared.queue())),
    );
    assert!(readbacks > 0, "the fallback blended on the device");
    // A device whose storage bindings hold 64 KiB refuses every large blend,
    // and each lands through the CPU.
    let (spare, queue) = spare_device(shared, |limits| {
        limits.max_storage_buffer_binding_size = 1 << 16;
    });
    let (refused, readbacks) =
        undo_redo_views("undo_redo_refused", Some(Blender::new(&spare, &queue)));
    assert_eq!(readbacks, 0, "the device refused the fallback's blends");
    for (at, ((cpu, device), refused)) in cpu.iter().zip(&device).zip(&refused).enumerate() {
        assert!(cpu == device, "step {at}: the device's samples differ");
        assert!(
            cpu == refused,
            "step {at}: the refused blends' samples differ"
        );
    }
    assert_eq!((cpu.len(), device.len(), refused.len()), (7, 7, 7));
}

/// One undo of [`fallback_undo_runs`]: the strokes its render from the base
/// blends, the region jobs it ran, the readbacks they made, the readback wait
/// and the wall time from the undo until its jobs are installed.
#[cfg(feature = "gpu-tests")]
struct FallbackUndo {
    strokes: usize,
    jobs: usize,
    readbacks: u64,
    wait: Duration,
    wall: Duration,
}

/// Overlapping size-300 strokes on mantis-512 under a zero retained budget,
/// so every undo renders its region from the base. Once 1, 5 and 20 strokes
/// lie under one more, that last stroke is undone and redone five times; each
/// undo's job blends every stroke under it, each over a region past
/// `job::DEVICE_BLEND_MIN_SAMPLES`. Returns the whole view after each undo and
/// its figures.
#[cfg(feature = "gpu-tests")]
fn fallback_undo_runs(name: &str, blender: Option<Blender>) -> (Vec<Vec<u16>>, Vec<FallbackUndo>) {
    let (mut c, _root) = open_mantis512_editor(name);
    if let Some(blender) = blender {
        c.attach_blender(blender);
    }
    c.edit_session_mut().unwrap().set_retained_budget(0);
    let map = map_rect(&c);
    set_size(&mut c, 300.0);
    let wait_ns = || READBACK_WAIT_NS.load(std::sync::atomic::Ordering::Relaxed);
    let (mut views, mut figures) = (Vec::new(), Vec::new());
    let mut painted = 0usize;
    for strokes in [1, 5, 20] {
        while painted <= strokes {
            let i = painted as f32;
            c.select_frame((painted + 1) % 3);
            let path = [
                (150.0 + 4.0 * i, 200.0 + 3.0 * i),
                (330.0 - 3.0 * i, 300.0 - 4.0 * i),
            ];
            let screen: Vec<(f32, f32)> = along(&path, 20.0)
                .into_iter()
                .map(|point| at_512(map, point))
                .collect();
            drag_screen(&mut c, &screen);
            painted += 1;
        }
        for _ in 0..5 {
            c.take_rendered_regions();
            let (readbacks, wait) = (focusforge_gpu::transfer::readback_count(), wait_ns());
            let start = Instant::now();
            c.undo();
            common::settle_region_renders(&mut c);
            let wall = start.elapsed();
            figures.push(FallbackUndo {
                strokes,
                jobs: c.take_rendered_regions().len(),
                readbacks: focusforge_gpu::transfer::readback_count() - readbacks,
                wait: Duration::from_nanos(wait_ns() - wait),
                wall,
            });
            views.push(displayed_whole(&mut c));
            c.redo();
            common::settle_region_renders(&mut c);
        }
    }
    (views, figures)
}

/// Sums the time spent inside `gpu_readback_wait` measurement spans, on any
/// thread, into [`READBACK_WAIT_NS`].
#[cfg(feature = "gpu-tests")]
struct ReadbackWaitClock;

#[cfg(feature = "gpu-tests")]
static READBACK_WAIT_NS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[cfg(feature = "gpu-tests")]
thread_local! {
    static READBACK_WAIT_SINCE: std::cell::Cell<Option<Instant>> =
        const { std::cell::Cell::new(None) };
}

/// The span id of a readback wait; every other span shares id 1.
#[cfg(feature = "gpu-tests")]
const READBACK_WAIT_SPAN: u64 = 2;

#[cfg(feature = "gpu-tests")]
impl tracing::Subscriber for ReadbackWaitClock {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, attributes: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        struct Kind(bool);
        impl tracing::field::Visit for Kind {
            fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
                self.0 |= field.name() == "kind" && value == "gpu_readback_wait";
            }
            fn record_debug(&mut self, _: &tracing::field::Field, _: &dyn std::fmt::Debug) {}
        }
        let mut kind = Kind(false);
        attributes.record(&mut kind);
        tracing::span::Id::from_u64(if kind.0 { READBACK_WAIT_SPAN } else { 1 })
    }

    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}

    fn event(&self, _: &tracing::Event<'_>) {}

    fn enter(&self, id: &tracing::span::Id) {
        if id.into_u64() == READBACK_WAIT_SPAN {
            READBACK_WAIT_SINCE.set(Some(Instant::now()));
        }
    }

    fn exit(&self, id: &tracing::span::Id) {
        if let (READBACK_WAIT_SPAN, Some(since)) = (id.into_u64(), READBACK_WAIT_SINCE.take()) {
            let nanos = u64::try_from(since.elapsed().as_nanos()).unwrap_or(u64::MAX);
            READBACK_WAIT_NS.fetch_add(nanos, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

/// The median and the spread (largest less smallest) of `values`.
#[cfg(feature = "gpu-tests")]
fn median_and_spread(mut values: Vec<Duration>) -> (Duration, Duration) {
    values.sort();
    (
        values[values.len() / 2],
        values[values.len() - 1] - values[0],
    )
}

/// On a Linux workstation in a release build, for 1, 5 and 20 strokes, the
/// readback wait is 0.14–0.21, 0.66–0.86 and 2.2–3.2 ms of undos of 5.1, 30.5
/// and 86.1 ms, which take as long with no blender.
#[cfg(feature = "gpu-tests")]
#[test]
#[ignore = "measurement: readbacks per job, readback wait and undo wall time of fallback undos over 1, 5 and 20 strokes"]
fn fallback_undo_readbacks_on_the_device() {
    let Some(shared) = shared_device_or_skip() else {
        return;
    };
    tracing::subscriber::set_global_default(ReadbackWaitClock)
        .expect("no subscriber is installed in this process yet");
    focusforge_core::timing::enable_trace_accounting();
    let (cpu, cpu_figures) = fallback_undo_runs("fallback_undo_cpu", None);
    let (device, figures) = fallback_undo_runs(
        "fallback_undo_device",
        Some(Blender::new(shared.device(), shared.queue())),
    );
    for strokes in [1, 5, 20] {
        let undos: Vec<&FallbackUndo> = figures.iter().filter(|f| f.strokes == strokes).collect();
        let (wall, wall_spread) = median_and_spread(undos.iter().map(|f| f.wall).collect());
        let (wait, wait_spread) = median_and_spread(undos.iter().map(|f| f.wait).collect());
        let (cpu_wall, _) = median_and_spread(
            cpu_figures
                .iter()
                .filter(|f| f.strokes == strokes)
                .map(|f| f.wall)
                .collect(),
        );
        println!(
            "{strokes} strokes: readbacks/jobs {:?}; readback wait median {wait:?} spread \
             {wait_spread:?}; undo wall median {wall:?} spread {wall_spread:?}; \
             no-blender undo wall median {cpu_wall:?}",
            undos
                .iter()
                .map(|f| (f.readbacks, f.jobs))
                .collect::<Vec<_>>(),
        );
    }
    assert_eq!((cpu.len(), device.len()), (15, 15));
    for (at, (cpu, device)) in cpu.iter().zip(&device).enumerate() {
        assert!(cpu == device, "undo {at}: the device's samples differ");
    }
    for f in &figures {
        assert!(f.jobs > 0, "{} strokes: the undo ran a job", f.strokes);
        assert_eq!(
            f.readbacks,
            (f.strokes * f.jobs) as u64,
            "{} strokes: one readback per blended stroke",
            f.strokes
        );
    }
}

/// Large strokes on mantis-512 with `device`, when given, blending and
/// destroyed after the first: a stroke, an undo through the render from the
/// base and a later stroke, each over regions past
/// `job::DEVICE_BLEND_MIN_SAMPLES`. Returns the whole view after each step.
#[cfg(feature = "gpu-tests")]
fn lost_device_views(name: &str, device: Option<(&wgpu::Device, &wgpu::Queue)>) -> Vec<Vec<u16>> {
    let (mut c, _root) = open_mantis512_editor(name);
    if let Some((device, queue)) = device {
        c.attach_blender(Blender::new(device, queue));
    }
    let map = map_rect(&c);
    let stroke = |c: &mut AppController, frame: usize, path: [(f32, f32); 2]| {
        c.select_frame(frame);
        let screen: Vec<(f32, f32)> = along(&path, 20.0)
            .into_iter()
            .map(|point| at_512(map, point))
            .collect();
        drag_screen(c, &screen);
        common::settle_region_renders(c);
        displayed_whole(c)
    };
    set_size(&mut c, 300.0);
    let before = focusforge_gpu::transfer::readback_count();
    // The first stroke's region is the largest, so the blends after the loss
    // reuse the buffers it left on the device and reach the readback.
    let mut views = vec![stroke(&mut c, 1, [(150.0, 200.0), (330.0, 300.0)])];
    if let Some((device, _)) = device {
        assert!(
            focusforge_gpu::transfer::readback_count() > before,
            "the first stroke blended on the device"
        );
        device.destroy();
    }
    views.push(stroke(&mut c, 2, [(200.0, 300.0), (330.0, 220.0)]));
    assert!(retained_bytes(&c) > 0, "the stroke's job did not fail");
    // A stroke installed under a zero budget keeps no image, so its undo
    // renders from the base.
    c.edit_session_mut().unwrap().set_retained_budget(0);
    views.push(stroke(&mut c, 0, [(180.0, 240.0), (340.0, 300.0)]));
    c.undo();
    common::settle_region_renders(&mut c);
    views.push(displayed_whole(&mut c));
    c.edit_session_mut().unwrap().set_retained_budget(u64::MAX);
    views.push(stroke(&mut c, 1, [(160.0, 320.0), (320.0, 180.0)]));
    assert!(retained_bytes(&c) > 0, "no job failed");
    views
}

#[cfg(feature = "gpu-tests")]
#[test]
fn blend_past_the_device_threshold_on_a_lost_device_gives_the_cpu_samples() {
    let Some(shared) = shared_device_or_skip() else {
        return;
    };
    let cpu = lost_device_views("lost_device_cpu", None);
    let (device, queue) = spare_device(shared, |_| {});
    let lost = lost_device_views("lost_device_blend", Some((&device, &queue)));
    assert_eq!((cpu.len(), lost.len()), (5, 5));
    for (at, (cpu, lost)) in cpu.iter().zip(&lost).enumerate() {
        assert!(cpu == lost, "step {at}: the lost device's samples differ");
    }
}

#[cfg(feature = "gpu-tests")]
#[test]
fn live_stroke_on_the_device_matches_the_host_blend() {
    let Some(shared) = shared_device_or_skip() else {
        return;
    };
    for equalized in [false, true] {
        let shown = |device: Option<&SharedDevice>, name: &str| {
            let mut c = if equalized {
                open_equalized_editor(name, 3)
            } else {
                open_editor(name).0
            };
            attach_blend_device(&mut c, device);
            paint_scripted_strokes(&mut c);
            displayed_whole(&mut c)
        };
        let on_device = shown(
            Some(shared),
            &format!("live_host_vs_device_{equalized}_gpu"),
        );
        let on_host = shown(None, &format!("live_host_vs_device_{equalized}_cpu"));
        assert!(
            on_device == on_host,
            "equalized {equalized}: the device blend differs from the host blend sample for sample"
        );
    }
}

#[test]
fn live_soft_edge_is_a_blend_not_a_dither() {
    let (mut c, root) = open_editor("live_soft_edge");
    let sealed = Sealed::read(&mut c, &root);
    let info = c.edit_session().unwrap().info();
    set_size(&mut c, 20.0);
    set_brush_through_flyout(&mut c, "softness", 80.0);
    c.select_frame(1);
    let radius = c.brush_toolbar_view().size / 2.0;
    let softness = c.brush_toolbar_view().soft / 100.0;
    let stroke = Op::frame_stroke(1, rounded(&[(20.0, 30.0), (36.0, 30.0)]), radius, softness);
    let source = sealed.frame_view(1);

    let check = |c: &AppController, case: &str| {
        let shown = sealed.displayed(c);
        let mut between = 0;
        for y in 0..sealed.map.height {
            for x in 0..sealed.map.width {
                let alpha = blend::alpha(&stroke, info, x, y).unwrap();
                for k in 0..3 {
                    let i = ((y * sealed.map.width + x) * 3) as usize + k;
                    let (base, src) = (sealed.composite[i], source[i]);
                    assert_eq!(
                        shown[i],
                        blend::blend_sample(base, src, alpha),
                        "{case}: sample {k} of ({x}, {y}) at alpha {alpha}"
                    );
                    if alpha > 0
                        && alpha < 65536
                        && shown[i] > base.min(src)
                        && shown[i] < base.max(src)
                    {
                        between += 1;
                    }
                }
            }
        }
        assert!(
            between > 0,
            "{case}: the soft ring holds intermediate values"
        );
    };

    press(&mut c, at(20.0, 30.0));
    let (sx, sy) = at(36.0, 30.0);
    c.pointer_moved(sx, sy);
    c.flush_live_stroke();
    common::settle_region_renders(&mut c);
    check(&c, "during the drag");
    release(&mut c, at(36.0, 30.0));
    common::settle_region_renders(&mut c);
    assert_eq!(ops(&c), vec![stroke.clone()]);
    check(&c, "after release");
}

/// The mode and opacity percentage each live-tick pass paints in.
const LIVE_TICK_LOOKS: [(BrushMode, u32); 4] = [
    (BrushMode::Normal, 100),
    (BrushMode::Lighten, 90),
    (BrushMode::Darken, 80),
    (BrushMode::Detail, 70),
];

#[test]
fn live_tick_reblends_only_its_segment_footprint() {
    for (i, (mode, percent)) in LIVE_TICK_LOOKS.into_iter().enumerate() {
        live_tick_reblends_only_its_footprint(&format!("live_tick_{i}"), None, mode, percent);
    }
}

#[cfg(feature = "gpu-tests")]
#[test]
fn live_tick_on_the_device_reblends_only_its_segment_footprint() {
    let Some(shared) = shared_device_or_skip() else {
        return;
    };
    for (i, (mode, percent)) in LIVE_TICK_LOOKS.into_iter().enumerate() {
        let name = format!("live_tick_device_{i}");
        live_tick_reblends_only_its_footprint(&name, Some(shared), mode, percent);
    }
}

/// Drags a path in `mode` that leaves its first cell, doubles back over
/// earlier segments and touches every image edge, a tick at a time: each tick
/// renders one region, the newest segment's footprint, and shows the whole
/// path so far over the pre-stroke samples. The release then renders nothing
/// and stores that path.
fn live_tick_reblends_only_its_footprint(
    name: &str,
    device: Option<&SharedDevice>,
    mode: BrushMode,
    percent: u32,
) {
    let (mut c, root) = open_editor(name);
    attach_blend_device(&mut c, device);
    let sealed = Sealed::read(&mut c, &root);
    let info = c.edit_session().unwrap().info();
    set_size(&mut c, 8.0);
    set_brush_through_flyout(&mut c, "softness", 50.0);
    set_look(&mut c, mode, percent);
    c.select_frame(2);
    let radius = c.brush_toolbar_view().size / 2.0;
    let softness = c.brush_toolbar_view().soft / 100.0;
    let opacity = c.brush_toolbar_view().opacity / 100.0;
    let stroke = |path: Vec<Point>| Op::BrushStroke {
        source: StrokeSource::Frame(2),
        path,
        radius,
        softness,
        mode,
        opacity,
    };

    // Long segments that cross the 16 px cells and come back over the first
    // ones, so alpha would compound were each segment blended on its own and
    // later ticks reach early segments past ones that do not.
    let trace = [
        (6.0, 6.0),
        (10.0, 10.0),
        (50.0, 10.0),
        (52.0, 40.0),
        (60.0, 62.0),
        (30.0, 61.0),
        (8.0, 56.0),
        (3.0, 30.0),
        (2.0, 2.0),
        (8.0, 8.0),
    ];
    let pre = sealed.composite.clone();
    press(&mut c, at(trace[0].0, trace[0].1));
    for end in 1..trace.len() {
        let (sx, sy) = at(trace[end].0, trace[end].1);
        c.pointer_moved(sx, sy);
        c.flush_live_stroke();
        common::settle_region_renders(&mut c);
        let segment = stroke(rounded(&trace[end - 1..=end]));
        assert_eq!(
            c.take_rendered_regions(),
            footprint(&segment, info)
                .unwrap()
                .into_iter()
                .collect::<Vec<_>>(),
            "{mode:?} tick {end}: one region, the new segment's footprint"
        );
        let mut expected = pre.clone();
        sealed.blend_over(&mut expected, &stroke(rounded(&trace[..=end])), info);
        assert!(
            sealed.displayed(&c) == expected,
            "{mode:?} tick {end}: the path so far over the pre-stroke samples"
        );
    }
    let last = trace[trace.len() - 1];
    release(&mut c, at(last.0, last.1));
    common::settle_region_renders(&mut c);
    assert!(
        c.take_rendered_regions().is_empty(),
        "{mode:?}: the release renders no region"
    );
    assert!(
        snapshot_is_empty(&c),
        "{mode:?}: the release drops the snapshot"
    );
    assert_eq!(
        ops(&c),
        vec![stroke(rounded(&trace))],
        "{mode:?}: the stored path is the rounded trace"
    );
    sealed.assert_shown(&c, "after release");
}

/// Integer image points along `waypoints`, about `step` px apart.
fn along(waypoints: &[(f32, f32)], step: f32) -> Vec<(f32, f32)> {
    let mut out = vec![waypoints[0]];
    for pair in waypoints.windows(2) {
        let ((x0, y0), (x1, y1)) = (pair[0], pair[1]);
        let n = ((x1 - x0).hypot(y1 - y0) / step).ceil().max(1.0);
        for i in 1..=n as usize {
            let t = i as f32 / n;
            out.push(((x0 + (x1 - x0) * t).round(), (y0 + (y1 - y0) * t).round()));
        }
    }
    out
}

/// A frame-2 stroke of the editor's current brush over `path`.
fn brush_over(c: &AppController, mode: BrushMode, path: Vec<Point>) -> Op {
    let toolbar = c.brush_toolbar_view();
    Op::BrushStroke {
        source: StrokeSource::Frame(2),
        path,
        radius: toolbar.size / 2.0,
        softness: toolbar.soft / 100.0,
        mode,
        opacity: toolbar.opacity / 100.0,
    }
}

/// Drags `trace` with a flush after every `moves` motion events and a settle
/// after every `flushes` flushes. After each settle the image equals `prior`
/// with the whole rounded trace so far blended over it by `blend::apply`. The
/// stroke is released, checked once more and undone. Returns whether the
/// stroke changed any pixel.
fn drag_and_compare_whole_path(
    c: &mut AppController,
    sealed: &Sealed,
    prior: &[Op],
    mode: BrushMode,
    trace: &[(f32, f32)],
    (moves, flushes): (usize, usize),
    case: &str,
) -> bool {
    let info = c.edit_session().unwrap().info();
    let before = sealed.expected(prior, info);
    let check = |c: &AppController, end: usize| {
        let mut expected = before.clone();
        sealed.blend_over(
            &mut expected,
            &brush_over(c, mode, rounded(&trace[..=end])),
            info,
        );
        assert!(
            sealed.displayed(c) == expected,
            "{case}: the path up to point {end} over the pre-stroke samples"
        );
    };
    press(c, at(trace[0].0, trace[0].1));
    let mut flushed = 0;
    for (i, &(x, y)) in trace.iter().enumerate().skip(1) {
        let (sx, sy) = at(x, y);
        c.pointer_moved(sx, sy);
        let last = i == trace.len() - 1;
        if i % moves == 0 || last {
            c.flush_live_stroke();
            flushed += 1;
            if flushed % flushes == 0 || last {
                common::settle_region_renders(c);
                check(c, i);
            }
        }
    }
    let last = trace[trace.len() - 1];
    release(c, at(last.0, last.1));
    common::settle_region_renders(c);
    check(c, trace.len() - 1);
    let changed = sealed.displayed(c) != before;
    c.undo();
    common::settle_region_renders(c);
    assert!(sealed.displayed(c) == before, "{case}: undo");
    changed
}

#[test]
fn live_running_buffer_equals_whole_path() {
    let sweep = along(
        &[
            (1.0, 1.0),
            (62.0, 1.0),
            (62.0, 62.0),
            (1.0, 62.0),
            (1.0, 1.0),
        ],
        9.0,
    );
    let scrub = along(
        &[
            (3.0, 24.0),
            (60.0, 24.0),
            (3.0, 24.0),
            (60.0, 24.0),
            (3.0, 24.0),
            (60.0, 24.0),
        ],
        9.0,
    );
    let crossing = along(
        &[
            (6.0, 6.0),
            (58.0, 58.0),
            (58.0, 6.0),
            (6.0, 58.0),
            (6.0, 6.0),
            (58.0, 32.0),
            (6.0, 32.0),
        ],
        9.0,
    );
    for (i, (mode, percent)) in LIVE_TICK_LOOKS.into_iter().enumerate() {
        let (mut c, root) = open_editor(&format!("live_running_buffer_{i}"));
        let sealed = Sealed::read(&mut c, &root);
        set_size(&mut c, 8.0);
        set_brush_through_flyout(&mut c, "softness", 50.0);
        set_look(&mut c, mode, percent);
        c.select_frame(2);
        let mut changed = false;
        for (name, trace) in [
            ("sweep", &sweep),
            ("scrub", &scrub),
            ("crossing", &crossing),
        ] {
            // One tick a flush; three motions a tick; four ticks folded into
            // one pass.
            for cadence in [(1, 1), (3, 1), (1, 4)] {
                let case = format!("{mode:?} {name} {cadence:?}");
                changed |=
                    drag_and_compare_whole_path(&mut c, &sealed, &[], mode, trace, cadence, &case);
            }
        }
        assert!(changed, "{mode:?}: some stroke changes pixels");
    }
}

#[test]
fn live_running_buffer_lifecycle() {
    let (mut c, root) = open_editor("live_running_buffer_lifecycle");
    let sealed = Sealed::read(&mut c, &root);
    let info = c.edit_session().unwrap().info();
    set_size(&mut c, 12.0);
    set_brush_through_flyout(&mut c, "softness", 50.0);
    set_look(&mut c, BrushMode::Normal, 80);
    c.select_frame(2);

    // A second stroke over the first starts from the first's result.
    let first = along(&[(8.0, 24.0), (56.0, 24.0)], 8.0);
    drag_ticked(&mut c, &first);
    let first_op = ops(&c).pop().expect("the first stroke landed");
    let second = along(&[(10.0, 20.0), (54.0, 30.0), (12.0, 28.0)], 8.0);
    let changed = drag_and_compare_whole_path(
        &mut c,
        &sealed,
        std::slice::from_ref(&first_op),
        BrushMode::Normal,
        &second,
        (1, 1),
        "a second stroke over the first",
    );
    assert!(changed, "the second stroke changes pixels");
    c.undo();
    common::settle_region_renders(&mut c);
    assert!(
        sealed.displayed(&c) == sealed.composite,
        "back to the start"
    );

    // A stroke after a drag discarded by leaving the editor.
    press_and_tick(&mut c, &at_all(&first));
    assert!(c.set_mode(ShellMode::Stacking));
    common::settle_region_renders(&mut c);
    assert!(c.set_mode(ShellMode::Editor));
    assert!(
        sealed.displayed(&c) == sealed.composite,
        "the discard restores"
    );
    let changed = drag_and_compare_whole_path(
        &mut c,
        &sealed,
        &[],
        BrushMode::Normal,
        &second,
        (1, 1),
        "a stroke after a discarded drag",
    );
    assert!(changed, "the stroke after the discard changes pixels");

    // A tick after a failed job renders over the same pixels from the whole
    // path, whether the failed one erred or panicked.
    let gate = Gate::install(&mut c);
    gate.open();
    let trace = [(10.0, 30.0), (30.0, 30.0), (30.0, 50.0), (34.0, 30.0)];
    for (fault, case) in [(Fault::Error, "a failed read"), (Fault::Panic, "a panic")] {
        press(&mut c, at(trace[0].0, trace[0].1));
        for (end, &(x, y)) in trace.iter().enumerate().skip(1) {
            gate.set_fault(if end == 2 { fault } else { Fault::None });
            let (sx, sy) = at(x, y);
            c.pointer_moved(sx, sy);
            c.flush_live_stroke();
            common::settle_region_renders(&mut c);
        }
        let whole = brush_over(&c, BrushMode::Normal, rounded(&trace));
        let mut expected = sealed.composite.clone();
        sealed.blend_over(&mut expected, &whole, info);
        let tick = brush_over(&c, BrushMode::Normal, rounded(&trace[2..]));
        let region = footprint(&tick, info).unwrap().unwrap();
        let shown = sealed.displayed(&c);
        for y in region.y..region.y + region.height {
            for x in region.x..region.x + region.width {
                let at = ((y * sealed.map.width + x) * 3) as usize;
                assert_eq!(
                    shown[at..at + 3],
                    expected[at..at + 3],
                    "{case}: ({x}, {y}) after the tick that followed the failure"
                );
            }
        }
        let last = trace[trace.len() - 1];
        release(&mut c, at(last.0, last.1));
        common::settle_region_renders(&mut c);
        c.undo();
        common::settle_region_renders(&mut c);
    }
}

/// Screen points for image points `path`.
fn at_all(path: &[(f32, f32)]) -> Vec<(f32, f32)> {
    path.iter().map(|&(x, y)| at(x, y)).collect()
}

#[test]
fn live_stroke_settles_exactly() {
    let (mut c, root) = open_editor("live_stroke_settles_exactly");
    let sealed = Sealed::read(&mut c, &root);
    set_size(&mut c, 10.0);
    set_brush_through_flyout(&mut c, "softness", 60.0);
    c.select_frame(1);

    // Off the right and bottom edges and back.
    let off_map = along(
        &[(40.0, 20.0), (74.0, 26.0), (70.0, 80.0), (30.0, 44.0)],
        9.0,
    );
    drag_ticked(&mut c, &off_map);
    sealed.assert_shown(&c, "a stroke that ran off the map");
    assert!(snapshot_is_empty(&c), "the release drops the snapshot");

    // A press and release with no motion.
    drag(&mut c, &[(12.0, 12.0)]);
    sealed.assert_shown(&c, "a one-point stroke");

    // A drag discarded half way gives back the pre-drag samples exactly.
    let before = displayed_whole(&mut c);
    let held = ops(&c);
    press_and_tick(&mut c, &at_all(&along(&[(4.0, 40.0), (50.0, 56.0)], 9.0)));
    assert!(displayed_whole(&mut c) != before, "the ticks painted");
    assert!(c.set_mode(ShellMode::Stacking));
    common::settle_region_renders(&mut c);
    assert!(c.set_mode(ShellMode::Editor));
    assert!(
        displayed_whole(&mut c) == before,
        "restored sample for sample"
    );
    assert_eq!(ops(&c), held, "no op");
}

#[test]
fn undo_redo_restore_the_blended_samples() {
    let (mut c, root) = open_editor("live_undo_redo");
    let sealed = Sealed::read(&mut c, &root);
    let info = c.edit_session().unwrap().info();
    set_size(&mut c, 16.0);
    set_brush_through_flyout(&mut c, "softness", 60.0);
    for (frame, from, to) in [
        (0, (10.0, 20.0), (40.0, 26.0)),
        (1, (14.0, 30.0), (44.0, 22.0)),
        (2, (12.0, 24.0), (42.0, 36.0)),
    ] {
        c.select_frame(frame);
        drag(&mut c, &[from, to]);
    }
    let all = ops(&c);
    assert_eq!(all.len(), 3);
    sealed.assert_shown(&c, "three strokes");
    let first_two = sealed.expected(&all[..2], info);
    let last_region = footprint(&all[2], info).unwrap().unwrap();

    c.undo();
    common::settle_region_renders(&mut c);
    assert_eq!(c.edit_session().unwrap().op_count(), 2);
    assert!(
        sealed.displayed(&c) == first_two,
        "undo shows the first two"
    );
    assert!(c.take_rendered_regions().ends_with(&[last_region]));
    c.redo();
    common::settle_region_renders(&mut c);
    assert_eq!(c.edit_session().unwrap().op_count(), 3);
    sealed.assert_shown(&c, "redo restores the third");
    c.undo();
    common::settle_region_renders(&mut c);
    assert!(
        sealed.displayed(&c) == first_two,
        "a second undo after the redo"
    );

    let shown = displayed_whole(&mut c);
    let path = save_to_proposed(&mut c);
    assert!(
        shown == saved_render(&path),
        "the saved render of two strokes"
    );
}

/// Undoes then redoes the last op, returning the regions each step logged.
fn undo_redo_logs(c: &mut AppController) -> (Vec<Rect>, Vec<Rect>) {
    c.undo();
    common::settle_region_renders(c);
    let undo = c.take_rendered_regions();
    c.redo();
    common::settle_region_renders(c);
    (undo, c.take_rendered_regions())
}

#[test]
fn undo_and_redo_install_only_the_footprint() {
    // Resident tiles are 16 px here.
    let (mut c, _) = open_editor("undo_redo_footprint");
    let info = c.edit_session().unwrap().info();
    c.select_frame(1);
    for (case, size, path) in [
        ("a tile corner", 4.0, vec![(14.0, 14.0), (15.0, 15.0)]),
        ("a tile edge", 6.0, vec![(26.0, 40.0), (38.0, 41.0)]),
        ("many tiles", 6.0, vec![(4.0, 4.0), (58.0, 58.0)]),
    ] {
        set_size(&mut c, size);
        drag(&mut c, &path);
        c.take_rendered_regions();
        let region = footprint(ops(&c).last().unwrap(), info).unwrap().unwrap();
        let (undo, redo) = undo_redo_logs(&mut c);
        assert_eq!(undo, vec![region], "{case}: undo installs the footprint");
        assert_eq!(redo, vec![region], "{case}: redo installs the footprint");
    }
}

#[test]
fn undo_and_redo_dispatch_copies_no_tile_buffer() {
    let (mut c, _) = open_editor("undo_redo_no_copy");
    let info = c.edit_session().unwrap().info();
    set_size(&mut c, 4.0);
    c.select_frame(1);
    drag(&mut c, &[(4.0, 52.0), (8.0, 58.0)]);
    let aside = footprint(&ops(&c)[0], info).unwrap().unwrap();
    c.select_frame(2);
    drag(&mut c, &[(20.0, 4.0), (60.0, 30.0)]);
    let long = footprint(&ops(&c)[1], info).unwrap().unwrap();
    let before = c.edit_session().unwrap().tiles.clone();
    let outside = before.subset(&[aside]);
    assert!(
        before
            .tile_rects(&[aside])
            .iter()
            .all(|t| t.intersect(long).is_none()),
        "the strokes share no tile"
    );

    undo_redo_logs(&mut c);
    assert!(
        outside.shares_tiles_with(&c.edit_session().unwrap().tiles),
        "no tile outside the footprint's tiles was copied"
    );
}

#[test]
fn undo_and_redo_restore_without_reading_sources() {
    let (mut c, root) = open_editor("undo_redo_no_reads");
    let sealed = Sealed::read(&mut c, &root);
    let gate = Gate::install(&mut c);
    gate.open();
    let reads = || gate.read_threads().len();
    set_size(&mut c, 10.0);
    c.select_frame(1);
    drag(&mut c, &[(8.0, 20.0), (40.0, 30.0)]);
    // A Detail stroke reads past its footprint.
    c.select_frame(2);
    c.set_brush_mode(BrushMode::Detail);
    drag(&mut c, &[(20.0, 26.0), (44.0, 18.0)]);
    c.set_brush_mode(BrushMode::Normal);
    // A press with no motion.
    c.select_frame(0);
    drag(&mut c, &[(30.0, 44.0)]);
    assert_eq!(ops(&c).len(), 3);

    let held = reads();
    for step in 0..3 {
        c.undo();
        common::settle_region_renders(&mut c);
        sealed.assert_shown(&c, &format!("undo {step}"));
    }
    for step in 0..3 {
        c.redo();
        common::settle_region_renders(&mut c);
        sealed.assert_shown(&c, &format!("redo {step}"));
    }
    assert_eq!(reads(), held, "three undos and three redos read no frame");

    // An undo queued behind a stroke whose drag-end render has not settled:
    // the whole sequence reads what drawing the stroke alone reads.
    let path = [(10.0, 50.0), (50.0, 56.0)];
    let before = reads();
    drag_unsettled(&mut c, &path);
    c.undo();
    common::settle_region_renders(&mut c);
    sealed.assert_shown(&c, "undo behind an unsettled stroke");
    let with_undo = reads() - before;
    let before = reads();
    drag(&mut c, &path);
    assert_eq!(
        with_undo,
        reads() - before,
        "the undo behind the stroke read no frame"
    );
}

#[test]
fn undo_redo_from_retained_images_matches_the_render_from_base() {
    let (mut c, root) = open_editor("undo_redo_retained_identity");
    let sealed = Sealed::read(&mut c, &root);
    let info = c.edit_session().unwrap().info();
    let shown = |c: &AppController, case: &str| {
        let ops = c.edit_session().unwrap().stack_ops();
        assert!(
            sealed.displayed(c) == sealed.expected(&ops, info),
            "{case}: the displayed composite differs from the render from the base"
        );
    };
    let step = |c: &mut AppController, redo: bool, case: &str| {
        if redo {
            c.redo();
        } else {
            c.undo();
        }
        common::settle_region_renders(c);
        shown(c, case);
    };
    set_size(&mut c, 12.0);
    set_brush_through_flyout(&mut c, "softness", 60.0);
    for (frame, mode, opacity, from, to) in [
        (1, BrushMode::Normal, 100.0, (8.0, 20.0), (44.0, 30.0)),
        (2, BrushMode::Lighten, 60.0, (12.0, 34.0), (40.0, 16.0)),
        (0, BrushMode::Darken, 80.0, (20.0, 12.0), (30.0, 44.0)),
        (2, BrushMode::Detail, 50.0, (16.0, 24.0), (48.0, 28.0)),
    ] {
        c.select_frame(frame);
        c.set_brush_mode(mode);
        set_brush_through_flyout(&mut c, "opacity", opacity);
        drag(&mut c, &[from, to]);
        shown(&c, &format!("{mode:?} stroke"));
    }
    for case in ["undo 4", "undo 3", "undo 2", "undo 1"] {
        step(&mut c, false, case);
    }
    for case in ["redo 1", "redo 2"] {
        step(&mut c, true, case);
    }
    c.set_brush_mode(BrushMode::Normal);
    c.select_frame(1);
    drag(&mut c, &[(30.0, 50.0), (34.0, 8.0)]);
    shown(&c, "a new stroke after an undo");
    step(&mut c, false, "undo of the new stroke");
    step(&mut c, true, "redo of the new stroke");

    let whole = displayed_whole(&mut c);
    let path = save_to_proposed(&mut c);
    assert!(whole == saved_render(&path), "the saved render");
    assert!(
        whole == exported_render(&mut c, "undo_redo_retained_identity"),
        "the export"
    );
    drag(&mut c, &[(6.0, 40.0), (50.0, 46.0)]);
    shown(&c, "a stroke after the save");
    step(&mut c, false, "undo after the save");
    step(&mut c, true, "redo after the save");
}

/// Undoes then redoes the last op, asserting the display after each, and
/// returns how many frame reads each step took.
fn undo_redo_reads(c: &mut AppController, sealed: &Sealed, gate: &Gate) -> (usize, usize) {
    let before = gate.read_threads().len();
    c.undo();
    common::settle_region_renders(c);
    sealed.assert_shown(c, "undo");
    let undone = gate.read_threads().len();
    c.redo();
    common::settle_region_renders(c);
    sealed.assert_shown(c, "redo");
    (undone - before, gate.read_threads().len() - undone)
}

fn retained_bytes(c: &AppController) -> u64 {
    c.edit_session().unwrap().retained_bytes()
}

#[test]
fn retained_undo_images_respect_the_budget_and_fall_back() {
    let (mut c, root) = open_editor("retained_budget");
    let sealed = Sealed::read(&mut c, &root);
    let gate = Gate::install(&mut c);
    gate.open();
    set_size(&mut c, 4.0);
    c.select_frame(1);
    // A stroke under the faulted ones at the end, so their fallback undo
    // blends it.
    drag(&mut c, &[(4.0, 10.0), (10.0, 4.0)]);
    c.select_frame(2);

    // Each stroke below keeps one 16 px tile: three f32 samples and a mask
    // byte per texel.
    let tile = 16 * 16 * (3 * 4 + 1);
    c.edit_session_mut().unwrap().set_retained_budget(2 * tile);
    // The first overlaps the stroke under the faulted ones.
    for x in [4.0, 20.0, 36.0] {
        drag(&mut c, &[(x, 4.0), (x + 6.0, 10.0)]);
        assert!(retained_bytes(&c) <= 2 * tile, "within the budget");
    }
    assert_eq!(retained_bytes(&c), 2 * tile, "the newest two are held");
    let mut reads = Vec::new();
    for _ in 0..3 {
        // Counted before the undo: its job may read frames before `undo`
        // returns.
        let before = gate.read_threads().len();
        c.undo();
        common::settle_region_renders(&mut c);
        sealed.assert_shown(&c, "undo under the budget");
        reads.push(gate.read_threads().len() - before);
    }
    assert!(
        reads[0] == 0 && reads[1] == 0 && reads[2] > 0,
        "the oldest image was dropped first: {reads:?}"
    );

    // A new stroke after two redos and an undo frees the redo side.
    c.edit_session_mut().unwrap().set_retained_budget(u64::MAX);
    for _ in 0..3 {
        c.redo();
        common::settle_region_renders(&mut c);
    }
    sealed.assert_shown(&c, "three redos");
    c.undo();
    c.undo();
    common::settle_region_renders(&mut c);
    assert_eq!(retained_bytes(&c), 2 * tile, "one held per side");
    drag(&mut c, &[(36.0, 36.0), (42.0, 42.0)]);
    assert_eq!(retained_bytes(&c), tile, "the redo images are freed");

    // A budget of zero keeps nothing; every undo and redo falls back. The
    // stroke overlaps the last one, which the undo blends again.
    c.edit_session_mut().unwrap().set_retained_budget(0);
    drag(&mut c, &[(38.0, 38.0), (44.0, 44.0)]);
    assert_eq!(retained_bytes(&c), 0);
    let (undo, redo) = undo_redo_reads(&mut c, &sealed, &gate);
    assert!(undo > 0 && redo > 0, "both fell back");

    // A save frees every image.
    c.edit_session_mut().unwrap().set_retained_budget(u64::MAX);
    drag(&mut c, &[(4.0, 52.0), (10.0, 58.0)]);
    assert!(retained_bytes(&c) > 0);
    save_to_proposed(&mut c);
    assert_eq!(retained_bytes(&c), 0, "the save freed the images");

    // A settle that failed, then one that panicked: both fall back. A failed
    // render keeps nothing retained for the rest of the session. The saved
    // ops are no longer pending, so the reference blends every op.
    let info = c.edit_session().unwrap().info();
    let shown = |c: &AppController, case: &str| {
        let ops = c.edit_session().unwrap().stack_ops();
        assert!(sealed.displayed(c) == sealed.expected(&ops, info), "{case}");
    };
    for fault in [Fault::Error, Fault::Panic] {
        gate.set_fault(fault);
        drag(&mut c, &[(4.0, 4.0), (10.0, 10.0)]);
        gate.set_fault(Fault::None);
        assert_eq!(retained_bytes(&c), 0, "a failed settle keeps nothing");
        let before = gate.read_threads().len();
        c.undo();
        common::settle_region_renders(&mut c);
        shown(&c, "undo of a failed settle");
        assert!(gate.read_threads().len() > before, "the undo fell back");
        c.redo();
        common::settle_region_renders(&mut c);
        shown(&c, "redo of a failed settle");
        c.undo();
        common::settle_region_renders(&mut c);
    }
}

#[test]
fn a_failed_render_drops_the_retained_images() {
    let (mut c, root) = open_editor("retained_after_failure");
    let sealed = Sealed::read(&mut c, &root);
    let gate = Gate::install(&mut c);
    gate.open();
    set_size(&mut c, 6.0);
    c.select_frame(1);
    // A stroke the fallback undo below blends, so that undo reads a frame.
    drag(&mut c, &[(8.0, 8.0), (32.0, 32.0)]);
    let path = [(12.0, 12.0), (28.0, 28.0)];
    c.select_frame(2);
    c.edit_session_mut().unwrap().set_retained_budget(0);
    drag(&mut c, &path);
    c.edit_session_mut().unwrap().set_retained_budget(u64::MAX);
    gate.set_fault(Fault::Error);
    c.undo();
    common::settle_region_renders(&mut c);
    gate.set_fault(Fault::None);
    // A stroke elsewhere settles cleanly in between.
    drag(&mut c, &[(40.0, 50.0), (56.0, 54.0)]);

    // The failed undo left the undone stroke's samples; a wider stroke over
    // them must not keep them as what its undo puts back.
    set_size(&mut c, 12.0);
    c.select_frame(0);
    drag(&mut c, &path);
    assert_eq!(retained_bytes(&c), 0, "nothing is retained after a failure");
    c.undo();
    common::settle_region_renders(&mut c);
    sealed.assert_shown(&c, "undo after a failed render");
}

#[test]
fn reopened_soft_checkpoint_shows_the_blend() {
    // A held op-bearing row replays its chain over the base it was taken from.
    let mut c = open_editor("reopen_held").0;
    set_size(&mut c, 14.0);
    set_brush_through_flyout(&mut c, "softness", 70.0);
    c.select_frame(1);
    drag(&mut c, &[(12.0, 20.0), (36.0, 26.0)]);
    c.select_frame(2);
    drag(&mut c, &[(16.0, 34.0), (40.0, 30.0)]);
    assert!(c.save_checkpoint());
    let ops_row = row_index(&c, "held:1");
    c.select_checkpoint_row(row_index(&c, "held:0"));
    c.select_checkpoint_row(ops_row);
    common::enter_editor(&mut c);
    assert_eq!(
        c.edit_session().unwrap().op_count(),
        0,
        "the chain is rebased"
    );
    let shown = displayed_whole(&mut c);
    let path = save_to_proposed(&mut c);
    assert!(
        shown == saved_render(&path),
        "the replayed chain differs from the saved render"
    );

    // A saved soft checkpoint opens on its rendered planes.
    let mut reopened = reopen(&path, "reopen_saved");
    common::enter_editor(&mut reopened);
    assert!(displayed_whole(&mut reopened) == saved_render(&path));
}

#[test]
fn live_stroke_at_the_image_edge_matches_the_saved_render() {
    let (mut c, _) = open_editor("live_edge");
    set_size(&mut c, 20.0);
    set_brush_through_flyout(&mut c, "softness", 50.0);
    c.select_frame(1);
    drag_ticked(&mut c, &[(2.0, 2.0), (12.0, 5.0)]);
    c.select_frame(2);
    drag_ticked(&mut c, &[(55.0, 57.0), (46.0, 50.0)]);
    assert_eq!(ops(&c).len(), 2);
    let shown = displayed_whole(&mut c);
    let path = save_to_proposed(&mut c);
    assert!(
        shown == saved_render(&path),
        "strokes across the image border"
    );
}

// ---------------------------------------------------------------------
// Unsaved strokes are an in-memory op list over the saved position.
// ---------------------------------------------------------------------

#[test]
fn brush_stroke_appends_soft_op() {
    let (mut c, _) = open_editor("brush_soft_op");
    let fresh = c.brush_toolbar_view();
    assert_eq!(
        fresh.mode,
        BrushMode::Normal,
        "a fresh window starts at Normal"
    );
    assert_eq!(fresh.opacity, 100.0);
    assert_eq!(fresh.opacity_fraction, 1.0);
    assert!(c.open_flyout().is_none());
    set_size(&mut c, 14.0);
    c.select_frame(2);
    let view = c.brush_toolbar_view();
    assert_ne!(view.size, 8.0, "a size other than the default");
    let radius = view.size / 2.0;
    for (percent, softness, x) in [(0.0, 0.0f32, 12.0), (100.0, 1.0, 36.0)] {
        set_brush_through_flyout(&mut c, "softness", percent);
        assert_eq!(c.brush_toolbar_view().soft / 100.0, softness);
        drag(&mut c, &[(x, 20.0), (x + 6.0, 30.0)]);
    }
    assert_eq!(
        ops(&c),
        vec![
            Op::frame_stroke(
                2,
                vec![Point { x: 12, y: 20 }, Point { x: 18, y: 30 }],
                radius,
                0.0
            ),
            Op::frame_stroke(
                2,
                vec![Point { x: 36, y: 20 }, Point { x: 42, y: 30 }],
                radius,
                1.0
            ),
        ]
    );
}

#[test]
fn brush_stroke_appends_mode_and_opacity() {
    let (mut c, _) = open_editor("brush_mode_opacity");
    set_size(&mut c, 6.0);
    c.select_frame(1);
    let mut expected = Vec::new();
    for (m, mode) in [
        BrushMode::Normal,
        BrushMode::Lighten,
        BrushMode::Darken,
        BrushMode::Detail,
    ]
    .into_iter()
    .enumerate()
    {
        for (p, percent) in [1u32, 37, 50, 99, 100].into_iter().enumerate() {
            set_look(&mut c, mode, percent);
            let view = c.brush_toolbar_view();
            assert_eq!((view.mode, view.opacity), (mode, percent as f32));
            let i = 5 * m + p;
            let (x, y) = (4.0 + 5.0 * (i % 10) as f32, 8.0 + 24.0 * (i / 10) as f32);
            drag(&mut c, &[(x, y), (x, y + 8.0)]);
            expected.push((mode, percent as f32 / 100.0));
        }
    }
    assert_eq!(looks(&ops(&c)), expected);
}

#[test]
fn mode_and_opacity_freeze_at_stroke_start() {
    let (mut c, _) = open_editor("brush_look_freeze");
    set_size(&mut c, 6.0);
    c.select_frame(1);
    c.set_overlay_on(true);
    set_look(&mut c, BrushMode::Darken, 40);
    press(&mut c, at(10.0, 10.0));
    let (x, y) = at(14.0, 16.0);
    c.pointer_moved(x, y);

    set_look(&mut c, BrushMode::Lighten, 90);
    let (x, y) = at(20.0, 20.0);
    c.pointer_moved(x, y);
    c.flush_live_stroke();

    let frozen = (BrushMode::Darken, 0.4);
    let live = c
        .edit_session()
        .unwrap()
        .stroke
        .as_ref()
        .expect("a live stroke");
    assert_eq!(
        (live.mode(), live.opacity()),
        frozen,
        "the tick ops' source"
    );
    let drawn = c.overlay_draw().expect("the overlay is on").ops;
    assert_eq!(
        looks(&drawn[drawn.len() - 1..]),
        vec![frozen],
        "the overlay op"
    );

    release(&mut c, at(20.0, 20.0));
    common::settle_region_renders(&mut c);
    assert_eq!(looks(&ops(&c)), vec![frozen], "the appended op");

    drag(&mut c, &[(40.0, 10.0), (40.0, 20.0)]);
    assert_eq!(
        looks(&ops(&c)),
        vec![frozen, (BrushMode::Lighten, 0.9)],
        "the next stroke takes the new look"
    );
}

#[test]
fn opacity_slider_clamps_to_one_percent() {
    let (mut c, _) = open_editor("opacity_slider_clamp");
    for percent in 1..=100u32 {
        set_brush_through_flyout(&mut c, "opacity", f64::from(percent));
        let view = c.brush_toolbar_view();
        assert_eq!(view.opacity, percent as f32, "opacity {percent}");
        assert_eq!(
            view.opacity_fraction,
            percent as f32 / 100.0,
            "thumb at {percent}"
        );
    }

    let path = save_to_proposed(&mut c);
    let known = saved_ids(&path);
    set_size(&mut c, 6.0);
    c.select_frame(1);
    c.toggle_function_flyout(FunctionId::BRUSH);
    c.flyout_fraction_changed("opacity", 0.0);
    c.close_function_flyout();
    drag(&mut c, &[(10.0, 10.0), (20.0, 20.0)]);
    assert_eq!(
        looks(&ops(&c)),
        vec![(BrushMode::Normal, 0.01)],
        "accepted by append"
    );
    assert!(c.save_active_project(|_| None));
    assert_eq!(
        looks(&added_checkpoint(&path, &known).ops),
        vec![(BrushMode::Normal, 0.01)],
        "the 1 % stroke saved"
    );
}

#[test]
fn function_flyout_closes_on_escape_and_canvas_press() {
    use focusforge_gui::ChromeKey;
    let (mut c, _) = open_editor("function_flyout_closes");
    let open = |c: &AppController| c.open_flyout().map(|f| f.title);
    let escape = |c: &mut AppController| c.chrome_key("\u{1b}", NO_MODS);
    set_size(&mut c, 6.0);
    c.select_frame(1);

    c.toggle_function_flyout(FunctionId::BRUSH);
    assert_eq!(
        open(&c),
        Some(TextKey::FunctionBrush),
        "the chevron opens the flyout"
    );
    c.toggle_function_flyout(FunctionId::BRUSH);
    assert_eq!(open(&c), None, "a second press closes it");

    c.toggle_function_flyout(FunctionId::BRUSH);
    c.toggle_function_flyout(FunctionId::Pipette);
    assert_eq!(
        open(&c),
        Some(TextKey::FunctionPipette),
        "another chevron switches flyouts"
    );
    c.toggle_function_flyout(FunctionId::BRUSH);
    c.set_brush_mode(BrushMode::Detail);
    assert_eq!(
        open(&c),
        Some(TextKey::FunctionBrush),
        "a mode choice closes nothing"
    );

    assert!(matches!(escape(&mut c), ChromeKey::Consumed));
    assert_eq!(open(&c), None, "Escape closes the flyout");
    assert!(
        matches!(escape(&mut c), ChromeKey::None),
        "nothing left to close"
    );

    c.toggle_function_flyout(FunctionId::BRUSH);
    press(&mut c, at(20.0, 20.0));
    release(&mut c, at(20.0, 20.0));
    common::settle_region_renders(&mut c);
    assert_eq!(open(&c), None, "a canvas press closes the flyout");
    assert!(ops(&c).is_empty(), "and paints nothing");
    assert!(!c.brush_toolbar_view().can_undo);
    drag(&mut c, &[(20.0, 20.0), (30.0, 30.0)]);
    assert_eq!(ops(&c).len(), 1, "the next press paints");

    c.toggle_function_flyout(FunctionId::BRUSH);
    assert!(c.set_mode(ShellMode::Stacking));
    assert_eq!(open(&c), None, "leaving the editor closes it");
    assert!(matches!(escape(&mut c), ChromeKey::None));
}

#[test]
fn function_flyout_opens_muted_with_nothing_fused() {
    let mut c = scratch_controller("function_flyout_muted");
    let events = record_events(&mut c);
    c.toggle_function_flyout(FunctionId::BRUSH);
    let flyout = c
        .open_flyout()
        .expect("the chevron opens it with nothing fused");
    assert!(flyout.locked);
    assert_eq!(flyout.notice, Some(TextKey::FunctionNeedsStack));
    assert!(c.function_chips().iter().all(|chip| chip.muted));
    assert_eq!(
        events.lock().unwrap().len(),
        1,
        "one change event for the open"
    );
}

fn editor_changed(events: &Mutex<Vec<ShellEvent>>) -> usize {
    events
        .lock()
        .unwrap()
        .iter()
        .filter(|e| matches!(e, ShellEvent::EditorChanged))
        .count()
}

#[test]
fn brush_flyout_edits_drive_the_stroke() {
    let dir = tempfile::tempdir().unwrap();
    let settings = dir.path().join("settings.toml");
    let (mut c, _) = open_editor("brush_flyout_edits");
    c.install_recent(vec![], dir.path().to_path_buf());
    c.select_frame(1);
    c.toggle_function_flyout(FunctionId::BRUSH);

    assert!(!settings.exists(), "a drag writes nothing");
    c.flyout_fraction_changed("opacity", 36.0 / 99.0);
    c.flyout_committed("opacity");
    let saved = editor_settings::load(dir.path());
    assert_eq!(
        saved.functions["brush"]["opacity"].as_f64(),
        Some(37.0),
        "slider release"
    );
    c.flyout_choice_selected("mode", "darken");
    let view = c.brush_toolbar_view();
    assert_eq!((view.mode, view.opacity), (BrushMode::Darken, 37.0));
    let saved = editor_settings::load(dir.path());
    assert_eq!(
        saved.functions["brush"]["mode"].as_enum(),
        Some("darken"),
        "mode choice"
    );

    c.close_function_flyout();
    press(&mut c, at(10.0, 10.0));
    let (x, y) = at(14.0, 16.0);
    c.pointer_moved(x, y);
    c.toggle_function_flyout(FunctionId::BRUSH);
    c.flyout_choice_selected("mode", "lighten");
    let (x, y) = at(20.0, 20.0);
    c.pointer_moved(x, y);
    release(&mut c, at(20.0, 20.0));
    common::settle_region_renders(&mut c);
    c.close_function_flyout();
    drag(&mut c, &[(40.0, 10.0), (40.0, 20.0)]);
    assert_eq!(
        looks(&ops(&c)),
        vec![(BrushMode::Darken, 0.37), (BrushMode::Lighten, 0.37)],
        "a mid-stroke choice leaves the running stroke; the next takes it"
    );

    c.toggle_function_flyout(FunctionId::BRUSH);
    let flyout = c.open_flyout().expect("the Brush flyout is open");
    let row = |id: &str| flyout.rows.iter().find(|r| r.id == id).unwrap().clone();
    assert!(!row("preview").on);
    c.flyout_toggled("preview");
    assert!(c.brush_preview(), "the switch flips the preview state");
    c.flyout_toggled("preview");
    assert!(!c.brush_preview());
}

#[test]
fn brush_flyout_clamps_size_and_opacity() {
    let (mut c, _) = open_editor("brush_flyout_clamps");
    c.toggle_function_flyout(FunctionId::BRUSH);
    let ceiling = c.brush_toolbar_view().size_ceiling as f32;
    for (fraction, size) in [(1.0f32, ceiling), (1.7, ceiling), (-0.3, 1.0), (0.0, 1.0)] {
        c.flyout_fraction_changed("size", fraction);
        assert_eq!(c.brush_toolbar_view().size, size, "size at {fraction}");
    }
    for (fraction, percent) in [(-0.3f32, 1.0f32), (0.0, 1.0), (1.0, 100.0), (1.7, 100.0)] {
        c.flyout_fraction_changed("opacity", fraction);
        assert_eq!(
            c.brush_toolbar_view().opacity,
            percent,
            "opacity at {fraction}"
        );
    }

    c.close_function_flyout();
    let before = c.brush_toolbar_view();
    let events = record_events(&mut c);
    c.flyout_fraction_changed("size", 0.2);
    c.flyout_choice_selected("mode", "darken");
    c.flyout_toggled("preview");
    c.flyout_committed("opacity");
    assert_eq!(c.brush_toolbar_view(), before, "no flyout open");
    assert_eq!(editor_changed(&events), 0);

    let mut narrow = scratch_controller("brush_flyout_narrow");
    open_cropped_tab(&mut narrow, "brush_flyout_narrow", 40, 24);
    narrow.set_align_algorithm("dummy-align");
    assert!(narrow.start_fuse());
    settle_all(&mut narrow);
    let held = narrow
        .held_checkpoints()
        .last()
        .cloned()
        .expect("the narrow tab fuses");
    let narrow_ceiling = held.width.min(held.height);
    assert!(held.width > held.height, "a non-square fused image");
    narrow.toggle_function_flyout(FunctionId::BRUSH);
    narrow.flyout_fraction_changed("size", 1.0);
    assert_eq!(narrow.brush_toolbar_view().size, narrow_ceiling as f32);

    let mut empty = scratch_controller("brush_flyout_unfused");
    empty.toggle_function_flyout(FunctionId::BRUSH);
    let before = empty.brush_toolbar_view();
    let events = record_events(&mut empty);
    empty.flyout_fraction_changed("size", 0.5);
    empty.flyout_choice_selected("mode", "darken");
    empty.flyout_toggled("preview");
    assert_eq!(empty.brush_toolbar_view(), before, "nothing fused");
    assert_eq!(editor_changed(&events), 0);
}

#[test]
fn brush_slider_helper_sets_values_and_restores_the_flyout() {
    let (mut c, _) = open_editor("brush_helper_flyout");
    let ceiling = c.brush_toolbar_view().size_ceiling as f32;

    set_brush_through_flyout(&mut c, "softness", 37.0);
    set_brush_through_flyout(&mut c, "opacity", 42.0);
    set_brush_through_flyout(&mut c, "size", f64::from(ceiling).sqrt());
    let view = c.brush_toolbar_view();
    assert_eq!((view.soft, view.opacity), (37.0, 42.0));
    assert!(
        (view.size - ceiling.sqrt()).abs() < 1e-3,
        "size {}",
        view.size
    );
    assert!(c.open_flyout().is_none(), "a closed flyout stays closed");

    c.toggle_function_flyout(FunctionId::BRUSH);
    set_brush_through_flyout(&mut c, "opacity", 100.0);
    assert_eq!(c.brush_toolbar_view().opacity, 100.0);
    assert_eq!(
        c.open_flyout().map(|f| f.title),
        Some(TextKey::FunctionBrush),
        "an open flyout stays open"
    );
}

/// `ops` over the sealed composite at `composite`, rendered whole by the
/// same function an export of unsaved strokes goes through.
fn pending_render(composite: &Path, root: &Path, sealed: &Sealed, ops: Vec<Op>) -> Vec<u16> {
    let state = project::PendingState {
        held: Vec::new(),
        composite: composite.to_path_buf(),
        ops,
        sources: (0..3).map(|i| root.join(format!("{i:02}.tif"))).collect(),
        registration: sealed.registration.clone(),
        reference: 0,
        description: String::new(),
        raw_precision: Default::default(),
    };
    let image =
        project::CheckpointImage::prepare_pending(&state, None).expect("the state prepares");
    let full = image.full();
    let mut out = vec![0u16; (full.width * full.height * 3) as usize];
    image
        .render(None, full, &mut |band: &[u16], rect: Rect| {
            let row = rect.width as usize * 3;
            for y in 0..rect.height as usize {
                let at = ((rect.y as usize + y) * full.width as usize + rect.x as usize) * 3;
                out[at..at + row].copy_from_slice(&band[y * row..(y + 1) * row]);
            }
            Ok(())
        })
        .expect("the state renders");
    out
}

#[test]
fn undo_redo_moves_the_state_position() {
    let (mut c, root) = open_editor("undo_redo_position");
    let sealed = Sealed::read(&mut c, &root);
    let composite = c.materialize_active_tab_planes().unwrap().0;
    // The shown image must equal the render of the ops it stacks over the base.
    let assert_renders = |c: &AppController, case: &str| {
        let stacked = c.edit_session().unwrap().stack_ops();
        assert!(
            sealed.displayed(c) == pending_render(&composite, &root, &sealed, stacked),
            "{case}: the shown image differs from the render of its ops"
        );
    };
    set_size(&mut c, 16.0);
    set_brush_through_flyout(&mut c, "softness", 60.0);
    for (frame, from, to) in [
        (0, (10.0, 20.0), (40.0, 26.0)),
        (1, (14.0, 30.0), (44.0, 22.0)),
        (2, (12.0, 24.0), (42.0, 36.0)),
    ] {
        c.select_frame(frame);
        drag(&mut c, &[from, to]);
    }
    let all = ops(&c);
    assert_eq!(all.len(), 3);
    assert_renders(&c, "three strokes");

    for k in 1..=3 {
        c.undo();
        common::settle_region_renders(&mut c);
        assert_eq!(ops(&c), all[..3 - k], "undo {k}");
        assert_renders(&c, &format!("undo {k}"));
    }
    assert!(!c.edit_session().unwrap().can_undo());
    c.take_rendered_regions();
    c.undo();
    common::settle_region_renders(&mut c);
    assert!(ops(&c).is_empty() && c.take_rendered_regions().is_empty());
    assert_renders(&c, "undo with nothing pending");
    assert!(sealed.displayed(&c) == sealed.composite);

    for k in 1..=3 {
        c.redo();
        common::settle_region_renders(&mut c);
        assert_eq!(ops(&c), all[..k], "redo {k}, in order");
        assert_renders(&c, &format!("redo {k}"));
    }

    c.undo();
    c.undo();
    common::settle_region_renders(&mut c);
    assert!(c.edit_session().unwrap().can_redo());
    c.select_frame(2);
    drag(&mut c, &[(30.0, 8.0), (34.0, 14.0)]);
    assert!(!c.edit_session().unwrap().can_redo(), "a stroke ends redo");
    assert_eq!(ops(&c).len(), 2);
    assert_eq!(ops(&c)[0], all[0]);
    assert_renders(&c, "the new stroke after an undo");

    let shown = displayed_whole(&mut c);
    let path = save_to_proposed(&mut c);
    assert!(
        shown == saved_render(&path),
        "the saved render of the pending strokes"
    );
}

#[test]
fn pending_strokes_append_on_save() {
    let (mut c, root) = open_editor("pending_append_on_save");
    let sealed = Sealed::read(&mut c, &root);
    set_size(&mut c, 12.0);
    set_brush_through_flyout(&mut c, "softness", 50.0);
    c.select_frame(0);
    drag(&mut c, &[(40.0, 50.0), (50.0, 54.0)]);
    let path = save_to_proposed(&mut c);
    let before = fs::read(&path).unwrap();
    let known = saved_ids(&path);

    c.select_frame(1);
    set_look(&mut c, BrushMode::Darken, 35);
    drag(&mut c, &[(10.0, 12.0), (30.0, 20.0)]);
    c.select_frame(2);
    set_look(&mut c, BrushMode::Detail, 80);
    drag(&mut c, &[(20.0, 40.0), (44.0, 30.0)]);
    let pending = ops(&c);
    assert_eq!(pending.len(), 2);
    assert_eq!(
        looks(&pending),
        vec![(BrushMode::Darken, 0.35), (BrushMode::Detail, 0.8)]
    );
    assert!(
        fs::read(&path).unwrap() == before,
        "two strokes write nothing"
    );
    c.request_close(0);
    assert_eq!(
        focusforge_gui::texts::english_phrases(&c.pending_close().expect("two strokes ask").body),
        "2 unsaved brush strokes."
    );
    c.cancel_close();

    let shown = sealed.displayed(&c);
    assert!(c.save_active_project(|_| None));
    let added = added_checkpoint(&path, &known);
    assert_eq!(added.ops, pending);
    assert_eq!(
        looks(&added.ops),
        vec![(BrushMode::Darken, 0.35), (BrushMode::Detail, 0.8)],
        "the saved checkpoint carries each stroke's mode and opacity"
    );
    assert!(
        shown == saved_render(&path),
        "the newest checkpoint renders the live view"
    );

    let mut reopened = reopen(&path, "pending_append_reopened");
    common::enter_editor(&mut reopened);
    assert!(displayed_whole(&mut reopened) == shown);
}

#[test]
fn strokes_after_first_save_show_the_saved_render() {
    let (mut c, root) = open_editor("strokes_after_first_save");
    let sealed = Sealed::read(&mut c, &root);
    let (held, _) = c.materialize_active_tab_planes().unwrap();
    let path = save_to_proposed(&mut c);
    assert!(!held.exists(), "a save removes the row's held composite");

    set_size(&mut c, 12.0);
    set_brush_through_flyout(&mut c, "softness", 50.0);
    c.select_frame(1);
    drag(&mut c, &[(40.0, 50.0), (50.0, 54.0)]);
    c.select_frame(2);
    drag(&mut c, &[(48.0, 40.0), (56.0, 28.0)]);
    let strokes = ops(&c);
    assert_eq!(strokes.len(), 2);
    let info = c.edit_session().unwrap().info();

    let _ = c.materialize_active_tab_planes();
    common::settle_render(&mut c);
    let shown = displayed_whole(&mut c);
    assert!(c.save_active_project(|_| None));
    let rendered = saved_render(&path);
    let differing = shown.iter().zip(&rendered).filter(|(a, b)| a != b).count();
    assert_eq!(
        differing, 0,
        "the live view and the saved render differ in {differing} samples"
    );
    assert!(
        shown == sealed.expected(&strokes, info),
        "the live view differs from the reference blend"
    );
}

#[cfg(unix)]
#[test]
fn a_session_renders_after_its_composite_file_is_removed() {
    let (mut c, root) = open_editor("session_composite_removed");
    let sealed = Sealed::read(&mut c, &root);
    let (composite, zmap) = c.materialize_active_tab_planes().unwrap();
    let scratch = root.join("copies");
    fs::create_dir_all(&scratch).unwrap();
    let (composite_copy, zmap_copy) = (scratch.join("composite.tif"), scratch.join("zmap.tif"));
    fs::copy(&composite, &composite_copy).unwrap();
    fs::copy(&zmap, &zmap_copy).unwrap();

    let mut session = job::open_edit_session(
        Some(&zmap_copy),
        &composite_copy,
        job::FrameSource::Open {
            frames: (0..3).map(|i| root.join(format!("{i:02}.tif"))).collect(),
            budget: job::host_budget(),
            precision: Default::default(),
        },
        sealed.registration.clone(),
        16,
        Vec::new(),
        Vec::new(),
        std::collections::HashMap::new(),
    )
    .expect("a session over the copies opens");
    fs::remove_file(&composite_copy).unwrap();
    fs::remove_file(&zmap_copy).unwrap();

    let region = Rect::new(sealed.map.width - 16, sealed.map.height - 16, 16, 16);
    session
        .render_region_now(&job::RegionRender {
            region,
            pre: job::PreImage::Base,
            ops: Vec::new(),
            ends_drag: false,
        })
        .expect("the removed composite is still read through its mapping");
    let mut resident = vec![0u16; 16 * 16 * 3];
    session.tiles.overlay_into(region, &mut resident);
    let mut expected = Vec::new();
    for y in region.y..region.y + region.height {
        let at = ((y * sealed.map.width + region.x) * 3) as usize;
        expected.extend_from_slice(&sealed.composite[at..at + 48]);
    }
    assert!(
        resident == expected,
        "the resident tile holds the composite"
    );
}

#[test]
fn strokes_on_a_reopened_project_show_the_saved_render() {
    let (mut c, root) = open_editor("strokes_reopened");
    let sealed = Sealed::read(&mut c, &root);
    let path = save_to_proposed(&mut c);

    let mut reopened = reopen(&path, "strokes_reopened_session");
    reopened.set_resident_tile_size_for_test(16);
    reopened.set_pane_geometry(LEFT, RIGHT);
    common::enter_editor(&mut reopened);
    let _ = reopened.materialize_active_tab_planes();
    common::settle_render(&mut reopened);
    let reread = Sealed::read_with(&mut reopened, &root, sealed.registration.clone());

    set_size(&mut reopened, 9.0);
    set_brush_through_flyout(&mut reopened, "softness", 25.0);
    reopened.select_frame(0);
    drag(&mut reopened, &[(12.0, 10.0), (30.0, 22.0)]);
    reopened.select_frame(2);
    drag(&mut reopened, &[(40.0, 36.0), (52.0, 52.0)]);
    let strokes = ops(&reopened);
    assert_eq!(strokes.len(), 2);
    let info = reopened.edit_session().unwrap().info();

    let shown = displayed_whole(&mut reopened);
    assert!(reopened.save_active_project(|_| None));
    assert!(
        shown == saved_render(&path),
        "the live view differs from the saved render"
    );
    assert!(
        shown == reread.expected(&strokes, info),
        "the live view differs from the reference blend"
    );
}

// The two tests below read process-wide GPU state through the accessors that
// never open an adapter. No test in this binary runs a GPU fuse, so neither
// depends on the other's order.

#[test]
fn performance_readout_does_not_probe() {
    if common::ran_in_child("controller::performance_readout_does_not_probe") {
        return;
    }
    let controller = AppController::new();
    let view = controller.performance_view();
    assert!(
        focusforge_gpu::harness::settled_backend().is_none(),
        "building the view must not bring a backend up"
    );
    assert_eq!(view.vram_cap.text, "");
    assert_eq!(view.vram_cap.placeholder, Text::new(TextKey::VramNotProbed));
    assert_eq!(view.backend, Text::plain(""));
    assert_budget_default(&view.host_cap);
    assert!(view.vram_cap.enabled && view.gpu_enabled);
    assert_eq!(view.note, Text::plain(""));
}

/// The row shows a budget as a whole number of MiB or GiB and no failure mark.
fn assert_budget_default(row: &performance_settings::CapField) {
    assert!(
        !row.text.is_empty() && row.text.bytes().all(|b| b.is_ascii_digit()),
        "{:?}",
        row.text
    );
    assert!(
        matches!(row.unit.label(), "MiB" | "GiB"),
        "{}",
        row.unit.label()
    );
    assert!(row.enabled && !row.invalid);
}

#[test]
fn performance_vram_cap_pending_note() {
    if common::ran_in_child("controller::performance_vram_cap_pending_note") {
        return;
    }
    use focusforge_core::algorithm::AlignAlgorithm;

    let config = tempfile::tempdir().unwrap();
    let mut controller = scratch_controller("performance_vram_note");
    open_mantis64_tab(&mut controller, "performance_vram_note", 2);
    controller.install_recent(Vec::new(), config.path().to_path_buf());

    controller.set_vram_cap("1GiB");
    assert_eq!(controller.performance_view().note, Text::plain(""));
    assert_eq!(
        controller.job_request_for(0).unwrap().max_vram,
        Some(1 << 30),
        "an edit before the cap settles reaches the next run"
    );

    let (lazy, _) = focusforge_gpu::harness::align_backend_for(
        focusforge_core::align::PyramidalEcc.id(),
        false,
        None,
        |_| {},
    );
    assert!(lazy.is_some());
    assert!(focusforge_gpu::harness::vram_cap_settled());
    assert!(focusforge_gpu::harness::settled_backend().is_none());

    controller.set_vram_cap("2GiB");
    assert_eq!(
        controller.performance_view().note,
        Text::new(TextKey::VramAfterRestart)
    );
    assert_eq!(
        performance_settings::load(config.path()).max_vram_bytes(),
        Some(2 << 30),
        "the edit is saved for the next launch"
    );

    controller.set_vram_cap("8G");
    let view = controller.performance_view();
    assert_eq!(
        (view.vram_cap.text.as_str(), view.vram_cap.invalid),
        ("8G", true)
    );
    assert_eq!(
        performance_settings::load(config.path()).max_vram_bytes(),
        Some(2 << 30),
        "text that does not parse leaves the stored cap"
    );
}

const SIBLING_TABLE: &str = "# my notes\n[recent]\nentries = [] # none yet\n\n";

/// Points `controller` at a fresh config directory whose settings file holds
/// only a hand-edited table beside the one the Performance tab writes.
fn install_hand_edited_settings(controller: &mut AppController) -> tempfile::TempDir {
    let config = tempfile::tempdir().unwrap();
    fs::write(config.path().join("settings.toml"), SIBLING_TABLE).unwrap();
    controller.install_recent(Vec::new(), config.path().to_path_buf());
    config
}

fn settings_text(config: &tempfile::TempDir) -> String {
    fs::read_to_string(config.path().join("settings.toml")).unwrap()
}

/// `settings.toml` lines of the form `<key> = ...`.
fn settings_lines<'a>(text: &'a str, key: &str) -> Vec<&'a str> {
    text.lines().filter(|line| line.starts_with(key)).collect()
}

#[test]
fn host_cap_row_shows_the_default_then_the_committed_cap() {
    use performance_settings::CapUnit;

    let mut controller = scratch_controller("host_cap_row");
    open_mantis64_tab(&mut controller, "host_cap_row", 2);
    let config = install_hand_edited_settings(&mut controller);
    let before = settings_text(&config);

    let row = controller.performance_view().host_cap;
    assert_budget_default(&row);
    assert_eq!(row.limit, Text::plain(""));
    assert_eq!(
        settings_text(&config),
        before,
        "showing the default saves nothing"
    );
    assert_eq!(controller.job_request_for(0).unwrap().max_host_memory, None);

    controller.set_host_cap_unit("MiB");
    controller.edit_host_memory_cap("512");
    controller.commit_cap_drafts();
    let row = controller.performance_view().host_cap;
    assert_eq!((row.text.as_str(), row.unit), ("512", CapUnit::Mib));
    assert_eq!(row.limit, Text::plain(""));
    assert!(!row.invalid);
    assert_eq!(
        controller.job_request_for(0).unwrap().max_host_memory,
        Some(512 << 20)
    );
    let saved = settings_text(&config);
    assert!(saved.starts_with(SIBLING_TABLE), "{saved:?}");
    assert_eq!(
        settings_lines(&saved, "max-host-memory"),
        ["max-host-memory = \"512MiB\""]
    );

    controller.edit_host_memory_cap("100");
    let row = controller.performance_view().host_cap;
    assert_eq!(row.text, "512", "an unconfirmed number changes nothing");
    assert_eq!(settings_text(&config), saved);

    assert_eq!(
        performance_settings::load(config.path()).max_host_memory_bytes(),
        Some(512 << 20)
    );
}

#[test]
fn host_cap_over_the_maximum_shows_the_limit_and_stores_no_cap() {
    use focusforge_gui::SettingsSection;

    let mut controller = scratch_controller("host_cap_limit");
    let config = install_hand_edited_settings(&mut controller);
    controller.set_host_memory_cap("200MiB");
    assert_eq!(
        performance_settings::load(config.path()).max_host_memory_bytes(),
        Some(200 << 20)
    );
    let over_the_maximum = |controller: &mut AppController| {
        controller.edit_host_memory_cap("1000000");
        controller.set_host_cap_unit("GiB");
        controller.performance_view().host_cap
    };

    let row = over_the_maximum(&mut controller);
    assert_eq!(
        performance_settings::load(config.path()).max_host_memory_bytes(),
        None,
        "a number above the maximum stores no cap"
    );
    assert!(settings_lines(&settings_text(&config), "max-host-memory").is_empty());
    assert!(settings_text(&config).starts_with(SIBLING_TABLE));
    assert_budget_default(&row);
    assert_ne!(
        row.text, "1000000",
        "the field shows the default, not the typed digits"
    );
    assert_eq!(row.limit.key, TextKey::MemoryMaxPossible, "{:?}", row.limit);
    let named = &row.limit.values[0];
    assert!(
        named.ends_with(" MiB") || named.ends_with(" GiB"),
        "the maximum is in format_bytes form: {named:?}"
    );

    controller.edit_host_memory_cap("200");
    controller.set_host_cap_unit("MiB");
    let row = controller.performance_view().host_cap;
    assert_eq!(
        row.limit,
        Text::plain(""),
        "the next commit clears the line"
    );
    assert_eq!(
        performance_settings::load(config.path()).max_host_memory_bytes(),
        Some(200 << 20)
    );

    assert_ne!(over_the_maximum(&mut controller).limit, Text::plain(""));
    controller.select_settings_section(SettingsSection::About);
    assert_eq!(
        controller.performance_view().host_cap.limit,
        Text::plain("")
    );

    assert_ne!(over_the_maximum(&mut controller).limit, Text::plain(""));
    controller.close_settings();
    assert_eq!(
        controller.performance_view().host_cap.limit,
        Text::plain("")
    );
}

#[test]
fn vram_cap_row_mirrors_the_host_row() {
    if common::ran_in_child("controller::vram_cap_row_mirrors_the_host_row") {
        return;
    }
    use performance_settings::CapUnit;

    let mut controller = scratch_controller("vram_cap_row");
    let config = install_hand_edited_settings(&mut controller);
    let vram = |controller: &AppController| {
        let row = controller.performance_view().vram_cap;
        (row.text, row.unit, row.limit)
    };
    assert!(focusforge_gpu::harness::settled_backend().is_none());
    let row = controller.performance_view().vram_cap;
    assert_eq!(row.text, "");
    assert_eq!(row.placeholder, Text::new(TextKey::VramNotProbed));
    assert!(row.enabled && !row.invalid);

    controller.edit_vram_cap("8");
    controller.commit_cap_drafts();
    assert_eq!(
        vram(&controller),
        ("8".into(), CapUnit::Gib, Text::plain(""))
    );
    assert_eq!(
        settings_lines(&settings_text(&config), "max-vram"),
        ["max-vram = \"8GiB\""]
    );

    controller.set_vram_cap_unit("MiB");
    assert_eq!(
        vram(&controller),
        ("8".into(), CapUnit::Mib, Text::plain(""))
    );
    assert_eq!(
        settings_lines(&settings_text(&config), "max-vram"),
        ["max-vram = \"8MiB\""],
        "a unit change commits at once with the number as shown"
    );

    controller.edit_vram_cap("1000000");
    controller.set_vram_cap_unit("GiB");
    assert_eq!(
        vram(&controller),
        ("1000000".into(), CapUnit::Gib, Text::plain("")),
        "no maximum is known before a probe, so nothing is clamped"
    );
    assert_eq!(
        performance_settings::load(config.path()).max_vram_bytes(),
        Some(1_000_000 << 30)
    );

    controller.edit_vram_cap("");
    controller.commit_cap_drafts();
    controller.set_vram_cap_unit("MiB");
    assert_eq!(
        vram(&controller),
        (String::new(), CapUnit::Mib, Text::plain("")),
        "an empty number keeps the unit picked beside it"
    );
    assert_eq!(
        performance_settings::load(config.path()).max_vram_bytes(),
        None
    );
    assert!(settings_text(&config).starts_with(SIBLING_TABLE));
}

#[test]
fn cap_row_commits_only_on_confirm() {
    fn host_row(controller: &AppController) -> performance_settings::CapField {
        controller.performance_view().host_cap
    }
    fn vram_row(controller: &AppController) -> performance_settings::CapField {
        controller.performance_view().vram_cap
    }
    type Rows = (
        &'static str,
        fn(&mut AppController, &str),
        fn(&mut AppController, &str),
        fn(&AppController) -> performance_settings::CapField,
    );
    let rows: [Rows; 2] = [
        (
            "max-host-memory",
            AppController::edit_host_memory_cap,
            AppController::set_host_cap_unit,
            host_row,
        ),
        (
            "max-vram",
            AppController::edit_vram_cap,
            AppController::set_vram_cap_unit,
            vram_row,
        ),
    ];

    for (key, edit, pick_unit, row) in rows {
        let mut controller = scratch_controller(&format!("cap_row_{key}"));
        let config = install_hand_edited_settings(&mut controller);
        pick_unit(&mut controller, "MiB");
        let before = settings_text(&config);
        let shown = row(&controller);
        assert!(before.starts_with(SIBLING_TABLE), "{key}: {before:?}");

        for draft in ["5", "51", "512"] {
            edit(&mut controller, draft);
            assert_eq!(
                settings_text(&config),
                before,
                "{key}: draft {draft:?} saved"
            );
            assert_eq!(
                row(&controller).text,
                shown.text,
                "{key}: draft {draft:?} shown"
            );
        }

        controller.commit_cap_drafts();
        let committed = settings_text(&config);
        assert_eq!(
            settings_lines(&committed, key),
            [format!("{key} = \"512MiB\"")],
            "{key}"
        );
        assert!(committed.starts_with(SIBLING_TABLE), "{key}: {committed:?}");
        assert_eq!(row(&controller).text, "512", "{key}");

        controller.commit_cap_drafts();
        assert_eq!(
            settings_text(&config),
            committed,
            "{key}: a second commit changes nothing"
        );

        edit(&mut controller, "0");
        controller.commit_cap_drafts();
        assert_eq!(settings_text(&config), committed, "{key}: zero is refused");
        assert!(
            row(&controller).invalid,
            "{key}: zero marks the row invalid"
        );

        edit(&mut controller, "");
        controller.commit_cap_drafts();
        let cleared = settings_text(&config);
        assert!(
            settings_lines(&cleared, key).is_empty(),
            "{key}: {cleared:?}"
        );
        assert!(cleared.starts_with(SIBLING_TABLE), "{key}: {cleared:?}");
        assert!(!row(&controller).invalid, "{key}");
    }
}

#[test]
fn cap_drafts_commit_when_settings_close_or_the_section_changes() {
    use focusforge_gui::SettingsSection;

    let mut controller = scratch_controller("cap_drafts_leave");
    let config = install_hand_edited_settings(&mut controller);
    controller.set_host_cap_unit("MiB");
    controller.set_vram_cap_unit("MiB");

    controller.edit_host_memory_cap("200");
    controller.close_settings();
    assert_eq!(
        performance_settings::load(config.path()).max_host_memory_bytes(),
        Some(200 << 20),
        "closing commits the host number"
    );

    controller.edit_vram_cap("512");
    controller.select_settings_section(SettingsSection::About);
    assert_eq!(
        performance_settings::load(config.path()).max_vram_bytes(),
        Some(512 << 20),
        "a section change commits the VRAM number"
    );
    assert_eq!(
        settings_lines(&settings_text(&config), "max-vram"),
        ["max-vram = \"512MiB\""]
    );
}

use focusforge_gui::window_language::Language;
use focusforge_gui::{StoragePath, StorageTone, StorageView, scratch_root_in, storage_view};
use focusforge_gui::{appearance_settings, input_config};

/// A `<root>/focusforge`-shaped config and data directory pair under `root`.
fn storage_dirs(root: &Path) -> (PathBuf, PathBuf) {
    (root.join("config/focusforge"), root.join("data/focusforge"))
}

#[test]
fn storage_view_shows_the_four_locations() {
    let root = tempfile::tempdir().unwrap();
    let (config, data) = storage_dirs(root.path());
    fs::create_dir_all(&config).unwrap();
    fs::write(config.join("settings.toml"), "").unwrap();
    fs::create_dir_all(data.join("logs")).unwrap();
    let scratch = data.join("scratch");

    let view = storage_view(
        Some(&config),
        Some(&focusforge_diagnostics::log_dir(&data)),
        Some(&focusforge_diagnostics::crash_dir(&data)),
        &scratch,
        None,
    );
    let shown = |row: &StoragePath| (row.path.clone(), row.missing, row.available);
    assert_eq!(
        shown(&view.settings_file),
        (
            config.join("settings.toml").display().to_string(),
            false,
            true
        )
    );
    assert_eq!(
        shown(&view.logs),
        (data.join("logs").display().to_string(), false, true)
    );
    assert_eq!(
        shown(&view.crashes),
        (data.join("crashes").display().to_string(), true, true),
        "an absent directory is marked missing"
    );
    assert_eq!(
        shown(&view.scratch),
        (scratch.display().to_string(), true, true)
    );

    // Other directories give other rows: nothing is remembered between calls.
    let (config2, data2) = storage_dirs(&root.path().join("second"));
    let view2 = storage_view(
        Some(&config2),
        Some(&focusforge_diagnostics::log_dir(&data2)),
        Some(&focusforge_diagnostics::crash_dir(&data2)),
        &data2.join("scratch"),
        None,
    );
    assert_eq!(
        view2.settings_file.path,
        config2.join("settings.toml").display().to_string()
    );
    assert_eq!(view2.logs.path, data2.join("logs").display().to_string());
    assert!(view2.logs.missing && view2.settings_file.missing);
}

#[test]
fn storage_view_takes_its_rows_from_the_installed_directories() {
    let root = tempfile::tempdir().unwrap();
    let (config, data) = storage_dirs(&root.path().join("installed-marker"));
    let mut controller = AppController::new();
    controller.install_recent(Vec::new(), config.clone());
    controller.set_diagnostics_dirs(Some(data.clone()));
    controller.set_scratch_root_for_test(data.join("scratch"));

    let view = controller.storage_view();
    for (row, leaf) in [
        (&view.settings_file, "settings.toml"),
        (&view.logs, "logs"),
        (&view.crashes, "crashes"),
        (&view.scratch, "scratch"),
    ] {
        assert!(row.available, "{leaf} resolved");
        assert!(
            row.path.contains("installed-marker") && row.path.ends_with(leaf),
            "{leaf} row shows {:?}",
            row.path
        );
    }
}

/// A `focusforge-data` folder beside the executables in a fresh temporary
/// directory, and the configuration and data directories it resolves to.
fn portable_dirs() -> (tempfile::TempDir, PathBuf, PathBuf, PathBuf) {
    let temp = tempfile::tempdir().unwrap();
    let apps = temp.path().join("Focus Forge ü");
    fs::create_dir_all(apps.join("focusforge-data")).unwrap();
    let root = focusforge_diagnostics::portable_root_in(&apps).expect("portable mode is on");
    let config = focusforge_diagnostics::config_dir_in(None, Some(&root)).unwrap();
    let data = focusforge_diagnostics::data_dir_in(None, Some(&root)).unwrap();
    (temp, root, config, data)
}

#[test]
fn portable_locations_are_all_inside_focusforge_data() {
    let (temp, root, config, data) = portable_dirs();
    let profile = temp.path().join("profile/focusforge");
    fs::create_dir_all(&profile).unwrap();
    let decoy = "[appearance]\npresentation = \"grid\"\n";
    fs::write(profile.join("settings.toml"), decoy).unwrap();

    let scratch = scratch_root_in(Some(&data), true, None).0;
    let view = storage_view(
        Some(&config),
        Some(&focusforge_diagnostics::log_dir(&data)),
        Some(&focusforge_diagnostics::crash_dir(&data)),
        &scratch,
        None,
    );
    for (row, path) in [
        (&view.settings_file, root.join("config/settings.toml")),
        (&view.logs, root.join("data/logs")),
        (&view.crashes, root.join("data/crashes")),
        (&view.scratch, root.join("data/scratch")),
    ] {
        // As paths: Windows keeps the `/` of the joined literals.
        assert_eq!(std::path::Path::new(&row.path), path);
    }
    assert_eq!(
        focusforge_capture_backends::rig::profile_dir(Some(&config)),
        Some(root.join("config/capture-profiles"))
    );
    assert_eq!(
        focusforge_capture_backends::rig::drivers_list(Some(&config)),
        Some(root.join("config/capture-drivers.toml"))
    );

    assert_eq!(
        appearance_settings::load(&config),
        AppearanceSettings::default()
    );
    let changed = AppearanceSettings {
        reduce_motion: !AppearanceSettings::default().reduce_motion,
        ..AppearanceSettings::default()
    };
    appearance_settings::save(&config, changed, Language::System).unwrap();
    assert_eq!(appearance_settings::load(&config), changed);
    assert_eq!(
        fs::read_to_string(profile.join("settings.toml")).unwrap(),
        decoy
    );
}

#[test]
fn portable_scratch_is_created_only_in_portable_mode() {
    let (_temp, _root, _config, data) = portable_dirs();
    assert_eq!(
        scratch_root_in(Some(&data), false, None),
        (data.join("scratch"), None)
    );
    assert!(!data.exists(), "nothing is created outside portable mode");
    assert_eq!(
        scratch_root_in(None, false, None),
        (std::env::temp_dir().join("focusforge-scratch"), None)
    );
    assert_eq!(
        scratch_root_in(Some(&data), true, None),
        (data.join("scratch"), None)
    );
    let left = fs::read_dir(data.join("scratch")).expect("portable mode creates it");
    assert_eq!(left.count(), 0, "the write check leaves nothing behind");
}

#[test]
fn portable_folder_that_cannot_be_written_leaves_settings_unsaved() {
    // A folder first seen read-only, and one used before it became so.
    for used_before in [false, true] {
        let (_temp, root, config, data) = portable_dirs();
        let changed = AppearanceSettings {
            reduce_motion: !AppearanceSettings::default().reduce_motion,
            ..AppearanceSettings::default()
        };
        let mut paths = vec![root.clone()];
        if used_before {
            appearance_settings::save(&config, changed, Language::System).unwrap();
            fs::create_dir_all(data.join("scratch")).unwrap();
            paths.extend([
                config.join("settings.toml"),
                config.clone(),
                data.clone(),
                data.join("scratch"),
            ]);
        }
        let writable: Vec<_> = paths
            .iter()
            .map(|path| (path, fs::metadata(path).unwrap().permissions()))
            .collect();
        for (path, permissions) in &writable {
            let mut read_only = permissions.clone();
            read_only.set_readonly(true);
            fs::set_permissions(path, read_only).unwrap();
        }
        let restore = || {
            for (path, permissions) in &writable {
                fs::set_permissions(path, permissions.clone()).unwrap();
            }
        };

        if fs::write(root.join("probe"), b"").is_ok() {
            restore();
            eprintln!("skipped: this user can write into a read-only folder");
            return;
        }
        let loaded = appearance_settings::load(&config);
        let written = input_config::write_defaults(&config);
        let scratch = scratch_root_in(Some(&data), true, None).0;
        restore();

        let expected = if used_before {
            changed
        } else {
            AppearanceSettings::default()
        };
        assert_eq!(loaded, expected, "used before: {used_before}");
        assert!(
            matches!(
                &written,
                Err(input_config::ConfigError::CouldNotWrite { path, .. })
                    if *path == config.join("settings.toml")
            ),
            "used before: {used_before}: {written:?}"
        );
        assert_eq!(
            scratch,
            std::env::temp_dir().join("focusforge-scratch"),
            "used before: {used_before}"
        );
    }
}

/// A path that can be neither created nor written, for any user: below a
/// regular file.
fn blocked_folder(base: &Path) -> PathBuf {
    let file = base.join("not-a-folder");
    fs::write(&file, b"").unwrap();
    file.join("work")
}

// tier: synthetic; layer: GUI controller
#[test]
fn scratch_root_uses_a_writable_configured_folder_as_given() {
    let (temp, _root, _config, data) = portable_dirs();
    let existing = temp.path().join("existing work");
    fs::create_dir_all(&existing).unwrap();
    let missing = temp.path().join("one/two/work");
    for portable in [false, true] {
        for configured in [&existing, &missing] {
            assert_eq!(
                scratch_root_in(Some(&data), portable, Some(configured)),
                (configured.clone(), None),
                "portable {portable}: {configured:?}"
            );
            assert!(configured.is_dir(), "the write check creates it");
            let left = fs::read_dir(configured).unwrap();
            assert_eq!(left.count(), 0, "and leaves nothing behind");
        }
    }
    assert!(!data.exists(), "the default folder stays untouched");
}

// tier: synthetic; layer: GUI controller
#[test]
fn scratch_root_returns_a_refused_configured_folder_and_falls_back() {
    let (temp, _root, _config, data) = portable_dirs();
    let blocked = blocked_folder(temp.path());
    for portable in [false, true] {
        assert_eq!(
            scratch_root_in(Some(&data), portable, Some(&blocked)),
            (data.join("scratch"), Some(blocked.clone())),
            "portable {portable}"
        );
    }
    assert_eq!(
        scratch_root_in(None, false, Some(&blocked)),
        (
            std::env::temp_dir().join("focusforge-scratch"),
            Some(blocked)
        ),
        "without a data directory"
    );
}

/// How the Storage view writes `path`: a leading home folder as `~`.
fn shown(path: &Path) -> String {
    let home = directories::BaseDirs::new().map(|dirs| dirs.home_dir().to_path_buf());
    storage_view(None, None, None, path, home.as_deref())
        .scratch
        .path
}

/// Saves `folder` (and the optional pending clear) as the `[storage]`
/// setting under `config`.
fn save_storage(config: &Path, folder: &Path, clear: Option<&Path>) {
    focusforge_gui::storage_settings::update(config, |table| {
        table.working = focusforge_gui::storage_settings::FolderSetting {
            folder: Some(folder.to_path_buf()),
            clear: clear.map(Path::to_path_buf),
        };
    })
    .unwrap();
}

fn startup_warnings(
    controller: &AppController,
) -> Vec<focusforge_gui::notifications::Notification> {
    controller
        .notifications()
        .iter()
        .filter(|n| n.source == focusforge_gui::notifications::Source::Startup)
        .cloned()
        .collect()
}

// tier: synthetic; layer: GUI controller
#[test]
fn scratch_root_at_start_is_the_saved_folder_unless_the_data_dir_is_pinned() {
    let (temp, _root, config, data) = portable_dirs();
    let saved = temp.path().join("saved/work");
    save_storage(&config, &saved, None);
    for portable in [false, true] {
        let mut controller = AppController::new();
        controller.install_working_folder_in(Some(&config), Some(&data), portable, false);
        assert_eq!(
            controller.storage_view().scratch.path,
            shown(&saved),
            "portable {portable}: the saved folder wins over the data dir"
        );
        assert!(startup_warnings(&controller).is_empty());
    }

    let mut pinned = AppController::new();
    pinned.install_working_folder_in(Some(&config), Some(&data), false, true);
    assert_eq!(
        pinned.storage_view().scratch.path,
        shown(&data.join("scratch")),
        "FOCUSFORGE_DATA_DIR wins over the setting"
    );
    assert!(
        startup_warnings(&pinned).is_empty(),
        "an ignored setting is not an unusable one"
    );

    let mut unset = AppController::new();
    let other_config = temp.path().join("other-config");
    unset.install_working_folder_in(Some(&other_config), Some(&data), false, false);
    assert_eq!(
        unset.storage_view().scratch.path,
        shown(&data.join("scratch"))
    );
}

// tier: synthetic; layer: GUI controller
#[test]
fn working_folder_unusable_at_start() {
    let (temp, _root, config, data) = portable_dirs();
    for (name, other_data) in [("first", data), ("second", temp.path().join("other-data"))] {
        let base = temp.path().join(name);
        fs::create_dir_all(&base).unwrap();
        let saved = blocked_folder(&base);
        let old = temp.path().join("old");
        save_storage(&config, &saved, Some(&old));

        let mut controller = AppController::new();
        controller.install_recent(Vec::new(), config.clone());
        controller.install_working_folder_in(Some(&config), Some(&other_data), false, false);
        let fallback = other_data.join("scratch");
        assert_eq!(
            controller.storage_view().scratch.path,
            shown(&fallback),
            "{name}: runs on the default folder"
        );
        let warnings = startup_warnings(&controller);
        assert_eq!(warnings.len(), 1, "{name}: one record");
        let record = &warnings[0];
        assert_eq!(record.kind, focusforge_gui::notifications::Kind::Warning);
        assert_eq!(english(&record.title), "Working folder not available");
        assert_eq!(
            record.action,
            Some(focusforge_gui::notifications::NotificationAction::ChangeFolder),
            "{name}: the warning offers to change the folder"
        );
        assert_eq!(
            english(&record.message),
            format!(
                "FocusForge could not use {} and works in {} for now. No files were deleted.",
                saved.display(),
                fallback.display()
            ),
            "{name}"
        );
        assert!(old.parent().unwrap().exists() && saved.parent().unwrap().is_file());

        controller.run_pending_clear();
        assert_eq!(
            focusforge_gui::storage_settings::load(&config)
                .working
                .clear,
            None,
            "{name}: the pending clear is dropped, not kept for a later start"
        );
        assert_eq!(
            startup_warnings(&controller).len(),
            1,
            "{name}: and raises no second record"
        );
    }
}

const PER_PROCESS_STORES: [&str; 4] = ["developed", "views", "live", "peaking"];
const OTHER_STORES: [&str; 5] = ["held", "sources", "planes", "projects", "stage-cache"];

/// `<base>/old`: every named store, a directory of an ended process in each
/// per-process store, a foreign file and a foreign directory.
fn old_working_folder(base: &Path) -> PathBuf {
    let old = base.join("old");
    for store in PER_PROCESS_STORES {
        let ended = format!("focusforge-{}-0", u32::MAX);
        fs::create_dir_all(old.join(store).join(ended)).unwrap();
    }
    for store in OTHER_STORES {
        fs::create_dir_all(old.join(store).join("entry")).unwrap();
        fs::write(old.join(store).join("entry/data.bin"), b"data").unwrap();
    }
    fs::write(old.join("notes.txt"), b"mine").unwrap();
    fs::create_dir_all(old.join("mine")).unwrap();
    fs::write(old.join("mine/keep.txt"), b"mine").unwrap();
    old
}

/// Starts a controller whose `[storage]` names `saved` and a pending clear of
/// `clear`; `pinned` stands for `FOCUSFORGE_DATA_DIR` being set.
fn start_with_pending_clear(
    base: &Path,
    saved: &Path,
    clear: &Path,
    pinned: bool,
) -> (AppController, PathBuf) {
    let (config, data) = (base.join("config"), base.join("data"));
    fs::create_dir_all(&config).unwrap();
    save_storage(&config, saved, Some(clear));
    let mut controller = AppController::new();
    controller.install_recent(Vec::new(), config.clone());
    controller.install_working_folder_in(Some(&config), Some(&data), false, pinned);
    (controller, config)
}

// tier: synthetic; layer: GUI controller
#[test]
fn pending_clear_is_dropped_from_the_folder_it_was_read_from() {
    let base = tempfile::tempdir().unwrap();
    let (config, data) = (base.path().join("config"), base.path().join("data"));
    fs::create_dir_all(&config).unwrap();
    let (saved, old) = (base.path().join("new"), base.path().join("old"));
    save_storage(&config, &saved, Some(&old));
    let mut controller = AppController::new();
    controller.install_working_folder_in(Some(&config), Some(&data), false, false);

    controller.run_pending_clear();

    let after = focusforge_gui::storage_settings::load(&config).working;
    assert_eq!(after.clear, None, "the spent clear leaves settings.toml");
    assert_eq!(after.folder, Some(saved), "the folder setting stays");
}

fn names_in(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

fn assert_nothing_deleted(old: &Path) {
    for store in PER_PROCESS_STORES.iter().chain(&OTHER_STORES) {
        assert!(old.join(store).is_dir(), "{store} stays");
    }
    assert!(
        old.join("developed")
            .join(format!("focusforge-{}-0", u32::MAX))
            .is_dir()
    );
}

// tier: synthetic; layer: GUI controller
#[test]
fn working_folder_clear_at_start_removes_the_named_stores_and_drops_the_key() {
    let base = tempfile::tempdir().unwrap();
    let old = old_working_folder(base.path());
    let saved = base.path().join("new");
    let (mut controller, config) = start_with_pending_clear(base.path(), &saved, &old, false);
    controller.run_pending_clear();

    assert_eq!(
        names_in(&old),
        ["mine", "notes.txt"],
        "only the named stores go"
    );
    assert!(old.join("mine/keep.txt").is_file());
    assert!(old.is_dir(), "the folder itself stays");
    assert!(
        startup_warnings(&controller).is_empty(),
        "a clean clear says nothing"
    );
    let setting = focusforge_gui::storage_settings::load(&config).working;
    assert_eq!(setting.folder, Some(saved), "the folder stays saved");
    assert_eq!(setting.clear, None, "the pending clear is spent");
    let view = controller.storage_view();
    assert!(
        !view.row(StorageFolder::Working).pending,
        "and no line waits for it"
    );
}

// tier: synthetic; layer: GUI controller
#[test]
fn working_folder_clear_at_start_stops_at_a_live_process_and_says_so() {
    let base = tempfile::tempdir().unwrap();
    let old = old_working_folder(base.path());
    let live = old
        .join("developed")
        .join(format!("focusforge-{}-0", std::process::id()));
    fs::create_dir_all(&live).unwrap();
    let saved = base.path().join("new");
    let (mut controller, config) = start_with_pending_clear(base.path(), &saved, &old, false);
    controller.run_pending_clear();

    assert!(live.is_dir(), "the live process's store stays");
    assert!(
        !old.join("developed")
            .join(format!("focusforge-{}-0", u32::MAX))
            .exists(),
        "an ended process's store goes first"
    );
    for store in OTHER_STORES {
        assert!(
            old.join(store).is_dir(),
            "{store} waits for the live window"
        );
    }
    let warnings = startup_warnings(&controller);
    assert_eq!(warnings.len(), 1);
    assert_eq!(
        warnings[0].kind,
        focusforge_gui::notifications::Kind::Warning
    );
    assert_eq!(english(&warnings[0].title), "Old files not fully deleted");
    assert_eq!(
        english(&warnings[0].message),
        format!(
            "Some files in {} could not be deleted. You can delete them yourself.",
            old.display()
        )
    );
    assert_eq!(
        warnings[0].action,
        Some(focusforge_gui::notifications::NotificationAction::ChangeFolder)
    );
    assert_eq!(
        focusforge_gui::storage_settings::load(&config)
            .working
            .clear,
        None,
        "the key is dropped all the same"
    );
}

// tier: synthetic; layer: GUI controller
#[cfg(unix)]
#[test]
fn working_folder_clear_at_start_reports_a_store_it_cannot_remove() {
    use std::os::unix::fs::PermissionsExt;
    let base = tempfile::tempdir().unwrap();
    let old = old_working_folder(base.path());
    let held = old.join("held");
    fs::set_permissions(&held, fs::Permissions::from_mode(0o555)).unwrap();
    let restore = || fs::set_permissions(&held, fs::Permissions::from_mode(0o755)).unwrap();
    if fs::write(held.join("probe"), b"").is_ok() {
        restore();
        eprintln!("skipped: this user can write into a read-only directory");
        return;
    }
    let saved = base.path().join("new");
    let (mut controller, config) = start_with_pending_clear(base.path(), &saved, &old, false);
    controller.run_pending_clear();
    restore();

    assert!(held.join("entry").is_dir(), "the store that failed stays");
    for store in ["sources", "planes", "projects", "stage-cache"] {
        assert!(!old.join(store).exists(), "{store} still goes");
    }
    let warnings = startup_warnings(&controller);
    assert_eq!(warnings.len(), 1);
    assert_eq!(english(&warnings[0].title), "Old files not fully deleted");
    assert_eq!(
        focusforge_gui::storage_settings::load(&config)
            .working
            .clear,
        None
    );
}

// tier: synthetic; layer: GUI controller
#[test]
fn working_folder_clear_at_start_deletes_nothing_when_the_saved_folder_is_not_in_use() {
    let base = tempfile::tempdir().unwrap();
    let old = old_working_folder(base.path());

    // The saved folder was refused at start.
    let blocked = blocked_folder(base.path());
    let (mut refused, config) = start_with_pending_clear(base.path(), &blocked, &old, false);
    refused.run_pending_clear();
    assert_nothing_deleted(&old);
    assert_eq!(
        startup_warnings(&refused).len(),
        1,
        "only the unavailable-folder warning"
    );
    assert_eq!(
        english(&startup_warnings(&refused)[0].title),
        "Working folder not available"
    );
    assert_eq!(
        focusforge_gui::storage_settings::load(&config)
            .working
            .clear,
        None,
        "the pending clear is dropped"
    );

    // FOCUSFORGE_DATA_DIR overrides the saved folder.
    let saved = base.path().join("new");
    let (mut pinned, config) = start_with_pending_clear(base.path(), &saved, &old, true);
    pinned.run_pending_clear();
    assert_nothing_deleted(&old);
    assert!(startup_warnings(&pinned).is_empty());
    assert_eq!(
        focusforge_gui::storage_settings::load(&config)
            .working
            .clear,
        None
    );
}

// tier: synthetic; layer: GUI controller
#[test]
fn working_folder_clear_at_start_never_clears_the_folder_in_use() {
    let base = tempfile::tempdir().unwrap();
    let in_use = old_working_folder(base.path());
    let (mut controller, config) = start_with_pending_clear(base.path(), &in_use, &in_use, false);
    controller.run_pending_clear();
    assert_nothing_deleted(&in_use);
    assert!(startup_warnings(&controller).is_empty());
    assert_eq!(
        focusforge_gui::storage_settings::load(&config)
            .working
            .clear,
        None
    );
}

// tier: synthetic; layer: GUI controller
#[test]
fn working_folder_clear_at_start_without_a_pending_clear_changes_nothing() {
    let base = tempfile::tempdir().unwrap();
    let old = old_working_folder(base.path());
    let (config, data) = (base.path().join("config"), base.path().join("data"));
    fs::create_dir_all(&config).unwrap();
    let saved = base.path().join("new");
    focusforge_gui::storage_settings::update(&config, |table| {
        table.working = focusforge_gui::storage_settings::FolderSetting {
            folder: Some(saved),
            clear: None,
        };
    })
    .unwrap();
    let before = fs::read(config.join("settings.toml")).unwrap();
    let mut controller = AppController::new();
    controller.install_recent(Vec::new(), config.clone());
    controller.install_working_folder_in(Some(&config), Some(&data), false, false);
    controller.run_pending_clear();
    assert_nothing_deleted(&old);
    assert_eq!(fs::read(config.join("settings.toml")).unwrap(), before);
}

/// A controller started on `<base>/data/scratch` with `settings.toml` under
/// `<base>/config`, holding an `[appearance]` table beside whatever `[storage]`
/// the test saved first.
struct WorkingFolderRig {
    controller: AppController,
    config: PathBuf,
    root: PathBuf,
    base: PathBuf,
}

impl WorkingFolderRig {
    fn start(base: &Path, saved: Option<&Path>) -> Self {
        let (config, data) = (base.join("config"), base.join("data"));
        fs::create_dir_all(&config).unwrap();
        fs::write(
            config.join("settings.toml"),
            "[appearance]\nreduce_motion = true\n",
        )
        .unwrap();
        if let Some(saved) = saved {
            save_storage(&config, saved, None);
        }
        let mut controller = AppController::new();
        controller.install_recent(Vec::new(), config.clone());
        controller.install_working_folder_in(Some(&config), Some(&data), false, false);
        let root = saved.map_or_else(|| data.join("scratch"), Path::to_path_buf);
        assert_eq!(controller.storage_view().scratch.path, shown(&root));
        Self {
            controller,
            config,
            root,
            base: base.to_path_buf(),
        }
    }

    fn settings_bytes(&self) -> Vec<u8> {
        fs::read(self.config.join("settings.toml")).unwrap()
    }

    fn saved(&self) -> focusforge_gui::storage_settings::FolderSetting {
        focusforge_gui::storage_settings::load(&self.config).working
    }

    /// Types `path` into the field and commits it.
    fn type_and_commit(&mut self, path: &str) {
        self.controller.edit_folder(StorageFolder::Working, path);
        self.controller.commit_folder(StorageFolder::Working);
    }

    fn status(&self) -> (String, StorageTone) {
        let view = self.controller.storage_view();
        (
            english(&view.row(StorageFolder::Working).status),
            view.row(StorageFolder::Working).tone,
        )
    }
}

const KEEP_LINE: &str = "Used from the next start. The current folder's files stay.";
const DELETE_LINE: &str = "Used from the next start. The current folder's files are deleted then.";

// tier: synthetic; layer: GUI controller
#[test]
fn storage_working_folder_unchanged_commit_is_a_no_op_and_drops_a_pending_change() {
    let base = tempfile::tempdir().unwrap();
    let mut rig = WorkingFolderRig::start(base.path(), None);
    let before = rig.settings_bytes();
    let in_use = rig.root.display().to_string();
    for spelling in [
        in_use.clone(),
        format!("{in_use}{}", std::path::MAIN_SEPARATOR),
    ] {
        rig.type_and_commit(&spelling);
        let view = rig.controller.storage_view();
        assert!(view.dialog.is_none(), "{spelling}");
        assert_eq!(view.row(StorageFolder::Working).folder, in_use);
        assert!(!view.row(StorageFolder::Working).pending);
        assert_eq!(rig.settings_bytes(), before, "nothing is saved");
    }

    let target = rig.base.join("elsewhere");
    rig.type_and_commit(&target.display().to_string());
    rig.controller.confirm_folder(StorageFolder::Working, true);
    assert_eq!(rig.saved().folder, Some(target));
    assert!(
        rig.controller
            .storage_view()
            .row(StorageFolder::Working)
            .pending
    );
    rig.type_and_commit(&format!("{in_use}{}", std::path::MAIN_SEPARATOR));
    let view = rig.controller.storage_view();
    assert!(
        !view.row(StorageFolder::Working).pending,
        "the pending change is dropped"
    );
    assert_eq!(
        view.row(StorageFolder::Working).folder,
        in_use,
        "the field shows the folder in use"
    );
    assert_eq!(
        rig.saved(),
        focusforge_gui::storage_settings::FolderSetting::default(),
        "[storage] is back to its start values"
    );
}

// tier: synthetic; layer: GUI controller
#[test]
fn storage_working_folder_typed_and_picked_paths_reach_the_dialog_without_saving() {
    let base = tempfile::tempdir().unwrap();
    let mut rig = WorkingFolderRig::start(base.path(), None);
    let before = rig.settings_bytes();
    let typed = rig.base.join("typed");
    let picked = rig.base.join("picked");
    rig.type_and_commit(&format!("  {}  ", typed.display()));
    let dialog = rig.controller.storage_view().dialog.expect("typed");
    assert_eq!(dialog.context, typed.display().to_string());
    assert_eq!(rig.settings_bytes(), before, "typing saves nothing");
    rig.controller.cancel_folder(StorageFolder::Working);

    rig.controller
        .choose_folder(StorageFolder::Working, picked.clone());
    let view = rig.controller.storage_view();
    assert_eq!(
        view.dialog.clone().expect("picked").context,
        picked.display().to_string()
    );
    assert_eq!(
        view.row(StorageFolder::Working).folder,
        picked.display().to_string()
    );
    assert_eq!(rig.settings_bytes(), before, "picking saves nothing");
}

// tier: synthetic; layer: GUI controller
#[test]
fn storage_working_folder_keep_and_delete_save_their_keys_and_show_their_line() {
    let base = tempfile::tempdir().unwrap();
    let mut rig = WorkingFolderRig::start(base.path(), None);
    for (delete_old, line) in [(false, KEEP_LINE), (true, DELETE_LINE)] {
        let target = rig.base.join(format!("work-{delete_old}"));
        rig.type_and_commit(&target.display().to_string());
        rig.controller
            .confirm_folder(StorageFolder::Working, delete_old);
        let view = rig.controller.storage_view();
        assert!(view.dialog.is_none(), "the action closes the dialog");
        assert!(
            view.row(StorageFolder::Working).pending,
            "delete {delete_old}"
        );
        assert_eq!(
            view.row(StorageFolder::Working).folder,
            target.display().to_string()
        );
        assert_eq!(rig.status().0, line);
        assert_eq!(
            rig.saved(),
            focusforge_gui::storage_settings::FolderSetting {
                folder: Some(target),
                clear: delete_old.then(|| rig.root.clone()),
            }
        );
        assert_eq!(
            rig.controller.storage_view().scratch.path,
            shown(&rig.root),
            "the folder in use never changes in the session"
        );
    }
}

// tier: synthetic; layer: GUI controller
#[test]
fn storage_working_folder_undo_restores_the_start_values() {
    let base = tempfile::tempdir().unwrap();
    let saved = base.path().join("saved");
    for start in [None, Some(saved.as_path())] {
        let sub = base.path().join(if start.is_some() {
            "from-saved"
        } else {
            "from-unset"
        });
        let mut rig = WorkingFolderRig::start(&sub, start);
        let at_start = rig.saved();
        let target = sub.join("next");
        rig.type_and_commit(&target.display().to_string());
        rig.controller.confirm_folder(StorageFolder::Working, true);
        assert_ne!(rig.saved(), at_start);
        rig.controller.undo_folder(StorageFolder::Working);
        assert_eq!(rig.saved(), at_start, "start {start:?}");
        let view = rig.controller.storage_view();
        assert!(
            !view.row(StorageFolder::Working).pending
                && view.row(StorageFolder::Working).status == Text::plain("")
        );
        assert_eq!(
            view.row(StorageFolder::Working).folder,
            rig.root.display().to_string()
        );
    }
}

// tier: synthetic; layer: GUI controller
#[test]
fn storage_working_folder_cancel_saves_nothing_and_removes_what_the_check_created() {
    let base = tempfile::tempdir().unwrap();
    let mut rig = WorkingFolderRig::start(base.path(), None);
    let before = rig.settings_bytes();
    let existing = rig.base.join("existing");
    fs::create_dir_all(&existing).unwrap();
    for target in [existing.join("keep"), rig.base.join("new/deeper")] {
        rig.type_and_commit(&target.display().to_string());
        assert!(target.is_dir(), "the write check created it");
        rig.controller.cancel_folder(StorageFolder::Working);
        let view = rig.controller.storage_view();
        assert!(view.dialog.is_none());
        assert_eq!(
            view.row(StorageFolder::Working).folder,
            rig.root.display().to_string(),
            "the field is back"
        );
        assert_eq!(rig.settings_bytes(), before, "{target:?}");
        assert!(
            !target.exists(),
            "an empty folder the check made is removed"
        );
    }
    assert!(!rig.base.join("new").exists(), "and its new parent");
    assert!(existing.is_dir(), "a folder that was there stays");
}

// tier: synthetic; layer: GUI controller
#[test]
fn storage_working_folder_refused_paths_open_no_dialog_and_save_nothing() {
    let base = tempfile::tempdir().unwrap();
    let mut rig = WorkingFolderRig::start(base.path(), None);
    let before = rig.settings_bytes();
    let blocked = blocked_folder(&rig.base);
    let inside = rig.root.join("not/yet/there");
    for (typed, line) in [
        (
            "relative/dir".to_string(),
            "Type the full path of a folder.",
        ),
        (
            blocked.display().to_string(),
            "FocusForge cannot write to this folder.",
        ),
        (
            inside.display().to_string(),
            "This folder is inside the current working folder. Pick one outside it.",
        ),
    ] {
        rig.type_and_commit(&typed);
        let view = rig.controller.storage_view();
        assert!(view.dialog.is_none(), "{typed}");
        assert_eq!(
            rig.status(),
            (line.to_string(), StorageTone::Failure),
            "{typed}"
        );
        assert_eq!(rig.settings_bytes(), before, "{typed}");
        assert!(!view.row(StorageFolder::Working).pending);
    }
    assert!(
        !inside.exists(),
        "a refusal before the write check creates nothing"
    );

    let sibling = PathBuf::from(format!("{}2", rig.root.display()));
    rig.type_and_commit(&sibling.display().to_string());
    assert!(
        rig.controller.storage_view().dialog.is_some(),
        "a name that merely starts with the current folder's name passes"
    );
    assert_eq!(rig.status(), (String::new(), StorageTone::None));
}

// tier: synthetic; layer: GUI controller
#[test]
fn storage_working_folder_refused_write_saves_neither_key() {
    for delete_old in [false, true] {
        let base = tempfile::tempdir().unwrap();
        let mut rig = WorkingFolderRig::start(base.path(), None);
        let target = rig.base.join("fresh/work");
        rig.type_and_commit(&target.display().to_string());
        // A directory where the file belongs: the table cannot be written.
        fs::remove_file(rig.config.join("settings.toml")).unwrap();
        fs::create_dir(rig.config.join("settings.toml")).unwrap();
        rig.controller
            .confirm_folder(StorageFolder::Working, delete_old);
        let view = rig.controller.storage_view();
        assert!(view.dialog.is_none(), "delete {delete_old}");
        assert!(!view.row(StorageFolder::Working).pending);
        let (line, tone) = rig.status();
        assert!(line.starts_with("Couldn't save settings.toml"), "{line}");
        assert_eq!(tone, StorageTone::Failure);
        assert_eq!(
            rig.saved(),
            focusforge_gui::storage_settings::FolderSetting::default()
        );
        assert!(
            !rig.base.join("fresh").exists(),
            "the folders the check made go"
        );
        assert_eq!(rig.controller.storage_view().scratch.path, shown(&rig.root));
    }
}

/// The confirmation's body parts and info line for `target`, as the window
/// words them.
fn confirmation(rig: &mut WorkingFolderRig, target: &Path) -> (String, Vec<String>, String) {
    rig.type_and_commit(&target.display().to_string());
    let dialog = rig
        .controller
        .storage_view()
        .dialog
        .expect("a good path opens the confirmation");
    rig.controller.cancel_folder(StorageFolder::Working);
    (
        dialog.context,
        dialog.body.iter().map(english).collect(),
        english(&dialog.info),
    )
}

// tier: synthetic; layer: GUI view
#[test]
fn working_folder_confirm_names_the_folder_the_stores_and_the_free_space() {
    use focusforge_core::pipeline::VolumeSpace;

    let base = tempfile::tempdir().unwrap();
    let mut rig = WorkingFolderRig::start(base.path(), None);
    let (empty, holding) = (rig.base.join("empty"), rig.base.join("holding"));
    fs::create_dir_all(holding.join("held")).unwrap();
    fs::create_dir_all(&rig.root).unwrap();
    let in_use = rig.root.clone();
    let volumes = (empty.clone(), holding.clone());
    rig.controller
        .set_free_space_probe_for_test(Arc::new(move |path| {
            let (volume, free) = if path.starts_with(&in_use) || path.starts_with(&volumes.0) {
                ("system", 40_000_000_000)
            } else {
                ("other", 1_250_000_000)
            };
            Ok(VolumeSpace {
                volume: volume.into(),
                free,
            })
        }));

    let (context, body, info) = confirmation(&mut rig, &empty);
    assert_eq!(context, empty.display().to_string());
    assert_eq!(
        body.len(),
        1,
        "no stores there, no second sentence: {body:?}"
    );
    assert!(
        body[0].starts_with("FocusForge uses the new folder from the next start.")
            && body[0].ends_with("only files FocusForge made are deleted)."),
        "{body:?}"
    );
    assert_eq!(
        info,
        "Free space: 40.0 GB here, 40.0 GB in the current folder."
    );

    let (_, body, info) = confirmation(&mut rig, &holding);
    assert_eq!(
        body.last().map(String::as_str),
        Some("This folder already holds FocusForge working files. They will be used.")
    );
    assert_eq!(body.len(), 2);
    assert_eq!(
        info, "Free space: 1.2 GB here, 40.0 GB in the current folder.",
        "each folder is measured on its own volume"
    );

    rig.controller.set_free_space_probe_for_test(Arc::new(|_| {
        Err(std::io::ErrorKind::PermissionDenied.into())
    }));
    let (_, _, info) = confirmation(&mut rig, &empty);
    assert_eq!(info, "", "the line is hidden when a query fails");
}

#[test]
fn storage_view_without_directories() {
    let fallback = std::env::temp_dir().join("focusforge-scratch");
    let none = storage_view(None, None, None, &fallback, None);
    for row in [&none.settings_file, &none.logs, &none.crashes] {
        assert!(
            !row.available && row.path.is_empty() && !row.missing,
            "{row:?}"
        );
    }
    assert!(none.scratch.available);
    assert_eq!(none.scratch.path, fallback.display().to_string());

    let root = tempfile::tempdir().unwrap();
    let (config, data) = storage_dirs(root.path());
    let no_data = storage_view(Some(&config), None, None, &fallback, None);
    assert!(no_data.settings_file.available);
    assert!(!no_data.logs.available && !no_data.crashes.available);

    let no_config = storage_view(
        None,
        Some(&focusforge_diagnostics::log_dir(&data)),
        Some(&focusforge_diagnostics::crash_dir(&data)),
        &fallback,
        None,
    );
    assert!(!no_config.settings_file.available);
    assert!(no_config.logs.available && no_config.crashes.available);
}

#[test]
fn storage_view_abbreviates_the_home_directory() {
    // The test spells its paths with `/`; on Windows the view joins them with `\`.
    let home = Path::new("/home/someone");
    let config = home.join(".config/focusforge");
    let data = Path::new("/srv/data/focusforge");
    let scratch = home.join(".local/scratch");
    let view = storage_view(
        Some(&config),
        Some(&focusforge_diagnostics::log_dir(data)),
        Some(&focusforge_diagnostics::crash_dir(data)),
        &scratch,
        Some(home),
    );
    assert_eq!(
        view.settings_file.path.replace('\\', "/"),
        "~/.config/focusforge/settings.toml"
    );
    assert_eq!(view.scratch.path.replace('\\', "/"), "~/.local/scratch");
    assert_eq!(
        view.logs.path.replace('\\', "/"),
        "/srv/data/focusforge/logs",
        "a path outside the home directory stays absolute"
    );

    let sibling = storage_view(
        None,
        None,
        None,
        Path::new("/home/someone2/scratch"),
        Some(home),
    );
    assert_eq!(
        sibling.scratch.path.replace('\\', "/"),
        "/home/someone2/scratch",
        "a sibling directory sharing the home name's prefix is not under it"
    );
    let at_home = storage_view(None, None, None, home, Some(home));
    assert_eq!(at_home.scratch.path.replace('\\', "/"), "~");
}

/// Writes one stage-cache entry file under `<scratch>/stage-cache/<stage>/`.
fn seed_stage_entry(scratch: &Path, stage: &str, name: &str) {
    let dir = scratch.join("stage-cache").join(stage);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join(name), b"{}").unwrap();
}

/// A file in each scratch sibling the clear must leave alone.
fn seed_scratch_siblings(scratch: &Path) -> Vec<PathBuf> {
    ["resume", "projects", "planes"]
        .into_iter()
        .map(|dir| {
            let sentinel = scratch.join(dir).join("sentinel");
            fs::create_dir_all(sentinel.parent().unwrap()).unwrap();
            fs::write(&sentinel, b"keep").unwrap();
            sentinel
        })
        .collect()
}

fn storage_status(controller: &AppController) -> (String, StorageTone) {
    let view: StorageView = controller.storage_view();
    (english(&view.status), view.status_tone)
}

#[test]
fn storage_clear_removes_only_stage_entries() {
    let scratch = tempfile::tempdir().unwrap();
    let scratch = scratch.path();
    seed_stage_entry(scratch, "align", "0123456789abcdef.json");
    seed_stage_entry(scratch, "align", "fedcba9876543210.json");
    seed_stage_entry(scratch, "other", "00000000000000aa.json");
    let sentinels = seed_scratch_siblings(scratch);

    let mut controller = AppController::new();
    controller.set_scratch_root_for_test(scratch.to_path_buf());
    controller.clear_stage_cache();

    assert_eq!(
        storage_status(&controller),
        ("Cache cleared.".to_string(), StorageTone::Success)
    );
    assert!(
        fs::read_dir(scratch.join("stage-cache"))
            .unwrap()
            .next()
            .is_none(),
        "no stage entry directory is left"
    );
    for sentinel in &sentinels {
        assert!(sentinel.exists(), "{} was removed", sentinel.display());
    }

    seed_stage_entry(scratch, "align", "0123456789abcdef.json");
    controller.clear_stage_cache();
    assert_eq!(storage_status(&controller).0, "Cache cleared.");
}

#[test]
fn storage_clear_on_an_empty_scratch_root() {
    let scratch = tempfile::tempdir().unwrap();
    let mut controller = AppController::new();
    controller.set_scratch_root_for_test(scratch.path().to_path_buf());
    assert!(!scratch.path().join("stage-cache").exists());

    controller.clear_stage_cache();

    assert_eq!(
        storage_status(&controller),
        ("Cache cleared.".to_string(), StorageTone::Success)
    );
}

#[test]
fn storage_clear_is_refused_while_a_run_is_live() {
    let scratch = common::tree("storage_refused_scratch");
    let mut controller = AppController::new();
    controller.set_scratch_root_for_test(scratch.clone());
    seed_stage_entry(&scratch, "align", "0123456789abcdef.json");
    let sentinels = seed_scratch_siblings(&scratch);
    assert_eq!(
        storage_status(&controller),
        (String::new(), StorageTone::None),
        "nothing to report before any clear"
    );
    assert!(controller.storage_view().clear_enabled);

    open_mantis64_tab(&mut controller, "storage_refused_a", 2);
    open_mantis64_tab(&mut controller, "storage_refused_b", 2);
    controller.select_project(0);
    assert!(controller.start_fuse());
    controller.select_project(1);
    assert!(!controller.job_running(), "the front tab holds no run");
    assert!(controller.any_job_running(), "a background tab does");

    let view = controller.storage_view();
    assert!(!view.clear_enabled);
    assert_eq!(
        (english(&view.status).as_str(), view.status_tone),
        ("Not while fusing.", StorageTone::Warning)
    );
    controller.clear_stage_cache();
    assert!(
        scratch
            .join("stage-cache/align/0123456789abcdef.json")
            .exists(),
        "the refused call removed an entry"
    );
    for sentinel in &sentinels {
        assert!(sentinel.exists());
    }
    assert_eq!(
        controller.storage_view().status_tone,
        StorageTone::Warning,
        "a refused call reports no result"
    );

    settle_all(&mut controller);
    let view = controller.storage_view();
    assert!(view.clear_enabled, "the button is enabled again");
    assert_eq!(
        (english(&view.status).as_str(), view.status_tone),
        ("", StorageTone::None)
    );
}

#[cfg(unix)]
#[test]
fn storage_clear_failure_is_the_status_line() {
    use std::os::unix::fs::PermissionsExt;

    /// Restores the directory's write bit so the temp dir can be removed
    /// even when an assertion fails.
    struct Restore(PathBuf);
    impl Drop for Restore {
        fn drop(&mut self) {
            let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
        }
    }

    let scratch = tempfile::tempdir().unwrap();
    seed_stage_entry(scratch.path(), "align", "0123456789abcdef.json");
    let stage_cache = scratch.path().join("stage-cache");
    let _restore = Restore(stage_cache.clone());
    fs::set_permissions(&stage_cache, fs::Permissions::from_mode(0o555)).unwrap();
    if fs::write(stage_cache.join(".probe"), b"").is_ok() {
        eprintln!("skipping: this filesystem does not enforce directory permissions");
        return;
    }

    let mut controller = AppController::new();
    controller.set_scratch_root_for_test(scratch.path().to_path_buf());
    let rows_before = controller.storage_view();
    controller.clear_stage_cache();

    let (status, tone) = storage_status(&controller);
    assert_eq!(tone, StorageTone::Failure);
    assert_eq!(status, "Couldn't clear the cache: Permission denied.");
    assert!(
        !status.contains(scratch.path().to_str().unwrap()),
        "the line names no path"
    );
    let rows_after = controller.storage_view();
    assert_eq!(rows_after.settings_file, rows_before.settings_file);
    assert_eq!(rows_after.scratch, rows_before.scratch);
    assert!(rows_after.clear_enabled, "the controller keeps working");
}

/// A cause that is not a permission error reads the same way: the io text
/// without its `(os error N)` tail, ending in one period.
#[cfg(unix)]
#[test]
fn storage_clear_failure_line_names_the_cause_without_the_os_error_code() {
    let scratch = tempfile::tempdir().unwrap();
    fs::write(scratch.path().join("stage-cache"), b"not a directory").unwrap();

    let mut controller = AppController::new();
    controller.set_scratch_root_for_test(scratch.path().to_path_buf());
    controller.clear_stage_cache();

    assert_eq!(
        storage_status(&controller),
        (
            "Couldn't clear the cache: File exists.".to_string(),
            StorageTone::Failure
        )
    );
}

mod notification {
    use super::{AppController, SETTLE, common};
    use focusforge_gui::entry::ImportRefused;
    use focusforge_gui::notifications::{Kind, Notification};

    fn warnings(controller: &AppController) -> Vec<Notification> {
        controller
            .notifications()
            .iter()
            .filter(|n| n.kind == Kind::Warning)
            .cloned()
            .collect()
    }

    #[test]
    fn every_brightness_warning_becomes_its_own_record() {
        let controller = common::every_frame_clamps("notification_every_warning", None);
        let records = warnings(&controller);
        assert_eq!(records.len(), 3, "one record per clamped frame");
        for (i, record) in records.iter().enumerate() {
            assert_eq!(
                focusforge_gui::texts::english(&record.title),
                "Brightness not fully matched"
            );
            assert_eq!(
                focusforge_gui::texts::english(&record.message),
                format!(
                    "{i:02}.tif could not be brought to the same brightness as the other frames."
                )
            );
        }
    }

    #[test]
    fn a_brightness_record_names_its_frame_file() {
        let controller = common::every_frame_clamps("notification_frame_file", Some(0));
        let records = warnings(&controller);
        assert_eq!(
            records.len(),
            2,
            "the excluded frame is not part of the run"
        );
        let files: Vec<_> = records.iter().map(|r| r.frame.as_deref()).collect();
        assert_eq!(files, [Some("01.tif"), Some("02.tif")]);
        assert_eq!(
            focusforge_gui::texts::english(&records[0].message),
            "01.tif could not be brought to the same brightness as the other frames.",
            "the message names the file, not the run's own index"
        );
    }

    #[test]
    fn a_settled_run_publishes_once_across_polls() {
        let mut controller = common::every_frame_clamps("notification_once", None);
        let before = controller.notifications().len();
        assert!(before > 0);
        for _ in 0..5 {
            assert!(controller.settle_job().is_none());
        }
        assert_eq!(controller.notifications().len(), before);
    }

    #[test]
    fn refused_add_records_its_full_message() {
        let mut controller = common::controller_with_frames("notification_refused", 3);
        assert!(controller.start_fuse());
        let refused = controller
            .add_frames(&[common::fixture_frame("mantis-64", 0)])
            .expect_err("a running job refuses an add");
        assert!(matches!(refused, ImportRefused::JobRunning), "{refused:?}");
        let record = controller
            .notifications()
            .last()
            .expect("the refusal is recorded");
        assert_eq!(
            focusforge_gui::texts::english(&record.message),
            refused.to_string()
        );
        assert_eq!(record.message, refused.text());
        assert_eq!(record.kind, Kind::Failure);
        assert_eq!(
            controller.notifications().len(),
            1,
            "one refusal, one record"
        );
        common::wait_for_settle(&mut controller, SETTLE);
    }

    #[test]
    fn bell_over_projects_closes_projects_and_opens_the_center() {
        let mut controller = AppController::new();
        controller.toggle_projects_overlay();
        controller.set_diagnostics_dirs(None);
        controller.scan_crash_notice();
        assert_eq!(controller.unread_notifications(), 1);
        assert!(
            controller.visible_toast().is_none(),
            "Projects shows no toast"
        );

        controller.open_center();
        assert!(!controller.projects_overlay_open());
        assert!(controller.notification_center_open());
        assert_eq!(controller.unread_notifications(), 0);
    }

    #[test]
    fn opening_projects_closes_the_center_without_reading() {
        let mut controller = AppController::new();
        controller.open_center();
        controller.set_window_focused(1, false);
        controller.set_diagnostics_dirs(None);
        controller.scan_crash_notice();
        assert_eq!(
            controller.unread_notifications(),
            1,
            "background arrival stays unread"
        );

        controller.toggle_projects_overlay();
        assert!(!controller.notification_center_open());
        assert_eq!(controller.unread_notifications(), 1);
    }

    #[test]
    fn closing_projects_shows_unread_without_toast_replay() {
        let mut controller = AppController::new();
        controller.toggle_projects_overlay();
        controller.set_diagnostics_dirs(None);
        controller.scan_crash_notice();
        controller.toggle_projects_overlay();
        assert!(
            controller.visible_toast().is_none(),
            "nothing suppressed replays"
        );
        assert!(!controller.notification_center_open());
        assert_eq!(controller.unread_notifications(), 1);
    }
}

mod native_delivery {
    use super::{AppController, SETTLE, common};
    use focusforge_gui::entry::ImportRefused;
    use focusforge_gui::native_notify;
    use focusforge_gui::notifications::{PendingBanner, context_line};
    use std::cell::Cell;

    fn crash_notice(controller: &mut AppController) {
        controller.set_diagnostics_dirs(None);
        controller.scan_crash_notice();
    }

    #[test]
    fn background_arrival_is_banner_once() {
        let mut controller = common::controller_with_frames("native_once", 3);
        controller.set_window_focused(1, false);
        crash_notice(&mut controller);
        assert!(controller.start_fuse());
        let refused = controller
            .add_frames(&[common::fixture_frame("mantis-64", 0)])
            .expect_err("a running job refuses an add");
        assert!(matches!(refused, ImportRefused::JobRunning), "{refused:?}");

        let titles: Vec<_> = controller
            .take_native_notifications()
            .into_iter()
            .map(|b| b.title.key)
            .collect();
        assert_eq!(titles.len(), 2, "{titles:?}");
        assert_ne!(titles[0], titles[1]);
        for focused in [true, false, true, false] {
            controller.set_window_focused(1, focused);
            assert!(controller.take_native_notifications().is_empty());
        }
        common::wait_for_settle(&mut controller, SETTLE);
    }

    #[test]
    fn focus_moving_between_app_windows_is_not_background() {
        let mut controller = AppController::new();
        controller.set_window_focused(1, true);
        controller.set_window_focused(1, false);
        controller.set_window_focused(2, true);
        crash_notice(&mut controller);
        controller.set_window_focused(2, false);
        controller.set_window_focused(1, true);
        crash_notice(&mut controller);
        assert!(controller.take_native_notifications().is_empty());

        controller.set_window_focused(1, false);
        crash_notice(&mut controller);
        assert_eq!(controller.take_native_notifications().len(), 1);
    }

    #[test]
    fn destroyed_focused_window_stops_counting() {
        let mut controller = AppController::new();
        controller.set_window_focused(2, true);
        controller.set_window_focused(2, false);
        crash_notice(&mut controller);
        assert_eq!(controller.take_native_notifications().len(), 1);
    }

    #[test]
    fn projects_suppresses_native_delivery() {
        let mut controller = AppController::new();
        controller.toggle_projects_overlay();
        controller.set_window_focused(1, false);
        crash_notice(&mut controller);
        assert_eq!(controller.unread_notifications(), 1);
        assert!(controller.take_native_notifications().is_empty());
    }

    #[test]
    fn foreground_arrival_is_never_native() {
        let mut controller = AppController::new();
        controller.set_window_focused(1, true);
        crash_notice(&mut controller);
        assert!(controller.take_native_notifications().is_empty());
    }

    #[test]
    fn banner_carries_title_and_context_only() {
        let mut controller = AppController::new();
        controller.set_window_focused(1, false);
        crash_notice(&mut controller);
        let record = controller.notifications()[0].clone();
        let banners = controller.take_native_notifications();
        assert_eq!(
            banners,
            [PendingBanner {
                title: record.title.clone(),
                context: context_line(&record),
            }]
        );
        assert!(!banners[0].context.contains(&record.message));
    }

    #[test]
    fn native_send_failure_keeps_history_and_unread() {
        let mut controller = AppController::new();
        controller.set_window_focused(1, false);
        crash_notice(&mut controller);
        crash_notice(&mut controller);
        let banners = controller.take_native_notifications();
        assert_eq!(banners.len(), 2);

        let calls = Cell::new(0);
        common::init_window_backend();
        let app = focusforge_gui::AppWindow::new().unwrap();
        let banners = banners
            .iter()
            .map(|banner| focusforge_gui::texts::render_banner(&app, banner))
            .collect();
        native_notify::deliver(banners, |_| {
            calls.set(calls.get() + 1);
            Err::<(), _>("no notification service")
        });
        assert_eq!(calls.get(), 2, "one attempt per banner, no retry");
        assert_eq!(controller.notifications().len(), 2);
        assert_eq!(controller.unread_notifications(), 2);
        assert!(controller.take_native_notifications().is_empty());
    }
}

#[test]
fn an_open_hold_keeps_the_load_in_flight() {
    let root = common::tree("open_hold_frames");
    for i in 0..3 {
        common::copy_frame(&root, &format!("{i:02}.tif"), i);
    }
    let mut controller = AppController::new();
    controller.set_open_hold(std::time::Duration::from_millis(600));
    let started = std::time::Instant::now();
    let handle = controller
        .open_paths(&[root])
        .expect("the load starts on a folder of frames");
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert!(
        controller.load_in_flight(),
        "the hold keeps the load in flight"
    );
    handle.join().expect("the load worker did not panic");
    assert!(
        started.elapsed() >= std::time::Duration::from_millis(600),
        "the load finished after {:?}",
        started.elapsed()
    );
    controller
        .settle_open()
        .expect("the load parked an outcome");
    assert!(!controller.load_in_flight());
}

// --- Checked-in folder and project fixtures: each opens to the result it
// exists for. Every case works on a copy under `CARGO_TARGET_TMPDIR`. -----

#[test]
fn fixture_two_stacks_ask_the_grouping_question() {
    let root = common::fixture_copy("open-two-stacks", "fixture_two_stacks");
    let mut controller = AppController::new();
    match common::open_and_settle(&mut controller, &[root]) {
        OpenOutcome::Question(question, _) => {
            assert_eq!(question.stack_sizes, vec![3, 3]);
            assert_eq!(question.project_count, 2);
        }
        _ => panic!("two stacks in one folder must raise the grouping question"),
    }
    assert!(controller.pending_question().is_some());
    assert!(controller.project_tabs().is_empty());

    common::answer_and_settle(&mut controller, OpenAs::NProjects);
    assert_eq!(controller.project_tabs().len(), 2);
}

#[test]
fn fixture_root_and_subfolder_reports_the_skipped_subfolder() {
    let root = common::fixture_copy("open-root-and-subfolder", "fixture_root_and_subfolder");
    let mut controller = AppController::new();
    assert!(matches!(
        common::open_and_settle(&mut controller, std::slice::from_ref(&root)),
        OpenOutcome::Opened(_)
    ));
    assert_eq!(controller.project_tabs().len(), 1);
    let panel = controller.images_panel();
    assert_eq!((panel.header_count, panel.header_excluded), (3, Some(0)));

    let record = controller
        .notifications()
        .first()
        .expect("the skipped subfolder must be reported");
    assert_eq!(
        focusforge_gui::texts::english(&record.title),
        "Some images were skipped"
    );
    assert_eq!(
        focusforge_gui::texts::english(&record.message),
        "1 subfolder skipped: notes"
    );
    let cards = controller.project_cards();
    let skipped = cards
        .iter()
        .find(|card| card.kind == "not-a-project")
        .expect("the skipped subfolder keeps a card");
    assert_eq!(skipped.project_name, "notes");
}

/// What the open tab's folder shows through the GUI: each row's source
/// preview state once the previews settle, whether each frame opens in the
/// frame pane, and whether a fuse completes.
fn exercise_open_folder(controller: &mut AppController) -> (Vec<&'static str>, Vec<bool>, bool) {
    controller.install_appearance(AppearanceSettings {
        presentation: SourcePresentation::ImageList,
        ..AppearanceSettings::default()
    });
    controller.set_images_viewport_height(600.0);
    let rows = controller.images_panel().rows;
    let deadline = Instant::now() + Duration::from_secs(10);
    let previews = loop {
        controller.poll_source_previews();
        let states: Vec<_> = rows
            .iter()
            .map(|row| {
                let source = controller
                    .row_preview_source(row)
                    .unwrap_or_else(|| PreviewSource::Frame(row.path.clone()));
                controller.source_preview_state(&source, row.unresolved)
            })
            .collect();
        if !states.contains(&"loading") {
            break states;
        }
        assert!(Instant::now() < deadline, "previews never settled");
        std::thread::yield_now();
    };
    let pane = rows
        .iter()
        .map(|row| {
            focusforge_gui::canvas::FrameSource::default()
                .set(&row.path, None, job::host_budget())
                .is_ok()
        })
        .collect();
    assert!(controller.start_fuse(), "the fuse must start");
    common::wait_for_settle(controller, Duration::from_secs(60));
    let fused = matches!(controller.job_view().state, job::RunState::Fused { .. });
    (previews, pane, fused)
}

#[test]
fn eight_bit_tiff_folder_previews_and_fuses() {
    for set in ["mantis8-64", "mantis8-64-lzw-p1-tile-mm"] {
        let mut controller = AppController::new();
        controller.set_scratch_root_for_test(tree(&format!("eight_bit_{set}_scratch")));
        common::open_fixture_tab(&mut controller, "eight_bit", set, 3);
        let (previews, pane, fused) = exercise_open_folder(&mut controller);
        assert_eq!(previews, ["ready"; 3], "{set}: source previews");
        assert_eq!(pane, [true; 3], "{set}: frame pane opens every frame");
        assert!(fused, "{set}: the fuse completes");
    }

    let root = tree("eight_bit_rgba_frames");
    for i in 0..3 {
        common::write_rgba8_frame(&root.join(format!("{i:02}.tif")), 16, 16);
    }
    let mut controller = AppController::new();
    controller.set_scratch_root_for_test(tree("eight_bit_rgba_scratch"));
    assert!(matches!(
        common::open_and_settle(&mut controller, &[root]),
        OpenOutcome::Opened(_)
    ));
    controller.set_align_algorithm("dummy-align");
    let (previews, pane, fused) = exercise_open_folder(&mut controller);
    assert_eq!(previews, ["ready"; 3], "RGBA: source previews");
    assert_eq!(pane, [true; 3], "RGBA: frame pane opens every frame");
    assert!(fused, "RGBA: the fuse completes");
}

#[test]
fn fixture_rejected_stack_opens_then_fails_and_retries() {
    let root = common::fixture_copy("open-rejected", "fixture_rejected");
    let mut controller = AppController::new();
    controller.set_scratch_root_for_test(tree("fixture_rejected_scratch"));
    assert!(matches!(
        common::open_and_settle(&mut controller, &[root]),
        OpenOutcome::Opened(_)
    ));
    assert_eq!(controller.project_tabs().len(), 1);

    assert!(controller.start_fuse());
    common::wait_for_settle(&mut controller, Duration::from_secs(60));
    assert!(
        matches!(controller.job_view().state, job::RunState::Failed(_)),
        "the cut frame must fail the run, got {:?}",
        controller.job_view().state
    );
    let message = controller.job_failure_message().unwrap_or_default();
    assert!(message.contains("02.tif"), "{message}");

    assert!(controller.retry_fuse(), "a failed run must be retryable");
    assert!(controller.job_running());
    common::wait_for_settle(&mut controller, Duration::from_secs(60));
    assert!(matches!(
        controller.job_view().state,
        job::RunState::Failed(_)
    ));
}

#[test]
fn fixture_corrupt_project_is_refused() {
    let dir = common::fixture_copy("projects", "fixture_corrupt_project");
    let mut controller = AppController::new();
    assert!(matches!(
        common::open_and_settle(&mut controller, &[dir.join("corrupt.ffp")]),
        OpenOutcome::Refused(_)
    ));
    assert_eq!(
        controller.last_refusal().map(english).as_deref(),
        Some("This file is not a FocusForge project.")
    );
    assert_eq!(
        controller.refusal_title().map(english).as_deref(),
        Some("This project cannot be opened")
    );
    assert!(controller.project_tabs().is_empty());
}

#[test]
fn fixture_mismatched_project_raises_the_mismatch_and_opens_anyway() {
    let dir = common::fixture_copy("projects", "fixture_mismatched_project");
    let mut controller = AppController::new();
    assert!(matches!(
        common::open_and_settle(&mut controller, &[dir.join("mismatch.ffp")]),
        OpenOutcome::Mismatch(_)
    ));
    assert!(controller.pending_mismatch().is_some());
    assert!(controller.project_tabs().is_empty());

    controller.open_anyway();
    assert!(controller.pending_mismatch().is_none());
    assert_eq!(controller.project_tabs().len(), 1);
}

#[test]
fn fixture_project_without_its_frames_opens_as_sources_missing() {
    let dir = common::fixture_copy("projects", "fixture_missing_project");
    let mut controller = AppController::new();
    assert!(matches!(
        common::open_and_settle(&mut controller, &[dir.join("missing.ffp")]),
        OpenOutcome::Opened(_)
    ));
    assert_eq!(controller.project_tabs().len(), 1);
    assert_eq!(controller.gallery_failure_kind(0), Some("sources-missing"));
    let (_body, file_name) = controller
        .sources_notice()
        .expect("the missing frames raise the notice");
    assert_eq!(file_name, "missing.ffp");
}

#[test]
fn fixture_valid_project_opens_over_its_frames() {
    let dir = common::fixture_copy("projects", "fixture_valid_project");
    let mut controller = AppController::new();
    assert!(matches!(
        common::open_and_settle(&mut controller, &[dir.join("valid.ffp")]),
        OpenOutcome::Opened(_)
    ));
    assert_eq!(controller.project_tabs().len(), 1);
    assert!(controller.pending_mismatch().is_none());
    assert!(controller.sources_notice().is_none());
    assert_eq!(controller.gallery_failure_kind(0), None);
    let panel = controller.images_panel();
    assert_eq!((panel.header_count, panel.header_excluded), (3, Some(0)));
}

/// A stroke of the shape a driver synthesises -- one press, one move to a far
/// point, one release -- a long drag flushed every few moves, and a drag in
/// stacking mode each reach their settled render in a few seconds at most; a
/// stroke that stalls takes far longer, and a loaded runner running the whole
/// suite in parallel needs the margin (the one-move stroke took 1.05 s there).
#[test]
fn stroke_of_the_journey_shape_lands_quickly() {
    use std::time::{Duration, Instant};

    const BUDGET: Duration = Duration::from_secs(5);
    let (mut c, _root) = open_editor("stroke_of_the_journey_shape");
    set_size(&mut c, 8.0);
    let centre = at(MAP_WIDTH as f32 / 2.0, MAP_HEIGHT as f32 / 2.0);
    let far = at(MAP_WIDTH as f32 - 1.0, MAP_HEIGHT as f32 - 1.0);

    let started = Instant::now();
    press(&mut c, centre);
    c.pointer_moved(far.0, far.1);
    c.flush_live_stroke();
    release(&mut c, far);
    common::settle_region_renders(&mut c);
    let one_move = started.elapsed();
    assert_eq!(ops(&c).len(), 1, "the one-move stroke is appended");

    let started = Instant::now();
    press(&mut c, centre);
    for step in 0..200 {
        let t = step as f32 / 199.0;
        let x = 4.0 + (MAP_WIDTH as f32 - 8.0) * t;
        let y = MAP_HEIGHT as f32 / 2.0 + 20.0 * (t * 12.0).sin();
        let point = at(x, y);
        c.pointer_moved(point.0, point.1);
        if step % 7 == 6 {
            c.flush_live_stroke();
        }
    }
    release(&mut c, far);
    common::settle_region_renders(&mut c);
    let long_drag = started.elapsed();
    assert_eq!(ops(&c).len(), 2, "the long drag is appended");

    assert!(c.set_mode(ShellMode::Stacking));
    let started = Instant::now();
    drag_screen(&mut c, &[centre, far]);
    let stacking = started.elapsed();
    assert_eq!(ops(&c).len(), 2, "a stacking-mode drag appends no stroke");

    println!("one-move stroke: {one_move:?}");
    println!("200-move drag, flush every 7: {long_drag:?}");
    println!("stacking-mode drag: {stacking:?}");
    for (name, took) in [
        ("one-move stroke", one_move),
        ("200-move drag", long_drag),
        ("stacking-mode drag", stacking),
    ] {
        assert!(took < BUDGET, "{name} took {took:?}, over {BUDGET:?}");
    }
}

// ---------------------------------------------------------------------
// The brush source across the editor list's two groups.
// ---------------------------------------------------------------------

/// The kind, key and frame of every selected row of the editor list.
fn selected_rows(controller: &AppController) -> Vec<(RowKind, Option<String>, Option<usize>)> {
    controller
        .images_panel()
        .rows
        .into_iter()
        .filter(|row| row.selected)
        .map(|row| (row.kind, row.key, row.frame))
        .collect()
}

fn checkpoint_row(controller: &AppController, key: &str) -> usize {
    controller
        .images_panel()
        .rows
        .iter()
        .position(|row| row.kind == RowKind::Checkpoint && row.key.as_deref() == Some(key))
        .unwrap_or_else(|| panic!("no Results row for {key}"))
}

fn frame_row(controller: &AppController, frame: usize) -> usize {
    controller
        .images_panel()
        .rows
        .iter()
        .position(|row| row.kind == RowKind::Frame && row.frame == Some(frame))
        .unwrap_or_else(|| panic!("no row for frame {frame}"))
}

fn checkpoints_changed(events: &Arc<Mutex<Vec<ShellEvent>>>) -> bool {
    events
        .lock()
        .unwrap()
        .iter()
        .any(|event| matches!(event, ShellEvent::CheckpointsChanged))
}

/// Ids of the saved project at `path`, in creation order.
fn creation_order_ids(path: &Path) -> Vec<String> {
    Project::open(path)
        .expect("the saved project opens")
        .history()
        .all()
        .into_iter()
        .rev()
        .map(|checkpoint| checkpoint.id.clone())
        .collect()
}

#[test]
fn brush_source_selection() {
    let mut c = common::controller_with_frames("brush_source_selection", 3);
    common::fuse(&mut c);
    common::open_session(&mut c);
    common::retouch(&mut c, &[20]);
    let edited = common::panel_selected(&c);
    assert_eq!(edited.as_deref(), Some("held:1"), "the retouch is edited");
    let frame = c.brush_source().expect("a frame is the source");
    let other = (frame as usize + 1) % 3;
    let events = record_events(&mut c);

    // A checkpoint row is the only selected row; the edited state stays.
    c.select_image_row(checkpoint_row(&c, "held:0"));
    assert_eq!(
        selected_rows(&c),
        [(RowKind::Checkpoint, Some("held:0".to_string()), None)]
    );
    assert_eq!(c.source_checkpoint().as_deref(), Some("held:0"));
    assert_eq!(common::panel_selected(&c), edited);
    assert!(c.edit_session().is_some(), "the edit session stays open");

    // A frame row takes the selection back.
    c.select_image_row(frame_row(&c, other));
    assert_eq!(selected_rows(&c), [(RowKind::Frame, None, Some(other))]);
    assert_eq!(c.source_checkpoint(), None);
    assert_eq!(c.brush_source(), Some(other as u16));
    assert_eq!(common::panel_selected(&c), edited);
    assert!(c.edit_session().is_some());

    // A heading folds its group and selects nothing.
    c.select_image_row(0);
    assert!(c.images_panel().rows[0].collapsed, "Results folds");
    assert_eq!(selected_rows(&c), [(RowKind::Frame, None, Some(other))]);
    c.select_image_row(0);
    assert!(!c.images_panel().rows[0].collapsed);
    let frames_at = c
        .images_panel()
        .rows
        .iter()
        .position(|row| row.kind == RowKind::FramesHeading)
        .unwrap();
    c.select_image_row(frames_at);
    assert!(c.images_panel().rows[frames_at].collapsed, "Frames folds");
    assert!(
        selected_rows(&c).is_empty(),
        "no frame row is left to select"
    );
    c.select_image_row(frames_at);
    assert_eq!(selected_rows(&c), [(RowKind::Frame, None, Some(other))]);

    assert_eq!(common::panel_selected(&c), edited);
    assert!(
        !checkpoints_changed(&events),
        "a click on the list never reaches the checkpoint panel"
    );
}

#[test]
fn checkpoint_source_records_no_frame_stroke() {
    let (mut c, _) = open_editor("brush_checkpoint_source");
    set_size(&mut c, 8.0);
    set_brush_through_flyout(&mut c, "softness", 25.0);
    let radius = c.brush_toolbar_view().size / 2.0;

    c.select_image_row(checkpoint_row(&c, "held:0"));
    assert_eq!(c.source_checkpoint().as_deref(), Some("held:0"));
    drag(&mut c, &[(10.0, 10.0), (30.0, 25.0), (12.0, 40.0)]);
    drag(&mut c, &[(20.0, 21.0)]);
    assert!(
        ops(&c).iter().all(|op| matches!(
            op,
            Op::BrushStroke {
                source: StrokeSource::Checkpoint(_),
                ..
            }
        )),
        "a checkpoint source records no frame stroke"
    );
    let painted = ops(&c).len();

    c.select_image_row(frame_row(&c, 1));
    drag(&mut c, &[(20.0, 21.0)]);
    assert_eq!(
        ops(&c)[painted..],
        [Op::frame_stroke(
            1,
            vec![Point { x: 20, y: 21 }],
            radius,
            0.25
        )],
        "a frame source records its stroke"
    );
}

#[test]
fn brush_source_survives_state_changes() {
    use common::{fuse, open_session, panel_selected, retouch, select_panel_row};

    let mut c = common::controller_with_frames("brush_source_survives", 3);
    fuse(&mut c);
    open_session(&mut c);
    retouch(&mut c, &[20]);
    select_panel_row(&mut c, "held:0");
    open_session(&mut c);
    retouch(&mut c, &[30]);
    assert_eq!(common::panel_ids(&c), ["held:2", "held:1", "held:0"]);
    let chosen = |key: &str| vec![(RowKind::Checkpoint, Some(key.to_string()), None)];
    let on_frame = |c: &AppController| {
        let frame = c.brush_source().expect("a frame is the source");
        vec![(RowKind::Frame, None, Some(frame as usize))]
    };

    // A click in the checkpoint panel moves the edited state, not the source.
    c.select_image_row(checkpoint_row(&c, "held:0"));
    select_panel_row(&mut c, "held:1");
    open_session(&mut c);
    assert_eq!(panel_selected(&c).as_deref(), Some("held:1"));
    assert_eq!(selected_rows(&c), chosen("held:0"), "after a panel click");

    // So does a new fuse over the same frames.
    fuse(&mut c);
    open_session(&mut c);
    assert_eq!(common::panel_ids(&c).len(), 4);
    assert_eq!(selected_rows(&c), chosen("held:0"), "after a fuse");

    // And a save, which turns the held row into a saved one.
    let path = save_to_proposed(&mut c);
    let ids = creation_order_ids(&path);
    assert_eq!(ids.len(), 4);
    assert_eq!(c.source_checkpoint().as_deref(), Some(ids[0].as_str()));
    assert_eq!(selected_rows(&c), chosen(&ids[0]), "after a save");

    // A deleted source falls back to the frame.
    assert!(c.queue_checkpoint_delete(&ids[0]));
    assert_eq!(c.source_checkpoint(), None);
    assert_eq!(selected_rows(&c), on_frame(&c), "after a delete");

    // A new base on another alignment drops a source it cannot share a grid
    // with.
    c.select_image_row(checkpoint_row(&c, &ids[2]));
    assert_eq!(selected_rows(&c), chosen(&ids[2]));
    common::stop_editing(&mut c);
    c.set_align_algorithm("pyramidal-ecc");
    assert!(c.start_fuse());
    settle_all(&mut c);
    if c.pending_divergence().is_some() {
        c.keep_fused().expect("the parked result is kept");
    }
    open_session(&mut c);
    assert!(
        c.images_panel()
            .rows
            .iter()
            .any(|row| row.kind == RowKind::Hidden),
        "the saved retouch is hidden"
    );
    assert_eq!(c.source_checkpoint(), None);
    assert_eq!(
        selected_rows(&c),
        on_frame(&c),
        "after an incompatible base"
    );
}

#[test]
fn held_source_selection_survives_save() {
    use common::{fuse, open_session, panel_selected, retouch, select_panel_row};

    let mut c = common::controller_with_frames("held_source_save", 3);
    fuse(&mut c);
    open_session(&mut c);
    retouch(&mut c, &[20]);
    select_panel_row(&mut c, "held:0");
    open_session(&mut c);
    retouch(&mut c, &[30]);
    // The first retouch is deleted and not written, so the second one's
    // position among the held rows is not its position among the saved ones.
    assert!(c.queue_checkpoint_delete("held:1"));
    select_panel_row(&mut c, "held:0");
    open_session(&mut c);
    c.select_image_row(checkpoint_row(&c, "held:2"));
    assert_eq!(c.source_checkpoint().as_deref(), Some("held:2"));

    let path = save_to_proposed(&mut c);
    let ids = creation_order_ids(&path);
    assert_eq!(ids.len(), 2, "the fuse and the kept retouch");
    assert_eq!(c.source_checkpoint().as_deref(), Some(ids[1].as_str()));
    assert_eq!(
        selected_rows(&c),
        [(RowKind::Checkpoint, Some(ids[1].clone()), None)]
    );
    assert_eq!(panel_selected(&c).as_deref(), Some(ids[0].as_str()));

    // A held row the save does not write leaves the frame selected.
    open_session(&mut c);
    retouch(&mut c, &[40]);
    select_panel_row(&mut c, &ids[0]);
    open_session(&mut c);
    retouch(&mut c, &[50]);
    select_panel_row(&mut c, &ids[0]);
    open_session(&mut c);
    c.select_image_row(checkpoint_row(&c, "held:1"));
    assert!(c.queue_checkpoint_delete("held:1"));
    assert!(c.save_active_project(|_| panic!("a saved tab never asks where")));
    let kept = creation_order_ids(&path);
    assert_eq!(kept.len(), 3, "only the first new retouch is written");
    assert_eq!(c.source_checkpoint(), None);
    let frame = c.brush_source().expect("a frame is the source") as usize;
    assert_eq!(selected_rows(&c), [(RowKind::Frame, None, Some(frame))]);
}

#[test]
fn checkpoint_source_stroke_records_the_checkpoint() {
    let (mut c, _) = open_editor("checkpoint_source_stroke");
    common::settle_session(&mut c);
    let key = c
        .images_panel()
        .rows
        .iter()
        .find(|row| row.kind == RowKind::Checkpoint)
        .and_then(|row| row.key.clone())
        .expect("the Results group lists the edited checkpoint");
    set_size(&mut c, 8.0);
    let (start, end) = (at_pane(RIGHT, 20.0, 20.0), at_pane(RIGHT, 30.0, 26.0));

    c.select_image_row(checkpoint_row(&c, &key));
    common::settle_session(&mut c);

    let source = StrokeSource::Checkpoint(key.clone());
    assert_eq!(c.stroke_source(), Some(source.clone()));
    press(&mut c, start);
    c.select_frame(2);
    c.pointer_moved(end.0, end.1);
    release(&mut c, end);
    common::settle_region_renders(&mut c);

    let drawn = ops(&c);
    assert_eq!(drawn.len(), 1, "one stroke");
    let Op::BrushStroke { source: got, .. } = &drawn[0];
    assert_eq!(got, &source, "the source survives the selection change");
}

/// The edit session's image: its base under the resident tiles.
fn session_view(c: &AppController) -> Vec<u16> {
    let session = c.edit_session().expect("an edit session");
    let (width, height) = session.base.dimensions();
    let whole = Rect::new(0, 0, width, height);
    let mut out = vec![0u16; (width * height * 3) as usize];
    session.base.read_tile_into(0, whole, &mut out).unwrap();
    session.tiles.overlay_into(whole, &mut out);
    out
}

/// The key of every Results row of the editor list, in list order.
fn checkpoint_keys(c: &AppController) -> Vec<String> {
    c.images_panel()
        .rows
        .into_iter()
        .filter(|row| row.kind == RowKind::Checkpoint)
        .filter_map(|row| row.key)
        .collect()
}

/// Selects the Results row `key` and waits until its render is ready to
/// paint from.
fn select_checkpoint_source(c: &mut AppController, key: &str) {
    c.select_image_row(checkpoint_row(c, key));
    common::settle_session(c);
    assert_eq!(
        c.stroke_source(),
        Some(StrokeSource::Checkpoint(key.to_string())),
        "{key} is ready as a source"
    );
}

/// A fused three-frame editor over several checkpoints: a Laplacian fuse, a
/// retouch of it, and a weighted-average fuse as the edited head. Its rows are
/// held, so a save rewrites their names.
fn editor_over_several_checkpoints(name: &str) -> AppController {
    let mut c = common::controller_with_frames(name, 3);
    c.set_resident_tile_size_for_test(16);
    c.set_pane_geometry(LEFT, RIGHT);
    c.set_fuse_algorithm("laplacian");
    common::fuse(&mut c);
    common::open_session(&mut c);
    common::retouch(&mut c, &[20]);
    c.set_fuse_algorithm("weighted-average");
    common::fuse(&mut c);
    common::open_session(&mut c);
    c.set_pane_geometry(LEFT, RIGHT);
    assert!(c.plane_draw().is_some(), "both panes are installed");
    assert!(
        checkpoint_keys(&c).len() >= 3,
        "a fuse, its retouch and the head are listed: {:?}",
        checkpoint_keys(&c)
    );
    c
}

/// Strokes from every listed checkpoint in turn, each in its own mode and
/// opacity, a press-and-release dab then a ticked drag.
fn paint_from_every_checkpoint(c: &mut AppController) -> usize {
    set_size(c, 10.0);
    let keys = checkpoint_keys(c);
    for (i, key) in keys.iter().enumerate() {
        select_checkpoint_source(c, key);
        set_brush_through_flyout(c, "softness", [0.0, 50.0, 100.0][i % 3]);
        let x = 8.0 + 14.0 * (i % 4) as f32;
        let (mode, percent) = SCRIPTED_LOOKS[(2 * i) % 6];
        set_look(c, mode, percent);
        drag(c, &[(x, 10.0)]);
        let (mode, percent) = SCRIPTED_LOOKS[(2 * i + 1) % 6];
        set_look(c, mode, percent);
        drag_ticked(c, &[(x - 4.0, 24.0), (x + 4.0, 32.0), (x - 3.0, 44.0)]);
    }
    for op in ops(c) {
        let Op::BrushStroke { source, .. } = op;
        assert!(matches!(source, StrokeSource::Checkpoint(_)));
    }
    keys.len()
}

/// Paints [`paint_from_every_checkpoint`], optionally with the blend device
/// attached, and compares the released live view with the saved render.
fn live_checkpoint_view_matches_saved_render(name: &str, device: Option<&SharedDevice>) {
    let mut c = editor_over_several_checkpoints(name);
    attach_blend_device(&mut c, device);
    let strokes = paint_from_every_checkpoint(&mut c);
    assert_eq!(ops(&c).len(), 2 * strokes);
    let shown = displayed_whole(&mut c);
    let path = save_to_proposed(&mut c);
    common::open_session(&mut c);
    common::settle_region_renders(&mut c);
    assert!(
        shown == saved_render(&path),
        "the live view differs from the saved render"
    );
    assert!(
        shown == session_view(&c),
        "a save that renames held sources changes the canvas"
    );
}

#[test]
fn live_checkpoint_stroke_equals_the_saved_render() {
    live_checkpoint_view_matches_saved_render("live_ckpt_equals_saved", None);
}

#[cfg(feature = "gpu-tests")]
#[test]
fn live_checkpoint_stroke_on_the_device() {
    let Some(shared) = shared_device_or_skip() else {
        return;
    };
    live_checkpoint_view_matches_saved_render("live_ckpt_equals_saved_device", Some(shared));
}

#[test]
fn live_checkpoint_stroke_equals_the_saved_render_after_undo_and_redo() {
    let mut c = editor_over_several_checkpoints("live_ckpt_undo_redo");
    paint_from_every_checkpoint(&mut c);
    let shown = displayed_whole(&mut c);
    // The selection moves to a frame; every stroke still renders from its checkpoint.
    c.select_frame(1);
    let count = ops(&c).len();
    for _ in 0..count {
        c.undo();
        common::settle_region_renders(&mut c);
    }
    assert_eq!(ops(&c).len(), 0, "every stroke is undone");
    assert!(shown != displayed_whole(&mut c), "undo changes the canvas");
    for _ in 0..count {
        c.redo();
        common::settle_region_renders(&mut c);
    }
    assert!(
        shown == displayed_whole(&mut c),
        "redo re-renders the strokes from their checkpoints"
    );
}

#[test]
fn checkpoint_strokes_undone_from_retained_images_match_the_saved_render() {
    let mut c = editor_over_several_checkpoints("ckpt_retained_undo");
    paint_from_every_checkpoint(&mut c);
    let reads = |c: &AppController| c.edit_session().unwrap().checkpoint_reads_for_test();
    let painted = reads(&c);
    assert!(painted > 0, "the strokes read their checkpoint renders");
    for _ in 0..3 {
        c.undo();
        common::settle_region_renders(&mut c);
    }
    c.redo();
    common::settle_region_renders(&mut c);
    assert_eq!(
        reads(&c),
        painted,
        "the undos and the redo read no checkpoint render"
    );
    let shown = displayed_whole(&mut c);
    let path = save_to_proposed(&mut c);
    assert!(
        shown == saved_render(&path),
        "the view after the undos and the redo differs from the saved render"
    );
    assert!(
        shown == exported_render(&mut c, "ckpt_retained_undo"),
        "the view after the undos and the redo differs from the export"
    );
}

#[test]
fn live_checkpoint_stroke_equals_the_saved_render_from_the_base() {
    let (mut c, _) = open_editor("live_ckpt_base");
    common::settle_session(&mut c);
    let path = save_to_proposed(&mut c);
    common::open_session(&mut c);
    let base_key = checkpoint_keys(&c)[0].clone();
    let base = saved_render_at(&path, &base_key);

    set_size(&mut c, 10.0);
    set_brush_through_flyout(&mut c, "softness", 0.0);
    set_look(&mut c, BrushMode::Normal, 100);
    c.select_frame(2);
    drag(&mut c, &[(20.0, 24.0), (34.0, 30.0)]);
    assert!(
        session_view(&c) != base,
        "the frame stroke changes the area"
    );
    select_checkpoint_source(&mut c, &base_key);
    drag(&mut c, &[(26.0, 26.0)]);
    let shown = session_view(&c);
    let map = map_rect(&c);
    for y in 23..=29 {
        for x in 23..=29 {
            let at = ((y * map.width + x) * 3) as usize;
            assert_eq!(
                shown[at..at + 3],
                base[at..at + 3],
                "BASE sample at ({x}, {y}) restored bit-identically"
            );
        }
    }
}

#[test]
fn live_checkpoint_stroke_equals_the_saved_render_through_a_failed_save() {
    let mut c = editor_over_several_checkpoints("live_ckpt_failed_save");
    paint_from_every_checkpoint(&mut c);
    let shown = displayed_whole(&mut c);
    let blocked = common::tree("live_ckpt_failed_save_blocked").join("plain");
    fs::write(&blocked, b"not a directory").unwrap();
    assert!(!common::save_and_settle(&mut c, |_| Some(
        blocked.join("saved.ffp")
    )));
    assert!(
        shown == displayed_whole(&mut c),
        "a failed save leaves the canvas as it was"
    );
}

#[test]
fn checkpoint_source_unreadable_or_rejected() {
    let mut c = editor_over_several_checkpoints("ckpt_source_unreadable");
    let held = c.held_checkpoints();
    let target = held.first().expect("an unsaved fuse is held");
    let key = "held:0".to_string();
    assert!(
        checkpoint_keys(&c).contains(&key),
        "the first fuse is listed"
    );
    select_checkpoint_source(&mut c, "held:1");
    fs::remove_file(&target.composite).unwrap();

    set_size(&mut c, 8.0);
    c.select_image_row(checkpoint_row(&c, &key));
    common::settle_session(&mut c);
    assert_ne!(
        c.stroke_source(),
        Some(StrokeSource::Checkpoint(key.clone())),
        "a failed render is no source"
    );
    let before = ops(&c).len();
    let start = at_pane(RIGHT, 20.0, 20.0);
    press(&mut c, start);
    assert!(
        c.edit_session().unwrap().stroke.is_none(),
        "no stroke opens"
    );
    release(&mut c, start);
    common::settle_region_renders(&mut c);
    assert_eq!(ops(&c).len(), before, "no op was appended");
}

#[test]
fn a_deleted_held_row_a_session_stroke_paints_from_is_kept_and_saved() {
    let mut c = common::controller_with_frames("deleted_held_source", 3);
    c.set_resident_tile_size_for_test(16);
    c.set_pane_geometry(LEFT, RIGHT);
    c.set_fuse_algorithm("laplacian");
    common::fuse(&mut c);
    let path = save_to_proposed(&mut c);
    let root = common::panel_ids(&c)[0].clone();
    // Held 0 and held 1 both hang from the saved fuse: neither is the other's parent.
    c.set_fuse_algorithm("weighted-average");
    common::fuse(&mut c);
    common::select_panel_row(&mut c, &root);
    c.set_fuse_algorithm("depth-map");
    common::fuse(&mut c);
    common::open_session(&mut c);
    c.set_pane_geometry(LEFT, RIGHT);
    assert_eq!(c.held_checkpoints().len(), 2);

    set_size(&mut c, 10.0);
    select_checkpoint_source(&mut c, "held:0");
    drag(&mut c, &[(20.0, 20.0), (34.0, 28.0)]);
    assert_eq!(ops(&c).len(), 1, "one stroke from held:0");
    let shown = session_view(&c);

    let row = c
        .checkpoints_panel()
        .entries
        .iter()
        .position(|entry| entry.id.as_deref() == Some("held:0"))
        .expect("the fuse has a row");
    c.request_checkpoint_delete(row);
    c.confirm_checkpoint_delete();
    assert!(
        c.save_active_project(|_| panic!("a saved tab never asks where")),
        "the save succeeds"
    );
    common::open_session(&mut c);
    common::settle_region_renders(&mut c);

    let project = saved(&path);
    let fuses: Vec<String> = project
        .history()
        .all()
        .iter()
        .filter(|checkpoint| checkpoint.fuse.is_some())
        .map(|checkpoint| checkpoint.id.clone())
        .collect();
    assert_eq!(fuses.len(), 3, "the deleted fuse is still written");
    let history = project.history().all();
    let stroked: Vec<_> = history
        .iter()
        .filter(|checkpoint| !checkpoint.ops.is_empty())
        .collect();
    assert_eq!(stroked.len(), 1, "the stroke is written");
    let Op::BrushStroke { source, .. } = &stroked[0].ops[0];
    let StrokeSource::Checkpoint(id) = source else {
        panic!("a checkpoint source")
    };
    assert!(fuses.contains(id), "the source names a written fuse: {id}");
    assert!(
        shown == saved_render(&path),
        "the saved render shows what the session showed"
    );
}

/// `rect` of the scratch render the left pane shows for the chosen checkpoint,
/// read the way the pane reads it.
fn left_pane_tile(c: &AppController, rect: Rect) -> Vec<u16> {
    let Some(FramePane::Checkpoint(path)) = c.frame_pane() else {
        panic!(
            "the left pane shows a checkpoint render: {:?}",
            c.frame_pane()
        );
    };
    let mut frame = FrameSource::default();
    frame
        .set(&path, None, job::host_budget())
        .expect("the scratch render opens");
    let mut out = vec![0u16; (rect.width * rect.height * 3) as usize];
    frame
        .read_into(rect, NonZeroU32::MIN, &mut out)
        .expect("the scratch render reads");
    out
}

/// `tile` of the whole-map samples `whole`.
fn tile_of(whole: &[u16], map: Rect, tile: Rect) -> Vec<u16> {
    let mut out = Vec::with_capacity((tile.width * tile.height * 3) as usize);
    for y in tile.y..tile.y + tile.height {
        let at = ((y * map.width + tile.x) * 3) as usize;
        out.extend_from_slice(&whole[at..at + (tile.width * 3) as usize]);
    }
    out
}

/// Chooses each listed checkpoint as the source in turn, then checks each one
/// out and compares the composite pane's `tile` with what the left pane showed
/// for it. Returns the number compared.
fn left_pane_matches_every_checkout(c: &mut AppController, tile: Rect) -> usize {
    let mut shown = Vec::new();
    for key in checkpoint_keys(c) {
        c.select_image_row(checkpoint_row(c, &key));
        assert!(
            matches!(
                c.frame_pane(),
                Some(FramePane::Rendering | FramePane::Checkpoint(_))
            ),
            "{key} renders, or is a fused result and shows at once: {:?}",
            c.frame_pane()
        );
        common::settle_session(c);
        shown.push((key, left_pane_tile(c, tile)));
    }
    assert!(
        shown.iter().any(|(_, samples)| *samples != shown[0].1),
        "the checkpoints differ over the tile, so the comparison is not vacuous"
    );
    for (key, samples) in &shown {
        common::select_panel_row(c, key);
        // A saved row's planes render on the first ask.
        let _ = c.materialize_active_tab_planes();
        common::settle_render(c);
        common::settle_session(c);
        common::settle_region_renders(c);
        let map = map_rect(c);
        let checked_out = tile_of(&displayed_whole(c), map, tile);
        assert!(
            *samples == checked_out,
            "the left pane differs from the composite pane with {key} checked out"
        );
    }
    shown.len()
}

#[test]
fn checkpoint_source_view_frame_pane_shows_the_checkpoint_render() {
    let mut c = editor_over_several_checkpoints("csv_frame_pane");
    let tile = Rect::new(16, 12, 32, 40);
    assert!(
        left_pane_matches_every_checkout(&mut c, tile) >= 3,
        "a fuse, its retouch and the head"
    );

    // Saved: the same rows after a save.
    let mut c = editor_over_several_checkpoints("csv_frame_pane_saved");
    save_to_proposed(&mut c);
    common::open_session(&mut c);
    common::settle_region_renders(&mut c);
    assert!(left_pane_matches_every_checkout(&mut c, tile) >= 3);

    // A frame again: the pane shows the frame, not a stale render.
    c.select_frame(1);
    assert!(matches!(c.frame_pane(), Some(FramePane::Frame(..))));
}

/// Three 64 x 48 JPEG frames in a fresh directory `name`.
fn jpeg_frames(name: &str) -> Vec<PathBuf> {
    let dir = common::tree(name);
    (0..3u8)
        .map(|index| {
            let pixels: Vec<u8> = (0..64 * 48 * 3)
                .map(|i| (i % 251) as u8 ^ (index * 40))
                .collect();
            let mut bytes = Vec::new();
            jpeg_encoder::Encoder::new(&mut bytes, 90)
                .encode(&pixels, 64, 48, jpeg_encoder::ColorType::Rgb)
                .expect("frame encodes");
            let path = dir.join(format!("{index:02}.jpg"));
            fs::write(&path, bytes).expect("frame file");
            path
        })
        .collect()
}

#[test]
fn checkpoint_source_view_shows_a_result_of_every_frame_format() {
    let raw = common::raw_files("csv_formats_raw_frames");
    let tiff = (0..3).map(|i| common::fixture_frame("mantis-64", i));
    let stacks = [
        ("tiff", tiff.collect()),
        ("raw", raw.sources.clone()),
        ("jpeg", jpeg_frames("csv_formats_jpeg_frames")),
    ];
    for (format, sources) in stacks {
        let mut c = scratch_controller(&format!("csv_formats_{format}"));
        assert!(matches!(
            common::open_and_settle(&mut c, &sources),
            OpenOutcome::Opened(_)
        ));
        c.set_align_algorithm("dummy-align");
        common::fuse(&mut c);
        common::fuse(&mut c);
        common::open_session(&mut c);
        let keys = checkpoint_keys(&c);
        assert_eq!(keys.len(), 2, "{format}: both fuses are listed");
        for key in keys {
            c.select_image_row(checkpoint_row(&c, &key));
            common::settle_session(&mut c);
            let pane = c.frame_pane();
            assert!(
                matches!(pane, Some(FramePane::Checkpoint(_))),
                "{format}: {key} is a result and shows at once: {pane:?}"
            );
            let mut canvas = focusforge_gui::bridge::Canvas::default();
            canvas.show_frame_pane(pane, &key);
            assert!(
                canvas.frame_refusal().is_empty(),
                "{format}: the left pane shows {key}"
            );
            let samples = left_pane_tile(&c, Rect::new(0, 0, 16, 16));
            assert!(
                samples.iter().any(|&sample| sample != 0),
                "{format}: {key} reads as a picture"
            );
        }
    }
}

/// The Results row of the editor list holding `key`.
fn results_row(c: &AppController, key: &str) -> focusforge_gui::images::ImageRow {
    c.images_panel().rows[checkpoint_row(c, key)].clone()
}

/// `Checkpoint · [<name> · ]<method> <time>[ · N strokes]` from a Results
/// row's fields.
fn expected_checkpoint_label(row: &focusforge_gui::images::ImageRow) -> String {
    let mut label = String::from("Checkpoint \u{b7} ");
    if !row.name.is_empty() {
        label.push_str(&format!("{} \u{b7} ", row.name));
    }
    let method = focusforge_core::registry::find_stack(&row.method)
        .expect("a fuse records a registered method")
        .display_name();
    label.push_str(&format!("{method} {}", row.trailing_text));
    match row.strokes {
        0 => {}
        1 => label.push_str(" \u{b7} 1 stroke"),
        n => label.push_str(&format!(" \u{b7} {n} strokes")),
    }
    label
}

#[test]
fn checkpoint_source_view_label_names_the_checkpoint() {
    use focusforge_core::project::append_ops_onto;

    let mut c = editor_over_several_checkpoints("csv_label_src");
    let path = save_to_proposed(&mut c);
    let stroke = Op::frame_stroke(1, vec![Point { x: 20, y: 20 }], 4.0, 0.0);
    append_ops_onto(
        &path,
        None,
        vec![stroke],
        Some("Halo fix".to_string()),
        1_756_468_800,
    )
    .expect("the named retouch is appended");
    let mut c = reopen(&path, "csv_label");
    common::enter_editor(&mut c);
    c.set_pane_geometry(LEFT, RIGHT);

    let keys = checkpoint_keys(&c);
    assert!(keys.len() >= 4, "two fuses and two retouches: {keys:?}");
    let (mut named, mut plain_fuse, mut methods) = (None, None, Vec::new());
    for key in &keys {
        c.select_image_row(checkpoint_row(&c, key));
        let row = results_row(&c, key);
        assert_eq!(
            c.frame_pane_label(),
            expected_checkpoint_label(&row),
            "{key}"
        );
        assert_eq!(
            c.frame_pane_label_mark(),
            Some(LabelMark::Icon(row.chip)),
            "{key}: the icon carries the row colour"
        );
        methods.push(row.method.clone());
        if !row.name.is_empty() {
            named = Some(row.clone());
        } else if row.strokes == 0 {
            plain_fuse = Some(row.clone());
        }
    }
    let named = named.expect("a named retouch is listed");
    let label = expected_checkpoint_label(&named);
    assert!(
        label.starts_with("Checkpoint \u{b7} Halo fix \u{b7} "),
        "{label}"
    );
    assert!(label.ends_with(" \u{b7} 1 stroke"), "{label}");
    let fuse = expected_checkpoint_label(&plain_fuse.expect("an unretouched fuse is listed"));
    assert!(
        !fuse.contains("stroke") && fuse.matches('\u{b7}').count() == 1,
        "{fuse}"
    );
    methods.sort();
    methods.dedup();
    assert!(methods.len() >= 2, "two methods are listed: {methods:?}");
    assert!(
        c.frame_pane_label().chars().count() > 16,
        "not cut to 16 characters"
    );

    c.select_frame(1);
    assert_eq!(
        c.frame_pane_label(),
        "01.tif",
        "a frame gives back its file name"
    );
    assert_eq!(
        c.frame_pane_label_mark(),
        Some(LabelMark::Swatch(job::source_color(1, 3))),
        "the square carries the frame's source colour"
    );

    let none = scratch_controller("csv_label_no_tab");
    assert_eq!(none.frame_pane_label_mark(), None, "no tab, no mark");
    assert_eq!(none.frame_pane_label(), "");
}

#[test]
fn checkpoint_source_view_cursor_marks_a_checkpoint_source() {
    let mut c = editor_over_several_checkpoints("csv_cursor");
    let keys = checkpoint_keys(&c);
    let mut colours = Vec::new();
    for key in &keys {
        c.select_image_row(checkpoint_row(&c, key));
        let view = c.brush_cursor_view().expect("a cursor over the editor");
        assert_eq!(
            view.checkpoint_colour,
            Some(results_row(&c, key).chip),
            "{key}: the row colour"
        );
        assert!(!view.picking);
        colours.push(view.checkpoint_colour);
    }
    colours.sort();
    colours.dedup();
    assert!(
        colours.len() >= 2,
        "different checkpoints, different colours"
    );

    c.select_function(FunctionId::Pipette);
    let view = c.brush_cursor_view().unwrap();
    assert!(view.picking, "the pipette look is still asked for");
    assert!(view.checkpoint_colour.is_some());
    c.select_function(FunctionId::BRUSH);

    c.select_frame(1);
    let view = c.brush_cursor_view().unwrap();
    assert_eq!(
        view.checkpoint_colour, None,
        "a frame source keeps today's cursor"
    );
}

// tier: synthetic; layer: GUI controller
#[test]
fn checkpoint_panel_rows_carry_their_result_colour() {
    let c = editor_over_several_checkpoints("panel_row_colour");
    let mut colours = Vec::new();
    for entry in c.checkpoints_panel().entries {
        match &entry.id {
            Some(key) => {
                assert_eq!(entry.colour, Some(results_row(&c, key).chip), "{key}");
                colours.push(entry.colour);
            }
            None => assert_eq!(entry.colour, None, "a separator has no colour"),
        }
    }
    assert_eq!(colours.len(), checkpoint_keys(&c).len(), "every checkpoint");
    colours.sort();
    colours.dedup();
    assert!(
        colours.len() >= 2,
        "different checkpoints, different colours"
    );
}

/// Everything the left pane, its label mark and the cursor say, the scratch
/// path left out (each choice renders its own file).
fn source_view(c: &AppController) -> (String, String, Option<LabelMark>, Option<[u8; 3]>) {
    let pane = match c.frame_pane().expect("a pane") {
        FramePane::Checkpoint(path) => {
            assert!(path.is_file(), "the scratch render exists");
            "checkpoint".to_string()
        }
        other => format!("{other:?}"),
    };
    (
        pane,
        c.frame_pane_label(),
        c.frame_pane_label_mark(),
        c.brush_cursor_view().unwrap().checkpoint_colour,
    )
}

#[test]
fn checkpoint_source_view_wheel_checkpoint_drives_view_like_a_click() {
    let mut c = editor_over_several_checkpoints("csv_wheel");
    let last = checkpoint_keys(&c).pop().expect("a Results row");
    let first_frame = frame_row(&c, 0);

    c.select_image_row(checkpoint_row(&c, &last));
    common::settle_session(&mut c);
    let clicked = source_view(&c);
    assert_eq!(clicked.0, "checkpoint");

    // Ctrl + Wheel up from the first frame lands on the last Results row.
    c.select_frame(0);
    c.wheel(0.0, 60.0, 0.0, 0.0, CTRL);
    common::settle_session(&mut c);
    assert_eq!(c.source_checkpoint().as_deref(), Some(last.as_str()));
    assert_eq!(source_view(&c), clicked, "Ctrl + Wheel equals a click");

    // So does the plain wheel over the list.
    c.select_frame(0);
    assert!(c.images_list_wheel(first_frame, 60.0));
    common::settle_session(&mut c);
    assert_eq!(source_view(&c), clicked, "the list wheel equals a click");

    // One detent down from the last Results row is the first frame.
    c.wheel(0.0, -60.0, 0.0, 0.0, CTRL);
    assert_eq!(c.source_checkpoint(), None);
    let (pane, label, mark, colour) = source_view(&c);
    assert!(pane.starts_with("Frame("), "{pane}");
    assert_eq!(label, "00.tif");
    assert_eq!(mark, Some(LabelMark::Swatch(job::source_color(0, 3))));
    assert_eq!(colour, None);
}

#[test]
fn checkpoint_source_view_unreadable_checkpoint_is_refused() {
    let mut c = editor_over_several_checkpoints("csv_refused");
    let target = c.held_checkpoints().first().expect("a held fuse").clone();
    let key = "held:0".to_string();
    select_checkpoint_source(&mut c, "held:1");
    fs::remove_file(&target.composite).unwrap();

    c.select_image_row(checkpoint_row(&c, &key));
    common::settle_session(&mut c);
    assert_eq!(c.frame_pane(), Some(FramePane::Refused));
    let label = c.frame_pane_label();
    assert!(
        label.starts_with("Checkpoint \u{b7} ") && !label.contains("frame"),
        "the refusal is named by the result: {label}"
    );

    c.select_frame(1);
    assert!(
        matches!(c.frame_pane(), Some(FramePane::Frame(..))),
        "a frame choice clears the refusal"
    );
}

/// One hard, opaque Normal dab of size 8 from the chosen source at image
/// point `at`, painted through the editor.
fn dab_from_chosen_source(c: &mut AppController, at: (u32, u32)) {
    set_size(c, 8.0);
    set_brush_through_flyout(c, "softness", 0.0);
    set_look(c, BrushMode::Normal, 100);
    drag(c, &[(at.0 as f32, at.1 as f32)]);
}

/// The overlay's colour at map pixel `at` of the edited checkpoint.
fn overlay_at(c: &mut AppController, at: (u32, u32)) -> [u8; 3] {
    let (_, zmap) = c
        .materialize_active_tab_planes()
        .expect("the planes are ready");
    let width = ZMapReader::open(&zmap).unwrap().info().width();
    overlay_pixels(c, &zmap)[(at.1 * width + at.0) as usize]
}

/// The pipette swatch with the pointer over map pixel `at`, armed.
fn swatch_at(c: &mut AppController, at_pixel: (u32, u32)) -> [u8; 3] {
    let (x, y) = at(at_pixel.0 as f32, at_pixel.1 as f32);
    c.select_function(FunctionId::Pipette);
    c.pointer(PointerKind::Move, Button::Left, x, y, NO_MODS);
    let colour = c.brush_cursor_view().expect("a cursor").pick_color;
    c.select_function(FunctionId::BRUSH);
    colour
}

#[test]
fn checkpoint_source_view_eyedropper_follows_the_core_resolution() {
    let mut c = editor_over_several_checkpoints("csv_eyedropper");
    let keys = checkpoint_keys(&c);
    let (a, b) = (keys[keys.len() - 1].clone(), keys[keys.len() - 2].clone());
    let (patch_a, patch_b, patch_frame) = ((14, 16), (36, 16), (14, 42));
    select_checkpoint_source(&mut c, &a);
    dab_from_chosen_source(&mut c, patch_a);
    select_checkpoint_source(&mut c, &b);
    dab_from_chosen_source(&mut c, patch_b);
    c.select_frame(1);
    dab_from_chosen_source(&mut c, patch_frame);
    assert_eq!(ops(&c).len(), 3);
    c.set_overlay_on(true);

    let colour_a = results_row(&c, &a).chip;
    let colour_b = results_row(&c, &b).chip;
    assert_ne!(colour_a, colour_b);
    let frame_colour = job::source_color(1, 3);
    for (key, patch, colour) in [(&a, patch_a, colour_a), (&b, patch_b, colour_b)] {
        c.select_frame(0);
        assert_eq!(overlay_at(&mut c, patch), colour, "{key}: overlay");
        assert_eq!(swatch_at(&mut c, patch), colour, "{key}: swatch");
        c.select_function(FunctionId::Pipette);
        drag(&mut c, &[(patch.0 as f32, patch.1 as f32)]);
        assert_eq!(
            c.source_checkpoint().as_deref(),
            Some(key.as_str()),
            "{key}: armed pick"
        );
        c.select_frame(0);
        alt_click_at(&mut c, patch);
        assert_eq!(
            c.source_checkpoint().as_deref(),
            Some(key.as_str()),
            "{key}: Alt + click"
        );
    }

    // A frame stroke still resolves to its frame.
    c.select_frame(0);
    assert_eq!(overlay_at(&mut c, patch_frame), frame_colour);
    assert_eq!(swatch_at(&mut c, patch_frame), frame_colour);
    alt_click_at(&mut c, patch_frame);
    assert_eq!(c.source_checkpoint(), None);
    assert_eq!(c.brush_source(), Some(1), "the pick selects the frame");

    // A hidden-but-kept checkpoint keeps its overlay colour; the pick and the
    // swatch treat its pixels as no source.
    let mut c = common::controller_with_frames("csv_eyedropper_hidden", 3);
    c.set_resident_tile_size_for_test(16);
    c.set_pane_geometry(LEFT, RIGHT);
    c.set_fuse_algorithm("laplacian");
    common::fuse(&mut c);
    save_to_proposed(&mut c);
    let root = common::panel_ids(&c)[0].clone();
    c.set_fuse_algorithm("weighted-average");
    common::fuse(&mut c);
    common::select_panel_row(&mut c, &root);
    c.set_fuse_algorithm("depth-map");
    common::fuse(&mut c);
    common::open_session(&mut c);
    c.set_pane_geometry(LEFT, RIGHT);
    select_checkpoint_source(&mut c, "held:0");
    dab_from_chosen_source(&mut c, patch_a);
    c.set_overlay_on(true);
    let kept_colour = results_row(&c, "held:0").chip;
    assert_eq!(overlay_at(&mut c, patch_a), kept_colour);

    let row = c
        .checkpoints_panel()
        .entries
        .iter()
        .position(|entry| entry.id.as_deref() == Some("held:0"))
        .expect("the fuse has a row");
    c.request_checkpoint_delete(row);
    c.confirm_checkpoint_delete();
    assert!(
        !checkpoint_keys(&c).contains(&"held:0".to_string()),
        "the deleted fuse is no Results row"
    );
    c.select_frame(2);
    assert_eq!(
        overlay_at(&mut c, patch_a),
        kept_colour,
        "the overlay keeps its colour"
    );
    assert_eq!(
        swatch_at(&mut c, patch_a),
        job::source_color(2, 3),
        "the swatch shows the chosen source"
    );
    alt_click_at(&mut c, patch_a);
    assert_eq!(c.source_checkpoint(), None, "the pick leaves the source");
    assert_eq!(c.brush_source(), Some(2));
}

/// A hard Lighten dab from checkpoint `key` over the editor's image, with
/// pixels deep inside it where the checkpoint's render is brighter than the
/// image (the dab acts) and where it is not, each over a stored source.
struct CheckpointDab {
    op: Op,
    centre: (u32, u32),
    acts: (u32, u32),
    idle: (u32, u32),
}

fn checkpoint_lighten_dab(c: &mut AppController, key: &str, opacity: f32) -> CheckpointDab {
    const RADIUS: f32 = 10.0;
    let map = map_rect(c);
    let image = session_view(c);
    let render = read_plane(
        c.edit_session()
            .unwrap()
            .checkpoint_source_path(key)
            .expect("the checkpoint is rendered"),
        map,
    );
    let (_, zmap) = c.materialize_active_tab_planes().unwrap();
    let stored = read_whole_zmap(&zmap);
    let sum =
        |plane: &[u16], p| -> u32 { (0..3).map(|k| u32::from(plane[map_index(p) * 3 + k])).sum() };
    for centre in [(16, 18), (29, 30), (42, 42), (20, 44), (44, 16)] {
        let (mut acts, mut idle) = (None, None);
        for p in map_pixels() {
            if !deep_inside(centre, RADIUS, 2.0, p) || stored[map_index(p)] == NO_SOURCE {
                continue;
            }
            let slot = if sum(&render, p) > sum(&image, p) {
                &mut acts
            } else {
                &mut idle
            };
            slot.get_or_insert(p);
        }
        if let Some((acts, idle)) = acts.zip(idle) {
            let op = Op::BrushStroke {
                source: StrokeSource::Checkpoint(key.to_string()),
                path: vec![Point {
                    x: centre.0 as i32,
                    y: centre.1 as i32,
                }],
                radius: RADIUS,
                softness: 0.0,
                mode: BrushMode::Lighten,
                opacity,
            };
            return CheckpointDab {
                op,
                centre,
                acts,
                idle,
            };
        }
    }
    panic!("no Lighten dab from {key} acts at some of its pixels and not at others");
}

#[test]
fn overlay_and_pipette_apply_lighten_to_a_checkpoint_source() {
    let mut c = editor_over_several_checkpoints("lighten_from_checkpoint");
    let key = checkpoint_keys(&c).pop().expect("a listed checkpoint");
    select_checkpoint_source(&mut c, &key);
    let case = checkpoint_lighten_dab(&mut c, &key, 1.0);
    let (_, zmap) = c.materialize_active_tab_planes().unwrap();
    let stored = read_whole_zmap(&zmap);
    let frames = c.frame_count().unwrap();
    common::paint(&mut c, case.op.clone());
    common::settle_region_renders(&mut c);
    c.set_overlay_on(true);
    settle_origin_readers(&mut c);

    let table = focusforge_core::zmap::overlay_table(frames, None);
    let chip = results_row(&c, &key).chip;
    let pixels = overlay_pixels(&c, &zmap);
    let stored_at = |p: (u32, u32)| stored[map_index(p)];
    assert_eq!(
        pixels[map_index(case.acts)],
        chip,
        "the overlay where it acts"
    );
    assert_eq!(
        pixels[map_index(case.idle)],
        table[usize::from(stored_at(case.idle))],
        "the overlay where it does not"
    );

    c.select_frame(frame_other_than(&[stored_at(case.idle)]));
    alt_click_at(&mut c, case.acts);
    assert_eq!(
        c.source_checkpoint().as_deref(),
        Some(key.as_str()),
        "Alt + click where it acts"
    );
    c.select_frame(frame_other_than(&[stored_at(case.idle)]));
    alt_click_at(&mut c, case.idle);
    assert_eq!(c.source_checkpoint(), None, "Alt + click where it does not");
    assert_eq!(c.brush_source(), Some(stored_at(case.idle)));

    c.select_function(FunctionId::Pipette);
    for (p, want) in [
        (case.acts, chip),
        (case.idle, job::source_color(stored_at(case.idle), frames)),
    ] {
        let (sx, sy) = at(p.0 as f32, p.1 as f32);
        c.pointer(PointerKind::Move, Button::Left, sx, sy, NO_MODS);
        assert_eq!(
            c.brush_cursor_view().unwrap().pick_color,
            want,
            "the armed cursor at {p:?}"
        );
    }
}

/// Paints a hard Lighten dab from a frame through the editor, at the first of
/// `centres` and frame where it changes some pixels deep inside it and leaves
/// others alone; returns one of each and the frame.
fn frame_lighten_dab(
    c: &mut AppController,
    centres: &[(u32, u32)],
) -> ((u32, u32), (u32, u32), u16) {
    let (_, zmap) = c.materialize_active_tab_planes().unwrap();
    let stored = read_whole_zmap(&zmap);
    set_size(c, 20.0);
    set_brush_through_flyout(c, "softness", 0.0);
    set_look(c, BrushMode::Lighten, 100);
    for (centre, source) in centres
        .iter()
        .flat_map(|&centre| (0..3u16).map(move |source| (centre, source)))
    {
        c.select_frame(usize::from(source));
        let before = session_view(c);
        drag(c, &[(centre.0 as f32, centre.1 as f32)]);
        common::settle_region_renders(c);
        let after = session_view(c);
        let radius = match ops(c).last() {
            Some(Op::BrushStroke { radius, .. }) => *radius,
            other => panic!("a brush stroke, got {other:?}"),
        };
        let (mut acts, mut idle) = (None, None);
        for p in map_pixels() {
            let i = map_index(p);
            if !deep_inside(centre, radius, 2.0, p) || stored[i] == NO_SOURCE {
                continue;
            }
            let slot = if before[i * 3..i * 3 + 3] != after[i * 3..i * 3 + 3] {
                &mut acts
            } else {
                &mut idle
            };
            slot.get_or_insert(p);
        }
        if let Some((acts, idle)) = acts.zip(idle) {
            return (acts, idle, source);
        }
        c.undo();
        common::settle_region_renders(c);
    }
    panic!("no frame Lighten dab at {centres:?} acts at some of its pixels and not at others");
}

#[test]
fn checkpoint_origin_keeps_stored_colour_when_source_read_fails() {
    let mut c = editor_over_several_checkpoints("lighten_ckpt_read_fails");
    let key = checkpoint_keys(&c).pop().expect("a listed checkpoint");
    assert_eq!(key, "held:0", "the oldest fuse");
    select_checkpoint_source(&mut c, &key);
    let case = checkpoint_lighten_dab(&mut c, &key, 1.0);
    common::paint(&mut c, case.op.clone());
    common::settle_region_renders(&mut c);
    let far: Vec<(u32, u32)> = [(14u32, 44u32), (44, 14), (46, 46), (12, 12), (30, 50)]
        .into_iter()
        .filter(|&(x, y)| x.abs_diff(case.centre.0).max(y.abs_diff(case.centre.1)) > 20)
        .collect();
    let (frame_acts, frame_idle, frame) = frame_lighten_dab(&mut c, &far);
    let (_, zmap) = c.materialize_active_tab_planes().unwrap();
    let stored = read_whole_zmap(&zmap);
    let frames = c.frame_count().unwrap();
    assert!(c.save_checkpoint());
    let target = c.held_checkpoints().first().expect("a held fuse").clone();
    fs::remove_file(&target.composite).unwrap();

    // A new session renders the strokes' checkpoints again; the removed
    // composite makes the stroke's render fail.
    let ids = common::panel_ids(&c);
    let (row, other) = (ids[0].clone(), ids[1].clone());
    common::select_panel_row(&mut c, &other);
    common::settle_session(&mut c);
    common::select_panel_row(&mut c, &row);
    common::settle_session(&mut c);
    assert!(
        !c.edit_session().unwrap().has_checkpoint_source(&key),
        "the render failed"
    );
    c.set_overlay_on(true);
    settle_origin_readers(&mut c);

    let table = focusforge_core::zmap::overlay_table(frames, None);
    let pixels = overlay_pixels(&c, &zmap);
    let stored_colour = |p: (u32, u32)| table[usize::from(stored[map_index(p)])];
    for p in [case.acts, case.idle, frame_idle] {
        assert_eq!(pixels[map_index(p)], stored_colour(p), "stored at {p:?}");
    }
    assert_eq!(
        pixels[map_index(frame_acts)],
        table[usize::from(frame)],
        "the frame stroke keeps its origin"
    );

    let start = frame_other_than(&[frame, stored[map_index(case.acts)]]);
    c.select_frame(start);
    alt_click_at(&mut c, case.acts);
    assert_eq!(
        c.brush_source(),
        Some(start as u16),
        "the pick leaves the source"
    );
    assert_eq!(c.source_checkpoint(), None);
    alt_click_at(&mut c, frame_acts);
    assert_eq!(
        c.brush_source(),
        Some(frame),
        "the frame stroke still picks"
    );
}

#[test]
fn checkpoint_origin_covers_a_row_without_a_session() {
    let mut c = editor_over_several_checkpoints("lighten_ckpt_no_session");
    let key = checkpoint_keys(&c).pop().expect("a listed checkpoint");
    select_checkpoint_source(&mut c, &key);
    let case = checkpoint_lighten_dab(&mut c, &key, 1.0);
    common::paint(&mut c, case.op.clone());
    common::settle_region_renders(&mut c);
    let path = save_to_proposed(&mut c);

    let mut c = reopen(&path, "lighten_ckpt_no_session_reopened");
    assert!(c.edit_session().is_none(), "no editor session");
    c.set_overlay_on(true);
    let _ = c.materialize_active_tab_planes();
    common::settle_render(&mut c);
    let (_, zmap) = c.materialize_active_tab_planes().unwrap();
    let stored = read_whole_zmap(&zmap);
    let table = focusforge_core::zmap::overlay_table(3, None);
    settle_origin_readers(&mut c);
    let stored_colour = |p: (u32, u32)| table[usize::from(stored[map_index(p)])];

    let before = overlay_pixels(&c, &zmap);
    for p in [case.acts, case.idle] {
        assert_eq!(
            before[map_index(p)],
            stored_colour(p),
            "before it lands: {p:?}"
        );
    }
    common::settle_session(&mut c);
    assert!(c.edit_session().is_none(), "still no editor session");
    let chip = *c
        .overlay_draw()
        .expect("the overlay is on")
        .checkpoint_colors
        .values()
        .next()
        .expect("the stroke's checkpoint has a colour");
    let after = overlay_pixels(&c, &zmap);
    assert_eq!(after[map_index(case.acts)], chip, "where it acts");
    assert_eq!(
        after[map_index(case.idle)],
        stored_colour(case.idle),
        "where it does not"
    );
}

/// The point a press at `screen` over `pane` would store, worked out from the
/// plane draw alone: the integer centre of the one-point stroke.
fn press_centre(c: &AppController, pane: PaneRect, screen: (f32, f32)) -> Point {
    let draw = c.plane_draw().expect("the panes draw");
    let scale = draw.dst.2 / draw.src.2 as f32;
    let sx = draw.src.0 as f32 + (screen.0 - pane.x - draw.dst.0) / scale;
    let sy = draw.src.1 as f32 + (screen.1 - pane.y - draw.dst.1) / scale;
    Point {
        x: (sx - 0.5).round() as i32,
        y: (sy - 0.5).round() as i32,
    }
}

fn hover(c: &mut AppController, pane: PaneRect, local: (f32, f32), mods: Modifiers) {
    c.pointer(
        PointerKind::Move,
        Button::Left,
        pane.x + local.0,
        local.1,
        mods,
    );
}

#[test]
fn brush_preview_shows_only_with_the_switch_on() {
    let (mut c, _) = open_editor("brush_preview_spec");
    // Off the 4-px lattice, so a rounding slip shows.
    let spots = [(83.3, BAND + 121.1), (40.1, BAND + 57.7)];
    for (size, mode, percent) in [
        (12.0, BrushMode::Normal, 100),
        (30.0, BrushMode::Lighten, 60),
        (12.0, BrushMode::Detail, 35),
    ] {
        set_size(&mut c, size);
        set_brush_through_flyout(&mut c, "softness", 50.0);
        set_look(&mut c, mode, percent);
        let toolbar = c.brush_toolbar_view();
        for pane in [RIGHT, LEFT] {
            for spot in spots {
                if c.brush_preview() {
                    c.toggle_brush_preview();
                }
                hover(&mut c, pane, spot, NO_MODS);
                assert_eq!(c.brush_preview_spec(), None, "{mode:?}: the switch is off");
                let off = c.brush_cursor_view();
                c.toggle_brush_preview();
                assert_eq!(
                    c.brush_cursor_view(),
                    off,
                    "{mode:?}: the cursor view ignores the switch"
                );
                let spec = c.brush_preview_spec().expect("the switch is on");
                assert_eq!(
                    spec.centre,
                    press_centre(&c, pane, (pane.x + spot.0, spot.1)),
                    "{mode:?} at {spot:?}: the point a press stores"
                );
                assert_eq!(spec.radius, toolbar.size / 2.0, "radius");
                assert_eq!(spec.softness, toolbar.soft / 100.0, "softness");
                assert_eq!(spec.mode, mode, "mode");
                assert_eq!(spec.opacity, toolbar.opacity / 100.0, "opacity");
            }
        }
    }

    hover(&mut c, RIGHT, spots[0], NO_MODS);
    let right = c.brush_preview_spec().expect("on");
    hover(&mut c, LEFT, spots[0], NO_MODS);
    assert_eq!(
        c.brush_preview_spec(),
        Some(right),
        "the frame pane's point is the mirrored composite point"
    );

    c.set_mode(ShellMode::Stacking);
    assert_eq!(c.brush_preview_spec(), None, "stacking mode");
}

#[test]
fn brush_preview_spec_follows_a_checkpoint_source() {
    let mut c = editor_over_several_checkpoints("brush_preview_checkpoint");
    c.toggle_brush_preview();
    set_size(&mut c, 10.0);
    let key = checkpoint_keys(&c)[0].clone();
    select_checkpoint_source(&mut c, &key);
    hover(&mut c, RIGHT, (83.3, BAND + 121.1), NO_MODS);
    let spec = c
        .brush_preview_spec()
        .expect("a checkpoint source previews");
    assert_eq!(
        spec.centre,
        press_centre(&c, RIGHT, (RIGHT.x + 83.3, BAND + 121.1)),
        "the point a press stores"
    );
    assert_eq!(spec.radius, c.brush_toolbar_view().size / 2.0);
}

#[test]
fn brush_preview_hides_during_stroke_pipette_alt_outside_and_blocked() {
    let (mut c, _) = open_editor("brush_preview_hides");
    c.toggle_brush_preview();
    set_size(&mut c, 8.0);
    let inside = (83.3, BAND + 121.1);
    hover(&mut c, RIGHT, inside, NO_MODS);
    assert!(c.brush_preview_spec().is_some(), "visible before");

    // A live stroke holds the preview until it paints.
    let hovered = c.brush_preview_spec();
    press(&mut c, (RIGHT.x + inside.0, inside.1));
    assert_eq!(c.brush_preview_spec(), hovered, "held from the press");
    assert!(c.brush_cursor_view().is_some(), "the ring stays");
    release(&mut c, (RIGHT.x + inside.0, inside.1));
    common::settle_region_renders(&mut c);
    assert!(c.brush_preview_spec().is_some(), "after release");

    // The pipette.
    c.select_function(FunctionId::Pipette);
    assert_eq!(c.brush_preview_spec(), None, "pipette armed");
    assert!(c.brush_cursor_view().is_some(), "pipette: ring stays");
    c.select_function(FunctionId::BRUSH);

    // Alt on the last hover move.
    hover(&mut c, RIGHT, inside, ALT);
    assert_eq!(c.brush_preview_spec(), None, "Alt held");
    assert!(c.brush_cursor_view().is_some(), "Alt: ring stays");
    hover(&mut c, RIGHT, inside, NO_MODS);
    assert!(c.brush_preview_spec().is_some(), "Alt released");

    // The pane is exactly the image wide: the last column is in, `x == width`
    // is out.
    hover(&mut c, RIGHT, (PANE_WIDTH - 0.01, inside.1), NO_MODS);
    assert!(c.brush_preview_spec().is_some(), "the last column");
    hover(&mut c, RIGHT, (PANE_WIDTH, inside.1), NO_MODS);
    assert_eq!(c.brush_preview_spec(), None, "x == width");
    assert!(c.brush_cursor_view().is_some(), "x == width: ring stays");

    // Margins on all four sides.
    c.zoom_out();
    c.zoom_out();
    let draw = c.plane_draw().expect("still drawn");
    let (x, y, w, h) = draw.dst;
    assert!(x > 3.0 && y > 3.0 && x + w + 3.0 < PANE_WIDTH && y + h + 3.0 < 320.0);
    hover(&mut c, RIGHT, (x + w / 2.0, y + h / 2.0), NO_MODS);
    assert!(
        c.brush_preview_spec().is_some(),
        "zoomed out, over the image"
    );
    for (side, spot) in [
        ("left", (x - 2.0, y + h / 2.0)),
        ("above", (x + w / 2.0, y - 2.0)),
        ("right", (x + w + 2.0, y + h / 2.0)),
        ("below", (x + w / 2.0, y + h + 2.0)),
    ] {
        hover(&mut c, RIGHT, spot, NO_MODS);
        assert_eq!(
            c.brush_preview_spec(),
            None,
            "a pane margin {side} of the image"
        );
        assert!(c.brush_cursor_view().is_some(), "{side}: ring stays");
    }

    // A modal.
    hover(&mut c, RIGHT, (x + w / 2.0, y + h / 2.0), NO_MODS);
    c.open_settings();
    assert_eq!(c.brush_preview_spec(), None, "settings open");
    assert!(c.brush_cursor_view().is_none(), "settings: no cursor");
    c.close_settings();
    assert!(c.brush_preview_spec().is_some(), "settings closed");
}

/// The resident tiles' generation: what a repaint's composite read is issued
/// under.
fn tile_generation(c: &AppController) -> u64 {
    c.edited_view().expect("an edit session").tiles.generation()
}

/// A press at `spot` over `pane`, two moves by non-integer deltas, the
/// queueing tick and the install, then the publish; checks the preview spec
/// at each step and returns after the release.
fn held_stroke(c: &mut AppController, pane: PaneRect, spot: (f32, f32), case: &str) {
    let ops_before = ops(c).len();
    hover(c, pane, spot, NO_MODS);
    let hovered = c.brush_preview_spec().expect("the hover previews");
    let at = (pane.x + spot.0, spot.1);

    press(c, at);
    assert_eq!(c.brush_preview_spec(), Some(hovered), "{case}: the press");
    let (first, second) = ((at.0 + 13.7, at.1 + 9.3), (at.0 + 21.1, at.1 + 17.9));
    c.pointer_moved(first.0, first.1);
    assert_eq!(c.brush_preview_spec(), Some(hovered), "{case}: a move");
    c.flush_live_stroke();
    assert_eq!(c.brush_preview_spec(), Some(hovered), "{case}: queued");
    common::settle_region_renders(c);
    assert!(
        !c.take_rendered_regions().is_empty(),
        "{case}: the tick installed"
    );
    assert_eq!(
        c.brush_preview_spec(),
        Some(hovered),
        "{case}: installed, not yet published"
    );
    let installed = tile_generation(c);
    c.composite_published(installed - 1);
    assert_eq!(
        c.brush_preview_spec(),
        Some(hovered),
        "{case}: a composite from before the install"
    );
    c.composite_published(installed);
    assert_eq!(c.brush_preview_spec(), None, "{case}: the stroke shows");

    c.pointer_moved(second.0, second.1);
    c.flush_live_stroke();
    common::settle_region_renders(c);
    c.composite_published(tile_generation(c));
    assert_eq!(c.brush_preview_spec(), None, "{case}: still painting");
    assert!(c.brush_cursor_view().is_some(), "{case}: the ring stays");

    release(c, second);
    common::settle_region_renders(c);
    let spec = c.brush_preview_spec().expect("the hover returns");
    assert_eq!(
        spec.centre,
        press_centre(c, pane, second),
        "{case}: the hover spec at the pointer"
    );
    assert_eq!(ops(c).len(), ops_before + 1, "{case}: one op");
    let session = c.edit_session().unwrap();
    assert!(session.can_undo() && !session.can_redo(), "{case}: history");
}

#[test]
fn brush_preview_is_held_from_the_press_until_the_stroke_paints() {
    let (mut c, _) = open_editor("brush_preview_held");
    c.toggle_brush_preview();
    set_size(&mut c, 8.0);
    c.select_frame(1);
    // Off the 4-px lattice, so a rounding slip shows.
    held_stroke(&mut c, RIGHT, (83.3, BAND + 121.1), "frame, composite pane");
    held_stroke(&mut c, LEFT, (40.1, BAND + 57.7), "frame, frame pane");

    let mut c = editor_over_several_checkpoints("brush_preview_held_checkpoint");
    c.toggle_brush_preview();
    set_size(&mut c, 8.0);
    let key = checkpoint_keys(&c)[0].clone();
    select_checkpoint_source(&mut c, &key);
    held_stroke(&mut c, RIGHT, (83.3, BAND + 121.1), "checkpoint, composite");
    held_stroke(&mut c, LEFT, (40.1, BAND + 57.7), "checkpoint, frame pane");
}

#[test]
fn brush_preview_is_held_through_a_stroke_that_paints_nothing() {
    let (mut c, _) = open_editor("brush_preview_held_nothing");
    c.toggle_brush_preview();
    set_size(&mut c, 8.0);
    c.select_frame(1);
    let spot = (83.3, BAND + 121.1);
    let at = (RIGHT.x + spot.0, spot.1);
    hover(&mut c, RIGHT, spot, NO_MODS);
    let hovered = c.brush_preview_spec().expect("the hover previews");

    // A click without a move.
    press(&mut c, at);
    c.flush_live_stroke();
    common::settle_region_renders(&mut c);
    c.composite_published(u64::MAX);
    assert_eq!(c.brush_preview_spec(), Some(hovered), "a click");
    release(&mut c, at);
    common::settle_region_renders(&mut c);
    assert_eq!(c.brush_preview_spec(), Some(hovered), "after the click");

    // A render that fails leaves the tiles as they were.
    c.take_rendered_regions();
    let gate = Gate::install(&mut c);
    gate.open();
    for (fault, case) in [(Fault::Error, "a failed read"), (Fault::Panic, "a panic")] {
        gate.set_fault(fault);
        press(&mut c, at);
        c.pointer_moved(at.0 + 13.7, at.1 + 9.3);
        c.flush_live_stroke();
        common::settle_region_renders(&mut c);
        assert!(
            c.take_rendered_regions().is_empty(),
            "{case}: nothing installed"
        );
        c.composite_published(u64::MAX);
        assert_eq!(c.brush_preview_spec(), Some(hovered), "{case}");
        release(&mut c, (at.0 + 13.7, at.1 + 9.3));
        common::settle_region_renders(&mut c);
        c.take_rendered_regions();
    }

    // A press off the image never holds a preview.
    let margin = (RIGHT.x + 100.0, 8.0);
    press(&mut c, margin);
    c.pointer_moved(margin.0 + 13.7, margin.1 + 3.3);
    c.flush_live_stroke();
    assert_eq!(c.brush_preview_spec(), None, "a press off the image");
    release(&mut c, margin);
    common::settle_region_renders(&mut c);

    // The pipette's pick and an Alt click open no stroke.
    hover(&mut c, RIGHT, spot, NO_MODS);
    c.select_function(FunctionId::Pipette);
    assert_eq!(c.brush_preview_spec(), None, "the pipette is armed");
    press(&mut c, at);
    assert_eq!(
        c.brush_preview_spec(),
        Some(hovered),
        "the pick disarms the pipette and opens no stroke"
    );
    release(&mut c, at);
    hover(&mut c, RIGHT, spot, ALT);
    c.pointer(PointerKind::Down, Button::Left, at.0, at.1, ALT);
    assert_eq!(c.brush_preview_spec(), None, "an Alt click");
    c.pointer(PointerKind::Up, Button::Left, at.0, at.1, ALT);
    hover(&mut c, RIGHT, spot, NO_MODS);
    assert_eq!(c.brush_preview_spec(), Some(hovered), "hover again");

    // A checkpoint that is still rendering is no stroke source.
    let mut c = editor_over_several_checkpoints("brush_preview_held_rendering");
    c.toggle_brush_preview();
    set_size(&mut c, 8.0);
    let key = checkpoint_keys(&c)[1].clone();
    c.select_image_row(checkpoint_row(&c, &key));
    assert_eq!(c.stroke_source(), None, "the render is still running");
    hover(&mut c, RIGHT, spot, NO_MODS);
    let before = (c.brush_preview_spec(), ops(&c).len());
    press(&mut c, at);
    assert_eq!(c.brush_preview_spec(), before.0, "no stroke opened");
    release(&mut c, at);
    assert_eq!(ops(&c).len(), before.1, "and no op appended");
}

#[test]
fn brush_preview_changes_no_op_undo_or_export() {
    let (mut c, _) = open_editor("brush_preview_display_only");
    drag(&mut c, &[(10.0, 20.0), (12.0, 22.0)]);
    c.toggle_brush_preview();
    let state = |c: &AppController| {
        (
            c.edit_session().unwrap().op_count(),
            c.edit_session().unwrap().can_undo(),
            c.edit_session().unwrap().can_redo(),
            c.project_tabs()[0].unsaved,
        )
    };
    let before = state(&c);
    assert_eq!(before.0, 1, "one committed stroke");
    assert!(before.1 && !before.2, "undo is available, redo is not");
    let mut shown = 0;
    for i in 0..50 {
        let pane = if i % 2 == 0 { RIGHT } else { LEFT };
        hover(
            &mut c,
            pane,
            (2.0 + i as f32 * 4.3, BAND + 5.0 + i as f32 * 4.1),
            NO_MODS,
        );
        shown += usize::from(c.brush_preview_spec().is_some());
        if i == 20 || i == 40 {
            c.select_frame(if i == 20 { 1 } else { 2 });
        }
    }
    assert!(
        shown > 20,
        "the preview was asked for over the image ({shown})"
    );
    assert_eq!(state(&c), before, "a preview leaves the session as it was");
}

/// Every brush value the toolbar and the preview show, through the public
/// views.
fn brush_look(c: &AppController) -> (f32, f32, f32, BrushMode, bool) {
    let view = c.brush_toolbar_view();
    (view.size, view.soft, view.opacity, view.mode, view.preview)
}

#[test]
fn brush_settings_set_survives_restart() {
    use focusforge_core::params::ParamValue;
    use focusforge_gui::editor_settings::{self, EditorSettings};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("settings.toml");
    let saved = || editor_settings::load(dir.path()).functions["brush"].clone();
    let start = |name: &str| {
        let (mut c, _) = open_editor(name);
        c.install_recent(Vec::new(), dir.path().to_path_buf());
        c.install_editor(editor_settings::load(dir.path()));
        c
    };

    let mut c = start("brush_settings_restart");
    let ceiling = c.brush_toolbar_view().size_ceiling as f32;
    assert!(
        ceiling < 2000.0,
        "the tab is smaller than the saved size below"
    );
    assert_eq!(
        brush_look(&c),
        (64.0f32.min(ceiling), 30.0, 100.0, BrushMode::Normal, false),
        "a fresh controller shows the Brush set's defaults"
    );
    assert!(!path.exists(), "installing writes nothing");

    // A drag frame writes nothing; the release commits it.
    c.toggle_function_flyout(FunctionId::BRUSH);
    set_brush_through_flyout(&mut c, "softness", 37.0);
    set_brush_through_flyout(&mut c, "opacity", 80.0);
    set_size(&mut c, 20.0);
    assert!(!path.exists(), "slider moves alone write nothing");
    c.flyout_committed("softness");
    c.close_function_flyout();
    let view = c.brush_toolbar_view();
    let values = saved();
    assert_eq!(values["softness"], ParamValue::Float(37.0));
    assert_eq!(values["opacity"], ParamValue::Float(80.0));
    assert_eq!(values["size"], ParamValue::Float(f64::from(view.size)));

    // Wheel detents save themselves.
    c.wheel(0.0, 60.0, 0.0, 0.0, SHIFT);
    let size = c.brush_toolbar_view().size;
    assert_ne!(size, view.size, "the detent moved the size");
    assert_eq!(saved()["size"], ParamValue::Float(f64::from(size)));
    bind_softness_to_alt_wheel(&mut c);
    c.wheel(0.0, 60.0, 0.0, 0.0, ALT);
    assert_eq!(saved()["softness"], ParamValue::Float(42.0));

    // So do the mode keys, the mode pick and the preview key and switch.
    c.key(true, "2", NO_MODS);
    assert_eq!(saved()["mode"], ParamValue::Enum("lighten".into()));
    c.set_brush_mode(BrushMode::Detail);
    assert_eq!(saved()["mode"], ParamValue::Enum("detail".into()));
    c.key(true, "p", NO_MODS);
    assert_eq!(saved()["preview"], ParamValue::Bool(true));
    c.toggle_brush_preview();
    assert_eq!(saved()["preview"], ParamValue::Bool(false));
    c.toggle_brush_preview();
    assert_eq!(saved()["preview"], ParamValue::Bool(true));

    // A second controller on the same directory shows the same brush.
    let mut restarted = start("brush_settings_restart_second");
    assert_eq!(brush_look(&restarted), brush_look(&c));
    assert_eq!(
        brush_look(&restarted),
        (size, 42.0, 80.0, BrushMode::Detail, true)
    );
    let spot = (83.3, BAND + 121.1);
    hover(&mut c, RIGHT, spot, NO_MODS);
    hover(&mut restarted, RIGHT, spot, NO_MODS);
    let spec = restarted.brush_preview_spec().expect("the switch is on");
    assert_eq!(Some(spec), c.brush_preview_spec());
    assert_eq!(spec.radius, size / 2.0);

    // A size above this image's ceiling is clamped at use and stays saved.
    let mut settings = editor_settings::load(dir.path());
    settings
        .functions
        .get_mut("brush")
        .unwrap()
        .insert("size".into(), ParamValue::Float(2000.0));
    editor_settings::save(dir.path(), &settings).unwrap();
    let mut large = start("brush_settings_restart_large");
    assert_eq!(large.brush_toolbar_view().size, ceiling, "clamped at use");
    hover(&mut large, RIGHT, spot, NO_MODS);
    assert_eq!(
        large.brush_preview_spec().expect("on").radius,
        ceiling / 2.0
    );
    large.toggle_function_flyout(FunctionId::BRUSH);
    set_brush_through_flyout(&mut large, "opacity", 50.0);
    large.flyout_committed("opacity");
    large.close_function_flyout();
    let values = saved();
    assert_eq!(values["opacity"], ParamValue::Float(50.0));
    assert_eq!(
        values["size"],
        ParamValue::Float(2000.0),
        "kept in the file"
    );
    assert_eq!(
        editor_settings::load(dir.path()),
        EditorSettings {
            functions: [("brush".to_string(), values)].into()
        }
    );
}

#[test]
fn hover_move_reports_a_change_only_when_something_shown_moves() {
    use focusforge_gui::canvas::PaneSource::{Composite, Frame};

    const ALT: Modifiers = Modifiers {
        alt: true,
        ..Modifiers::NONE
    };
    let mut moves = 0.0_f32;
    let mut hover = |c: &mut AppController, pane: Option<PaneSource>, mods: Modifiers| {
        moves += 1.0;
        let (x, y) = (RIGHT.x + 20.0 + 7.0 * moves, 30.0 + 11.0 * moves);
        match pane {
            Some(pane) => {
                c.pointer_for_pane(pane, PointerKind::Move, Button::Left, x, y, mods)
                    | c.pointer_for_pane(pane, PointerKind::Move, Button::Left, x, y, mods)
            }
            None => {
                c.pointer(PointerKind::Move, Button::Left, x, y, mods)
                    | c.pointer(PointerKind::Move, Button::Left, x, y, mods)
            }
        }
    };

    // An empty app and the Stacking tab show nothing a move could change.
    let mut empty = AppController::new();
    assert!(!hover(&mut empty, None, NO_MODS), "empty app");
    let mut stacking = common::controller_with_frames("hover_stacking", 3);
    stacking.set_pane_geometry(LEFT, RIGHT);
    assert!(!hover(&mut stacking, None, NO_MODS), "stacking canvas");
    assert!(!hover(&mut stacking, None, ALT), "stacking canvas with Alt");
    assert!(
        !hover(&mut stacking, Some(Composite), NO_MODS),
        "stacking detached pane"
    );

    // In the editor the brush cursor reads the position, the pane and Alt.
    let (mut c, _) = open_editor("hover_editor");
    let at = |c: &mut AppController, pane, x: f32, y: f32, mods| match pane {
        Some(pane) => c.pointer_for_pane(pane, PointerKind::Move, Button::Left, x, y, mods),
        None => c.pointer(PointerKind::Move, Button::Left, x, y, mods),
    };
    let spot = (RIGHT.x + 60.0, 90.0);
    assert!(at(&mut c, None, spot.0, spot.1, NO_MODS), "a new position");
    assert!(
        !at(&mut c, None, spot.0, spot.1, NO_MODS),
        "a repeated move"
    );
    assert!(
        at(&mut c, None, spot.0 + 40.0, spot.1 + 25.0, NO_MODS),
        "another position"
    );
    let (x, y) = (spot.0 + 40.0, spot.1 + 25.0);
    assert!(at(&mut c, None, x, y, ALT), "Alt pressed in place");
    assert!(!at(&mut c, None, x, y, ALT), "Alt held in place");
    assert!(at(&mut c, None, x, y, NO_MODS), "Alt released in place");
    assert!(
        at(&mut c, Some(Frame), 30.0, 70.0, NO_MODS),
        "the same pointer from the left pane"
    );
    assert!(
        at(&mut c, Some(Composite), 30.0, 70.0, NO_MODS),
        "the same position from the other pane"
    );
    assert!(!at(&mut c, Some(Composite), 30.0, 70.0, NO_MODS));

    // A press or a release is always input; a blocked canvas shows no cursor.
    assert!(c.pointer(PointerKind::Down, Button::Left, x, y, NO_MODS));
    assert!(c.pointer(PointerKind::Up, Button::Left, x, y, NO_MODS));
    c.toggle_projects_overlay();
    assert!(c.canvas_blocked());
    assert!(!at(&mut c, None, x + 15.0, y + 5.0, ALT), "blocked canvas");
}

/// Blocks until `wanted` sits in `events`; no settle is called, so only a
/// wake from the worker can put it there.
fn wait_for_event(events: &Arc<Mutex<Vec<ShellEvent>>>, wanted: ShellEvent) {
    let start = Instant::now();
    while !events.lock().unwrap().contains(&wanted) {
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "the worker sent no {wanted:?}"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn event_count(events: &Arc<Mutex<Vec<ShellEvent>>>, wanted: &ShellEvent) -> usize {
    events
        .lock()
        .unwrap()
        .iter()
        .filter(|e| *e == wanted)
        .count()
}

/// Waits for `wanted`, then checks the worker sent it exactly once.
fn expect_one_wake(events: &Arc<Mutex<Vec<ShellEvent>>>, wanted: ShellEvent) {
    wait_for_event(events, wanted.clone());
    assert_eq!(event_count(events, &wanted), 1, "one {wanted:?} per worker");
}

/// Waits until no thumbnail decode is in flight, so a later wake count
/// holds only the decodes a test starts itself.
fn settle_thumbnails_idle(c: &mut AppController) {
    while !c.settle_thumbnails() {
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// A thumbnail decode that returns once `release` is sent, so a test decides
/// when the worker parks its result.
fn held_thumbnail(c: &mut AppController, index: usize) -> std::sync::mpsc::Sender<()> {
    let (release, gate) = std::sync::mpsc::channel::<()>();
    c.request_thumbnail_for_test(index, move || {
        gate.recv().expect("the test releases the decode");
        None
    });
    release
}

#[test]
fn completion_wakes_the_sink_for_a_session_open() {
    let mut c = scratch_controller("wake_session");
    c.set_resident_tile_size_for_test(16);
    let events = record_events(&mut c);
    open_fused_tab_on(&mut c, "wake_session", 3, None);

    // The settle inside the fuse helper installed the session; the wake came
    // first and `EditorChanged` after it.
    assert!(c.edit_session().is_some(), "the session installed");
    let seen = events.lock().unwrap();
    let ready = seen.iter().position(|e| *e == ShellEvent::EditSessionReady);
    let changed = seen.iter().rposition(|e| *e == ShellEvent::EditorChanged);
    assert!(
        ready.is_some_and(|ready| changed.is_some_and(|changed| ready < changed)),
        "the wake precedes the installed session's EditorChanged: {seen:?}"
    );
    assert_eq!(
        seen.iter()
            .filter(|e| **e == ShellEvent::EditSessionReady)
            .count(),
        1
    );
}

#[test]
fn completion_wakes_the_sink_for_a_frame_set_reopen() {
    let mut c = scratch_controller("wake_reopen");
    c.set_resident_tile_size_for_test(16);
    open_fused_tab_on(&mut c, "wake_reopen", 3, None);
    let events = record_events(&mut c);
    c.install_performance(memory_cap("1048576"));
    assert!(!c.settle_edit_session(), "the re-open starts");
    expect_one_wake(&events, ShellEvent::EditSessionReady);
    assert!(c.settle_edit_session(), "the parked re-open installs");
}

#[test]
fn completion_wakes_the_sink_for_a_tab_closed_before_the_worker_finished() {
    let mut c = scratch_controller("wake_closed");
    open_fused_tab_on(&mut c, "wake_closed", 3, None);
    settle_thumbnails_idle(&mut c);
    let events = record_events(&mut c);
    let release = held_thumbnail(&mut c, 0);
    c.close_project(0);
    release.send(()).unwrap();
    expect_one_wake(&events, ShellEvent::ThumbnailsReady);
    assert!(c.settle_thumbnails(), "the closed tab's decode is dropped");
}

#[test]
fn completion_wakes_the_sink_for_origin_readers() {
    let mut c = scratch_controller("wake_origin");
    c.set_resident_tile_size_for_test(16);
    open_fused_tab_on(&mut c, "wake_origin", 3, None);
    c.set_pane_geometry(LEFT, RIGHT);
    common::paint(&mut c, dab(1, (30, 30), 5.0, BrushMode::Lighten, 1.0));
    common::settle_region_renders(&mut c);
    c.set_overlay_on(true);
    let events = record_events(&mut c);
    c.ensure_origin_readers();
    assert!(c.take_origin_started(), "the readers start opening");
    expect_one_wake(&events, ShellEvent::OriginReadersReady);
    assert!(c.settle_origin_readers());
}

#[test]
fn completion_wakes_the_sink_for_a_thumbnail_batch() {
    let mut c = scratch_controller("wake_thumbnail");
    let events = record_events(&mut c);
    open_fused_tab_on(&mut c, "wake_thumbnail", 3, None);
    expect_one_wake(&events, ShellEvent::ThumbnailsReady);
    assert!(c.settle_thumbnails());
}

#[test]
fn completion_wakes_the_sink_for_a_checkpoint_render() {
    let path = saved_lighten_row("wake_render", "mantis-64");
    let mut r = reopen(&path, "wake_render_reopened");
    let events = record_events(&mut r);
    assert_eq!(r.materialize_active_tab_planes(), None, "the row renders");
    expect_one_wake(&events, ShellEvent::CheckpointRenderReady);
    assert!(r.settle_checkpoint_render());
}

#[test]
fn completion_wakes_the_sink_for_a_checkpoint_source_render() {
    let mut c = editor_over_several_checkpoints("wake_source");
    let key = checkpoint_keys(&c)[1].clone();
    let events = record_events(&mut c);
    c.select_image_row(checkpoint_row(&c, &key));
    expect_one_wake(&events, ShellEvent::EditSessionReady);
    common::settle_session(&mut c);
    assert_eq!(
        c.stroke_source(),
        Some(StrokeSource::Checkpoint(key)),
        "the settled render is a stroke source"
    );
}

#[test]
fn completion_wakes_the_sink_for_an_export() {
    let mut c = scratch_controller("wake_export");
    let events = record_events(&mut c);
    open_fused_tab_on(&mut c, "wake_export", 3, None);
    c.checkpoint_export_requested();
    c.export_select_format("PNG");
    let target = common::tree("wake_export_out").join("out.png");
    c.export_confirmed(|_| Some(target.clone()));
    assert!(c.take_export_started(), "the export starts");
    expect_one_wake(&events, ShellEvent::ExportReady);
    assert!(c.settle_export());
    assert!(target.exists(), "the export wrote its file");
}

#[test]
fn completion_wakes_the_sink_set_after_the_worker_was_spawned() {
    let mut c = scratch_controller("wake_late_sink");
    open_fused_tab_on(&mut c, "wake_late_sink", 3, None);
    settle_thumbnails_idle(&mut c);
    let release = held_thumbnail(&mut c, 0);
    let events = record_events(&mut c);
    release.send(()).unwrap();
    expect_one_wake(&events, ShellEvent::ThumbnailsReady);
    assert!(c.settle_thumbnails());
}

/// A project saved after two fuses of three synthetic DNG frames, and the frames.
fn saved_raw_project(name: &str) -> (PathBuf, common::RawFiles) {
    let files = common::raw_files(name);
    let mut c = scratch_controller(name);
    assert!(matches!(
        common::open_and_settle(&mut c, &files.sources),
        OpenOutcome::Opened(_)
    ));
    c.set_align_algorithm("dummy-align");
    for _ in 0..2 {
        assert!(c.start_fuse());
        settle_all(&mut c);
    }
    let path = save_to_proposed(&mut c);
    (path, files)
}

/// A controller with `project` open and a fresh scratch root, which it
/// returns.
fn reopen_raw_project(project: &Path, name: &str) -> (AppController, PathBuf) {
    let root = common::tree(&format!("{name}_scratch"));
    let mut c = AppController::new();
    c.set_scratch_root_for_test(root.clone());
    assert!(matches!(
        common::open_and_settle(&mut c, &[project.to_path_buf()]),
        OpenOutcome::Opened(_)
    ));
    (c, root)
}

/// The files of the store directories under `<root>/developed`.
fn developed_files(root: &Path) -> Vec<PathBuf> {
    let Ok(dirs) = fs::read_dir(root.join("developed")) else {
        return Vec::new();
    };
    dirs.flatten()
        .filter_map(|dir| fs::read_dir(dir.path()).ok())
        .flat_map(|files| files.flatten().map(|file| file.path()))
        .collect()
}

#[test]
fn reopened_raw_project_rebuilds_the_developed_store() {
    let (path, _files) = saved_raw_project("raw_store_rebuild");
    let (mut c, root) = reopen_raw_project(&path, "raw_store_rebuild_reopen");
    common::enter_editor(&mut c);

    let start = Instant::now();
    while developed_files(&root).len() < 3 {
        assert!(
            start.elapsed() < Duration::from_secs(60),
            "the store was not filled"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(fs::read_dir(root.join("developed")).unwrap().count(), 1);

    let first = Arc::downgrade(&session_reader(&c));
    let developed = session_reader(&c).develop_counts();
    for row in 0..c.checkpoints_panel().entries.len() {
        c.select_checkpoint_row(row);
    }
    common::enter_editor(&mut c);
    let second = session_reader(&c);
    assert!(
        first
            .upgrade()
            .is_some_and(|first| Arc::ptr_eq(&first, &second)),
        "a row switch keeps the session's reader"
    );
    assert_eq!(second.develop_counts(), developed, "no develop");
    assert_eq!(
        second.developed_store().map(|store| store.stored()),
        Some(3)
    );
    assert_eq!(developed_files(&root).len(), 3, "the store was kept");
    assert_eq!(fs::read_dir(root.join("developed")).unwrap().count(), 1);

    drop(second);
    c.close_project(0);
    let start = Instant::now();
    while root.join("developed").read_dir().unwrap().count() > 0 {
        assert!(
            start.elapsed() < Duration::from_secs(60),
            "closing the project left the store"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The app's quit removes the store directory the fill wrote, though the
/// session's reader (and with it the store) is still held.
#[test]
fn quitting_removes_the_developed_store_this_process_wrote() {
    let (path, _files) = saved_raw_project("raw_store_quit");
    let (mut c, root) = reopen_raw_project(&path, "raw_store_quit_reopen");
    common::enter_editor(&mut c);
    let start = Instant::now();
    while developed_files(&root).len() < 3 {
        assert!(
            start.elapsed() < Duration::from_secs(60),
            "the store was not filled"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let held = session_reader(&c);
    assert_eq!(fs::read_dir(root.join("developed")).unwrap().count(), 1);

    assert_eq!(c.remove_own_stores(), 1, "one store directory went");
    assert_eq!(
        fs::read_dir(root.join("developed")).unwrap().count(),
        0,
        "the directory is gone while the reader is still held"
    );
    drop(held);
}

/// The background sharp-areas count of a RAW project at the default develop
/// precision reads through the editor session's reader once it exists, so a
/// frame it reads is developed once for the count and the pane alike. With no
/// room for a store, that read is what the reader's counts show.
#[test]
fn the_sharp_areas_count_reads_through_the_sessions_reader() {
    use focusforge_core::pipeline::VolumeSpace;

    let (path, _files) = saved_raw_project("raw_count_shares");
    let root = common::tree("raw_count_shares_scratch");
    let mut c = AppController::new();
    c.set_scratch_root_for_test(root);
    c.set_free_space_probe_for_test(Arc::new(|_| {
        Ok(VolumeSpace {
            volume: "scratch".into(),
            free: 0,
        })
    }));
    c.set_analytics_background(true);
    c.set_analytics_tile_pause(Duration::from_secs(30));
    assert!(matches!(
        common::open_and_settle(&mut c, &[path]),
        OpenOutcome::Opened(_)
    ));
    common::enter_editor(&mut c);

    let reader = session_reader(&c);
    let start = Instant::now();
    while reader.develop_counts() != Some(vec![1, 1, 1]) {
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "the count did not read through the session's reader: {:?}",
            reader.develop_counts()
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// A scroll during the sharp-areas count holds it and the hold ends by
/// itself, with no timer or other event to release it; the finished count is
/// the one an undisturbed run gives.
#[test]
fn the_sharp_areas_count_is_unchanged_by_a_scroll_during_it() {
    use focusforge_gui::analytics::AnalyticsView;

    let finished = |name: &str, scroll: bool| {
        let mut c = AppController::new();
        c.set_analytics_background(true);
        c.set_analytics_tile_size(96);
        c.set_analytics_tile_pause(Duration::from_millis(40));
        common::open_frames_from(&mut c, "mantis-64", name, 3);
        c.toggle_analytics();
        c.close_analytics();
        let start = Instant::now();
        let mut held = false;
        while !matches!(c.analytics_view(), AnalyticsView::Rows(..)) {
            assert!(
                start.elapsed() < Duration::from_secs(20),
                "the count did not finish: {:?}",
                c.analytics_view()
            );
            if scroll && !held {
                c.wheel(0.0, 60.0, 0.0, 0.0, CTRL);
                held = c.analytics_held_at_for_test(Instant::now()) == Some(true);
            }
            c.settle_analytics();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(held, scroll, "the scroll held the running count");
        c.analytics_view().clone()
    };
    assert_eq!(
        finished("count_scrolled", true),
        finished("count_quiet", false)
    );
}

#[test]
fn raw_store_without_disk_space_falls_back_to_develop() {
    use focusforge_core::pipeline::VolumeSpace;

    let (path, files) = saved_raw_project("raw_store_no_space");
    let (mut c, root) = reopen_raw_project(&path, "raw_store_no_space_reopen");
    let needed = focusforge_core::io::open_frame_set_with(
        &files.sources,
        job::host_budget(),
        Some(job::RawPrecision::F16),
    )
    .expect("the frames open")
    .reader
    .develop_scratch_bytes()
    .expect("the store size is known");
    let free = needed - 1;
    c.set_free_space_probe_for_test(Arc::new(move |_| {
        Ok(VolumeSpace {
            volume: "scratch".into(),
            free,
        })
    }));
    common::enter_editor(&mut c);

    assert!(!root.join("developed").exists(), "no store directory");
    let warning = c
        .notifications()
        .iter()
        .find(|n| {
            n.title
                == focusforge_gui::texts::Text::new(focusforge_gui::texts::TextKey::LowDiskSpace)
        })
        .expect("the shortfall is published")
        .clone();
    assert_eq!(warning.kind, focusforge_gui::notifications::Kind::Warning);
    assert_eq!(
        warning.action,
        Some(focusforge_gui::notifications::NotificationAction::ChangeWorkingFolder),
        "the low-space warning offers to change the working folder"
    );
    assert_eq!(
        focusforge_gui::texts::english(&warning.message),
        format!(
            "{} has {:.1} GB free, {:.1} GB needed. Switching frames will be slower.",
            std::path::absolute(&root)
                .expect("the scratch root is absolutizable")
                .display(),
            free as f64 / 1e9,
            needed as f64 / 1e9
        )
    );
    let reader = session_reader(&c);
    let one = job::Rect::new(0, 0, 1, 1);
    for index in 0..3 {
        reader
            .read(ReadReq::plain(index, one), (&mut [0u16; 3][..]).into())
            .expect("the frame develops on the way");
    }
    assert_eq!(reader.develop_counts(), Some(vec![1, 1, 1]));
    assert!(!root.join("developed").exists(), "still no store directory");
}

#[test]
fn a_jpeg_tab_starts_no_developed_fill() {
    use focusforge_core::pipeline::VolumeSpace;

    let sources = jpeg_frames("jpeg_no_fill_frames");
    let mut c = scratch_controller("jpeg_no_fill");
    assert!(matches!(
        common::open_and_settle(&mut c, &sources),
        OpenOutcome::Opened(_)
    ));
    c.set_align_algorithm("dummy-align");
    assert!(c.start_fuse());
    settle_all(&mut c);
    let path = save_to_proposed(&mut c);

    let (mut c, root) = reopen_raw_project(&path, "jpeg_no_fill_reopen");
    c.set_free_space_probe_for_test(Arc::new(|_| {
        Ok(VolumeSpace {
            volume: "scratch".into(),
            free: 0,
        })
    }));
    common::enter_editor(&mut c);

    assert!(!root.join("developed").exists(), "no store directory");
    assert!(
        c.notifications().iter().all(|n| n.title
            != focusforge_gui::texts::Text::new(focusforge_gui::texts::TextKey::LowDiskSpace)),
        "no disk warning"
    );
}

/// Quitting ends the sharp-areas count and waits for it: nothing of it still
/// reads the session's frames while the process tears its devices down.
#[test]
fn quitting_waits_for_the_sharp_count_and_lets_go_of_the_sessions_reader() {
    use focusforge_core::pipeline::VolumeSpace;

    let (path, _files) = saved_raw_project("raw_count_quit");
    let root = common::tree("raw_count_quit_scratch");
    let mut c = AppController::new();
    c.set_scratch_root_for_test(root);
    c.set_free_space_probe_for_test(Arc::new(|_| {
        Ok(VolumeSpace {
            volume: "scratch".into(),
            free: 0,
        })
    }));
    c.set_analytics_background(true);
    c.set_analytics_tile_pause(Duration::from_millis(300));
    assert!(matches!(
        common::open_and_settle(&mut c, &[path]),
        OpenOutcome::Opened(_)
    ));
    common::enter_editor(&mut c);

    let reader = session_reader(&c);
    let start = Instant::now();
    while reader.develop_counts() == Some(vec![0, 0, 0]) {
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "the count did not start reading"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(Arc::strong_count(&reader), 3, "the count holds the reader");

    c.stop_background_work();
    assert_eq!(
        Arc::strong_count(&reader),
        2,
        "the count ended and let the reader go"
    );
}

/// A count in flight yields to a frame switch: held while an exact pane read
/// is pending and from a canvas action until the interaction interval after
/// it, and let go once neither holds.
#[test]
fn background_work_yields_to_a_pending_frame_switch() {
    use focusforge_core::pipeline::VolumeSpace;

    let (path, _files) = saved_raw_project("raw_count_held");
    let root = common::tree("raw_count_held_scratch");
    let mut c = AppController::new();
    c.set_scratch_root_for_test(root);
    c.set_free_space_probe_for_test(Arc::new(|_| {
        Ok(VolumeSpace {
            volume: "scratch".into(),
            free: 0,
        })
    }));
    c.set_analytics_background(true);
    c.set_analytics_tile_pause(Duration::from_millis(300));
    assert!(matches!(
        common::open_and_settle(&mut c, &[path]),
        OpenOutcome::Opened(_)
    ));
    common::enter_editor(&mut c);
    let held = |c: &AppController, at: Instant| c.analytics_held_at_for_test(at);
    let later = Instant::now() + job::INTERACTION_QUIET * 10;
    assert_eq!(held(&c, Instant::now()), Some(false), "nothing holds it");

    c.set_exact_read_pending(true);
    assert_eq!(held(&c, later), Some(true), "an exact read waits");
    c.set_exact_read_pending(false);
    assert_eq!(held(&c, later), Some(false), "the read landed");

    let begun = Instant::now();
    c.wheel(0.0, 60.0, 0.0, 0.0, CTRL);
    let stepped = Instant::now();
    let inside = |begun: Instant| begun + job::INTERACTION_QUIET - Duration::from_micros(1);
    assert_eq!(
        held(&c, inside(begun)),
        Some(true),
        "a source step holds the count for the interval"
    );
    assert_eq!(
        held(&c, stepped + job::INTERACTION_QUIET),
        Some(false),
        "the hold ends by itself after the interval"
    );
    assert_eq!(
        c.previews_held_at_for_test(inside(begun)),
        Some(true),
        "a source step holds the thumbnail renders for the interval"
    );
    assert_eq!(
        c.previews_held_at_for_test(stepped + job::INTERACTION_QUIET),
        Some(false),
        "the thumbnail hold ends by itself too"
    );

    let begun = Instant::now();
    c.wheel(0.0, 60.0, 0.0, 0.0, CTRL);
    let stepped_again = Instant::now();
    assert_eq!(
        held(&c, inside(begun)),
        Some(true),
        "a second step inside the interval restarts it"
    );
    assert_eq!(
        held(&c, stepped_again + job::INTERACTION_QUIET),
        Some(false),
        "the interval after the last step passed"
    );

    c.set_exact_read_pending(true);
    assert_eq!(
        held(&c, later),
        Some(true),
        "a pending exact read holds past the interval"
    );
    c.set_exact_read_pending(false);
    assert_eq!(held(&c, later), Some(false), "both let go");

    c.stop_background_work();
    c.wheel(0.0, 60.0, 0.0, 0.0, CTRL);
    assert_eq!(
        held(&c, Instant::now()),
        None,
        "a finished count has no control to hold"
    );
}

// --- Frame metadata, thumbnails and compactions read off the event loop. --

/// A compaction that runs until the returned sender sends; the flag turns
/// true as it finishes.
fn held_compaction() -> (
    std::sync::mpsc::Sender<()>,
    Arc<std::sync::atomic::AtomicBool>,
    std::thread::JoinHandle<()>,
) {
    let (release, wait) = std::sync::mpsc::channel::<()>();
    let finished = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = Arc::clone(&finished);
    let handle = std::thread::spawn(move || {
        let _ = wait.recv();
        flag.store(true, std::sync::atomic::Ordering::SeqCst);
    });
    (release, finished, handle)
}

#[test]
fn open_paths_does_not_wait_for_a_compaction() {
    let folder = tree("controller_open_past_compaction");
    copy_frame(&folder, "00.tif", 0);
    copy_frame(&folder, "01.tif", 1);
    let mut controller = AppController::new();
    let (release, finished, handle) = held_compaction();
    controller.hold_compaction_for_test(handle);
    // Releases the compaction even when `open_paths` waits for it, so a
    // regression fails the assertion below instead of hanging.
    let fallback = release.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(5));
        let _ = fallback.send(());
    });

    let load = controller
        .open_paths(std::slice::from_ref(&folder))
        .expect("a folder starts a load");
    assert!(
        !finished.load(std::sync::atomic::Ordering::SeqCst),
        "open_paths returns while the compaction still runs"
    );
    assert!(controller.load_in_flight(), "the load is in flight");
    std::thread::sleep(Duration::from_millis(300));
    assert!(!load.is_finished(), "the load waits for the compaction");
    assert!(
        controller.settle_open().is_none(),
        "nothing is parked while the compaction runs"
    );

    release.send(()).expect("the compaction is still waiting");
    load.join().expect("the load worker did not panic");
    assert!(finished.load(std::sync::atomic::Ordering::SeqCst));
    assert!(
        matches!(controller.settle_open(), Some(OpenOutcome::Opened(_))),
        "the load lands once the compaction finished"
    );

    let (release, finished, handle) = held_compaction();
    controller.hold_compaction_for_test(handle);
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(100));
        let _ = release.send(());
    });
    controller.finish_compactions();
    assert!(
        finished.load(std::sync::atomic::Ordering::SeqCst),
        "the session end waits for a compaction held after the open"
    );
}

/// The path, time text, position and unresolved mark of every frame row.
fn frame_row_meta(rows: &[ImageRow]) -> Vec<(PathBuf, String, Option<usize>, bool)> {
    rows.iter()
        .filter(|row| matches!(row.kind, RowKind::Frame))
        .map(|row| {
            (
                row.path.clone(),
                row.trailing_text.clone(),
                row.frame,
                row.unresolved,
            )
        })
        .collect()
}

#[test]
fn add_frames_rows_match_a_direct_metadata_read() {
    let mut controller = common::controller_with_frames("controller_add_meta", 3);
    let frames_dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("controller_add_meta_frames");
    // Before the first checkpoint a removal applies at once; the removed
    // frame's metadata stays cached.
    controller.remove_frame(2);
    let incoming = tree("controller_add_meta_incoming");
    copy_frame(&incoming, "dup.tif", 1);
    focusforge_core::io::test_frames::write_frame_with_capture_time(
        &incoming.join("new.tif"),
        8,
        4,
        Some("2026:08:29 18:42:41"),
    )
    .unwrap();
    common::add_and_settle(
        &mut controller,
        &[
            incoming.join("dup.tif"),
            incoming.join("new.tif"),
            frames_dir.join("02.tif"),
        ],
    )
    .expect("TIFF frames join a TIFF tab");
    controller.confirm_frame_change();

    let panel = controller.images_panel();
    let frames: Vec<PathBuf> = frame_row_meta(&panel.rows)
        .into_iter()
        .map(|(path, ..)| path)
        .collect();
    assert_eq!(
        frames,
        vec![
            frames_dir.join("00.tif"),
            incoming.join("dup.tif"),
            incoming.join("new.tif"),
            frames_dir.join("02.tif"),
        ],
        "the replacement takes frame 1's place and both adds append"
    );
    let direct = focusforge_gui::images::read_metadata(&frames);
    let (meta, _) = controller.tab_reads_for_test(0);
    for frame in &frames {
        assert_eq!(meta.get(frame), direct.get(frame), "{}", frame.display());
    }
    let direct_rows =
        focusforge_gui::images::build_model(&frames, &[false; 4], None, false, &direct, 1.0, None)
            .rows;
    assert_eq!(frame_row_meta(&panel.rows), frame_row_meta(&direct_rows));
}

#[test]
fn two_stack_open_thumbnails_match_in_order() {
    // Absolute, as opening records the frames: Windows resolves the `..` here.
    let root =
        std::path::absolute(common::workspace_root().join("fixtures/open-two-stacks")).unwrap();
    let mut controller = AppController::new();
    assert!(matches!(
        common::open_and_settle(&mut controller, std::slice::from_ref(&root)),
        OpenOutcome::Question(..)
    ));
    assert!(matches!(
        common::answer_and_settle(&mut controller, OpenAs::NProjects),
        OpenOutcome::Opened(_)
    ));
    for (index, stack) in ["a", "b"].into_iter().enumerate() {
        let dir = root.join(stack);
        let frames: Vec<PathBuf> = ["00.tif", "01.tif", "02.tif"]
            .iter()
            .map(|name| dir.join(name))
            .collect();
        let mut project = focusforge_gui::entry::GuiProject::Unsaved(
            focusforge_core::io::one_group(&dir, frames.clone()),
        );
        let expected = focusforge_gui::overlay::render_thumbnail(&mut project, &frames)
            .expect("the stack's first frame decodes");
        let (meta, thumbnail) = controller.tab_reads_for_test(index);
        let thumbnail = thumbnail.expect("the tab carries its thumbnail");
        assert_eq!(
            (thumbnail.width, thumbnail.height),
            (expected.width, expected.height),
            "tab {index} is stack {stack}"
        );
        assert!(
            thumbnail.rgba == expected.rgba,
            "tab {index} shows stack {stack}'s pixels"
        );
        assert_eq!(meta, &focusforge_gui::images::read_metadata(&frames));
    }
}

/// Writes one 8 x 4 frame per `(subfolder, name, capture time)` under `root`
/// and returns the paths in that order.
fn timed_frames(root: &Path, frames: &[(&str, &str, Option<&str>)]) -> Vec<PathBuf> {
    frames
        .iter()
        .map(|(dir, name, when)| {
            let dir = root.join(dir);
            fs::create_dir_all(&dir).unwrap();
            let path = dir.join(name);
            focusforge_core::io::test_frames::write_frame_with_capture_time(&path, 8, 4, *when)
                .unwrap();
            path
        })
        .collect()
}

#[test]
fn one_project_answer_keeps_capture_times() {
    let root = tree("controller_one_project_times");
    let frames = timed_frames(
        &root,
        &[
            ("a", "00.tif", Some("2026:08:29 18:42:41")),
            ("a", "01.tif", Some("2026:08:29 18:42:43")),
            ("b", "00.tif", Some("2026:08:29 19:10:00")),
            ("b", "01.tif", None),
        ],
    );
    let mut controller = AppController::new();
    assert!(matches!(
        common::open_and_settle(&mut controller, std::slice::from_ref(&root)),
        OpenOutcome::Question(..)
    ));
    assert!(matches!(
        common::answer_and_settle(&mut controller, OpenAs::OneProject),
        OpenOutcome::Opened(_)
    ));
    let (meta, _) = controller.tab_reads_for_test(0);
    assert_eq!(meta, &focusforge_gui::images::read_metadata(&frames));
    assert!(
        meta[&frames[0]].time.is_some(),
        "a timed frame keeps its time"
    );
    assert!(
        meta[&frames[3]].time.is_none(),
        "the untimed frame has none"
    );
}

#[test]
fn added_frame_removed_before_read_is_unresolved() {
    // The load worker: a frame removed after the walk read its time.
    let root = tree("controller_removed_before_read");
    let frames = timed_frames(
        &root,
        &[
            ("a", "00.tif", Some("2026:08:29 18:42:41")),
            ("b", "00.tif", Some("2026:08:29 19:10:00")),
        ],
    );
    let mut controller = AppController::new();
    assert!(matches!(
        common::open_and_settle(&mut controller, std::slice::from_ref(&root)),
        OpenOutcome::Question(..)
    ));
    fs::remove_file(&frames[1]).unwrap();
    assert!(matches!(
        common::answer_and_settle(&mut controller, OpenAs::OneProject),
        OpenOutcome::Opened(_)
    ));
    let (meta, _) = controller.tab_reads_for_test(0);
    assert_eq!(
        meta.get(&frames[1]),
        Some(&focusforge_gui::images::FrameMeta {
            time: None,
            unresolved: true,
        }),
        "a removed frame is unresolved and untimed"
    );

    // The import worker: a RAW frame whose header does not parse.
    let raw_dir = tree("controller_truncated_raw");
    let source = common::workspace_root().join("fixtures/panasonic-lx7-rw2/frame.rw2");
    fs::copy(&source, raw_dir.join("frame.rw2")).unwrap();
    let truncated = raw_dir.join("truncated.rw2");
    fs::write(&truncated, &fs::read(&source).unwrap()[..64]).unwrap();
    let mut controller = AppController::new();
    assert!(matches!(
        common::open_and_settle(&mut controller, &[raw_dir.join("frame.rw2")]),
        OpenOutcome::Opened(_)
    ));
    let events = install_load_sink(&mut controller);
    common::add_and_settle(&mut controller, std::slice::from_ref(&truncated))
        .expect("a RAW file joins a RAW tab");
    assert!(
        events
            .lock()
            .unwrap()
            .iter()
            .any(|event| matches!(event, ShellEvent::ImportReady)),
        "the worker reports its scan"
    );
    let (meta, _) = controller.tab_reads_for_test(0);
    assert_eq!(
        meta.get(&truncated),
        Some(&focusforge_gui::images::FrameMeta {
            time: None,
            unresolved: false,
        }),
        "an unparseable RAW header is untimed"
    );
}

/// Opens eight `mantis-64` frames into the image list with `viewport` px of
/// list showing, running `between` after the load worker finished and before
/// the load settles. The opening is pending right after the settle.
fn settle_an_opening(
    name: &str,
    viewport: f32,
    between: impl FnOnce(&mut AppController, &Path),
) -> AppController {
    let mut controller = scratch_controller(name);
    controller.set_align_algorithm("dummy-align");
    controller.install_appearance(AppearanceSettings {
        presentation: SourcePresentation::ImageList,
        ..AppearanceSettings::default()
    });
    controller.set_images_viewport_height(viewport);
    let root = tree(&format!("{name}_frames"));
    for i in 0..8 {
        common::copy_frame_from("mantis-64", &root, &format!("{i:02}.tif"), i % 3);
    }
    controller
        .open_paths(std::slice::from_ref(&root))
        .expect("the load starts")
        .join()
        .expect("the load worker did not panic");
    between(&mut controller, &root);
    assert!(matches!(
        controller.settle_open(),
        Some(OpenOutcome::Opened(_))
    ));
    assert!(
        controller.opening_pending(),
        "{name}: pending after the settle"
    );
    controller
}

/// Polls the preview outcomes until `done` holds, for at most ten seconds.
fn poll_previews_until(
    controller: &mut AppController,
    label: &str,
    done: impl Fn(&AppController) -> bool,
) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !done(controller) {
        assert!(
            Instant::now() < deadline,
            "{label}: previews did not settle"
        );
        controller.poll_source_previews();
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn opening_state_ends_on_every_preview_and_frame_outcome() {
    let ended = |controller: &AppController, label: &str| {
        assert!(!controller.opening_pending(), "{label}: the opening ended");
        assert!(!controller.load_in_flight(), "{label}: no load in flight");
    };

    // Both parts: the visible preview renders, then the first frame lands.
    let mut c = settle_an_opening("opening_renders", IMAGE_LIST_ROW_HEIGHT, |_, _| {});
    poll_previews_until(&mut c, "renders", |c| {
        c.source_preview_snapshot().scheduled == 0
    });
    assert!(c.source_preview_snapshot().cache_entries > 0);
    assert!(
        c.opening_pending(),
        "renders: the first frame is still pending"
    );
    c.set_exact_read_pending(true);
    assert!(c.opening_pending(), "renders: the frame read is queued");
    c.set_exact_read_pending(false);
    ended(&c, "renders");
    c.set_exact_read_pending(true);
    ended(&c, "a later read after the opening");

    // A first frame read that fails ends it the same way: the canvas reports
    // no exact read pending either way.
    let mut c = settle_an_opening("opening_frame_only", 0.0, |_, _| {});
    c.set_exact_read_pending(false);
    ended(&c, "frame only");

    // The visible preview fails to read.
    let mut c = settle_an_opening("opening_read_fails", IMAGE_LIST_ROW_HEIGHT, |_, root| {
        for i in 0..8 {
            std::fs::write(root.join(format!("{i:02}.tif")), b"II*\0").unwrap();
        }
    });
    c.set_exact_read_pending(false);
    poll_previews_until(&mut c, "read fails", |c| !c.opening_pending());
    ended(&c, "read fails");
    assert_eq!(
        c.source_preview_snapshot().cache_entries,
        0,
        "read fails: nothing rendered"
    );

    // The visible preview is refused as over budget.
    let mut c = settle_an_opening("opening_over_budget", IMAGE_LIST_ROW_HEIGHT, |c, _| {
        c.set_host_memory_cap("1KiB");
    });
    c.set_exact_read_pending(false);
    poll_previews_until(&mut c, "over budget", |c| !c.opening_pending());
    ended(&c, "over budget");
    assert_eq!(
        c.source_preview_snapshot().cache_entries,
        0,
        "over budget: nothing rendered"
    );

    // The visible row scrolls into the prefetch rows before its preview
    // settles: still requested, no longer visible.
    let mut c = settle_an_opening("opening_scrolled_away", IMAGE_LIST_ROW_HEIGHT, |_, _| {});
    c.set_exact_read_pending(false);
    c.images_viewport_scrolled(IMAGE_LIST_ROW_HEIGHT);
    assert!(c.source_preview_snapshot().scheduled > 1);
    ended(&c, "scrolled away");

    // A job start empties the preview window.
    let mut c = settle_an_opening("opening_job_starts", IMAGE_LIST_ROW_HEIGHT, |_, _| {});
    assert!(c.start_fuse());
    ended(&c, "job started");
    common::settle_all(&mut c);
    ended(&c, "job settled");

    // The opened tab closes, or another tab is selected.
    let mut c = settle_an_opening("opening_tab_closes", IMAGE_LIST_ROW_HEIGHT, |_, _| {});
    c.close_project(0);
    ended(&c, "tab closed");
    let mut c = settle_an_opening("opening_tab_switches", IMAGE_LIST_ROW_HEIGHT, |_, _| {});
    c.select_plus();
    ended(&c, "tab switched");
    c.select_project(0);
    ended(&c, "switched back");

    // A refused open replaces the opening instead of inheriting it.
    let mut c = settle_an_opening("opening_then_refused", IMAGE_LIST_ROW_HEIGHT, |_, _| {});
    let empty = tree("opening_then_refused_empty");
    assert!(matches!(
        common::open_and_settle(&mut c, &[empty]),
        OpenOutcome::Refused(_)
    ));
    ended(&c, "refused open");
}

/// The scratch root `common::controller_with_frames(name, ..)` uses.
fn kept_scratch(name: &str) -> std::path::PathBuf {
    std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("{name}_scratch"))
}

/// The files of the scratch `sources` directory, sorted.
fn render_files(name: &str) -> Vec<std::path::PathBuf> {
    let mut files: Vec<std::path::PathBuf> = fs::read_dir(kept_scratch(name).join("sources"))
        .map_or_else(
            |_| Vec::new(),
            |dir| dir.filter_map(|entry| Some(entry.ok()?.path())).collect(),
        );
    files.sort();
    files
}

/// Makes the volume report `free` bytes of free space.
fn set_free_space(c: &mut AppController, free: u64) {
    use focusforge_core::pipeline::VolumeSpace;
    c.set_free_space_probe_for_test(Arc::new(move |_| {
        Ok(VolumeSpace {
            volume: "scratch".into(),
            free,
        })
    }));
}

/// A tab holding a fuse and `retouches` retouched results after it (rows
/// `held:0`, `held:1` ..), in the editor or, when `editing` is false, in
/// stacking, with room for every render it keeps.
fn tab_with_results(name: &str, retouches: usize, editing: bool) -> AppController {
    let mut c = common::controller_with_frames(name, 3);
    c.set_resident_tile_size_for_test(16);
    c.set_pane_geometry(LEFT, RIGHT);
    common::fuse(&mut c);
    for i in 0..retouches {
        common::open_session(&mut c);
        common::retouch(&mut c, &[20 + 8 * i as i32]);
    }
    common::open_session(&mut c);
    c.set_pane_geometry(LEFT, RIGHT);
    assert!(c.plane_draw().is_some(), "both panes are installed");
    set_free_space(&mut c, u64::MAX / 4);
    if !editing {
        common::stop_editing(&mut c);
    }
    c
}

fn choose(c: &mut AppController, key: &str) {
    let row = checkpoint_row(c, key);
    c.select_image_row(row);
}

/// Settles background work until the left pane shows a result's picture,
/// then until nothing but a result preview runs. Returns the picture's path.
fn settle_shown(c: &mut AppController) -> std::path::PathBuf {
    let start = std::time::Instant::now();
    loop {
        let pane = c.frame_pane();
        assert!(
            pane != Some(FramePane::Refused),
            "the result was refused: {}",
            c.frame_pane_label()
        );
        let shown = match pane {
            Some(FramePane::Checkpoint(path)) => Some(path),
            _ => None,
        };
        // A feed can start a render: none once the picture shows.
        if shown.is_none() {
            let _ = c.canvas_feed(None);
        }
        let render = c.settle_checkpoint_render();
        let session = c.settle_edit_session();
        let thumbnails = c.settle_thumbnails();
        // A held result preview never ends on its own.
        let idle = c.background_idle()
            || (c.result_preview_rendering().is_some() && render && session && thumbnails);
        if let Some(path) = &shown
            && idle
        {
            return path.clone();
        }
        assert!(
            start.elapsed() < std::time::Duration::from_secs(60),
            "never showed the result and went idle: shown {shown:?}, settled: \
             checkpoint render {render}, edit session {session}, thumbnails {thumbnails}"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

/// Chooses result `key` and settles until its picture shows.
fn show(c: &mut AppController, key: &str) -> std::path::PathBuf {
    choose(c, key);
    settle_shown(c)
}

/// Asserts that the left pane shows `path` at once and nothing runs for it.
fn assert_shown_at_once(c: &AppController, path: &std::path::Path, what: &str) {
    assert_eq!(
        c.frame_pane(),
        Some(FramePane::Checkpoint(path.to_path_buf())),
        "{what}: the kept picture shows at the click"
    );
    assert!(c.background_idle(), "{what}: no render worker started");
}

/// A tab for each mode and, saved or not, every result of it.
fn kept_result_tabs(prefix: &str) -> Vec<(String, AppController)> {
    let mut tabs = Vec::new();
    for (editing, saved) in [(true, false), (false, false), (true, true), (false, true)] {
        let name = format!("{prefix}_{editing}_{saved}");
        let mut c = tab_with_results(&name, 2, true);
        if saved {
            save_to_proposed(&mut c);
            common::open_session(&mut c);
            common::settle_region_renders(&mut c);
        }
        if !editing {
            common::stop_editing(&mut c);
        }
        tabs.push((name, c));
    }
    tabs
}

// tier: synthetic; layer: GUI controller
#[test]
fn kept_result_render_shows_on_revisit() {
    for (name, mut c) in kept_result_tabs("kept_revisit") {
        let keys = checkpoint_keys(&c);
        assert!(
            keys.len() >= 3,
            "{name}: a fuse and two retouches: {keys:?}"
        );
        for (i, key) in keys.iter().enumerate() {
            let first = show(&mut c, key);
            show(&mut c, &keys[(i + 1) % keys.len()]);
            let frame = frame_row(&c, 0);
            c.select_image_row(frame);
            assert!(matches!(c.frame_pane(), Some(FramePane::Frame(..))));
            choose(&mut c, key);
            assert_shown_at_once(&c, &first, &format!("{name}: {key}"));
        }
    }
}

// tier: synthetic; layer: GUI controller
#[test]
fn kept_result_render_matches_first_view() {
    let tile = Rect::new(16, 12, 32, 40);
    for editing in [true, false] {
        let name = format!("kept_matches_{editing}");
        let mut c = editor_over_several_checkpoints(&name);
        if !editing {
            common::stop_editing(&mut c);
        }
        let keys = checkpoint_keys(&c);
        let mut first = Vec::new();
        for key in &keys {
            show(&mut c, key);
            first.push(left_pane_tile(&c, tile));
        }
        assert!(
            first.iter().any(|samples| *samples != first[0]),
            "the results differ over the tile"
        );
        for (key, samples) in keys.iter().zip(&first) {
            choose(&mut c, key);
            assert!(
                left_pane_tile(&c, tile) == *samples,
                "{name}: the revisit of {key} shows other samples"
            );
        }
    }
}

// tier: synthetic; layer: GUI controller
#[test]
fn kept_result_held_fusion_shows_its_composite_without_a_copy() {
    for editing in [true, false] {
        let name = format!("kept_composite_{editing}");
        let mut c = editor_over_several_checkpoints(&name);
        set_free_space(&mut c, 1);
        common::settle_thumbnails(&mut c);
        if !editing {
            common::stop_editing(&mut c);
        }
        choose(&mut c, "held:0");
        let Some(FramePane::Checkpoint(composite)) = c.frame_pane() else {
            panic!(
                "{name}: the fused result shows at the click: {:?}",
                c.frame_pane()
            );
        };
        assert!(c.background_idle(), "{name}: no render worker started");
        assert!(render_files(&name).is_empty(), "{name}: no copy was made");

        // It is the result's own composite, with the samples the checked-out
        // row shows.
        common::select_panel_row(&mut c, "held:0");
        let (checked_out, _) = c
            .materialize_active_tab_planes()
            .expect("the fused row's planes");
        assert_eq!(composite, checked_out, "{name}: the row's composite");

        // Evictions never reach it.
        show(&mut c, "held:1");
        show(&mut c, "held:2");
        show(&mut c, "held:0");
        assert!(composite.is_file(), "{name}: it survives evictions");
    }

    // Dropping a source opened over an existing file leaves the file.
    let dir = common::tree("kept_composite_borrowed");
    let file = dir.join("composite.tif");
    fs::copy(common::fixture_frame("mantis-64", 0), &file).unwrap();
    drop(job::open_held_composite(&file).expect("the composite opens"));
    assert!(file.is_file(), "a borrowed picture is not deleted on drop");
}

// tier: synthetic; layer: GUI controller
#[test]
fn kept_result_renders_evict_least_recently_shown() {
    for editing in [true, false] {
        let name = format!("kept_evict_{editing}");
        let mut c = tab_with_results(&name, 3, editing);
        let (a, b, cc) = ("held:1", "held:2", "held:3");
        let path_a = show(&mut c, a);
        let size = fs::metadata(&path_a).unwrap().len();
        // Room for four renders, so half holds two.
        set_free_space(&mut c, 4 * size);
        let path_b = show(&mut c, b);
        let path_c = show(&mut c, cc);
        assert!(!path_a.exists(), "{name}: A is the least recently shown");
        assert!(path_b.is_file() && path_c.is_file(), "{name}: B and C stay");
        assert_eq!(render_files(&name).len(), 2);

        // A renders again; B was shown after C's first view, so C goes.
        show(&mut c, b);
        let again = show(&mut c, a);
        assert!(again.is_file(), "{name}: A renders again");
        assert!(!path_c.exists(), "{name}: C, not B, is evicted next");
        assert!(path_b.is_file(), "{name}: B stays");
        assert_eq!(render_files(&name).len(), 2);
    }
}

// tier: synthetic; layer: GUI controller
#[test]
fn kept_result_render_pinned_by_a_stroke_is_not_evicted() {
    let name = "kept_pinned";
    let mut c = tab_with_results(name, 3, true);
    let (pinned, x, y) = ("held:2", "held:1", "held:3");
    select_checkpoint_source(&mut c, pinned);
    let path = c
        .edit_session()
        .unwrap()
        .checkpoint_source_path(pinned)
        .expect("the render is ready")
        .to_path_buf();
    let size = fs::metadata(&path).unwrap().len();
    set_size(&mut c, 10.0);
    set_brush_through_flyout(&mut c, "softness", 0.0);
    set_look(&mut c, BrushMode::Lighten, 70);
    drag(&mut c, &[(8.0, 10.0)]);
    let painted = ops(&c).len();
    assert!(
        ops(&c).iter().any(|op| matches!(
            op,
            Op::BrushStroke { source: StrokeSource::Checkpoint(id), .. } if id == pinned
        )),
        "a stroke paints from the render: {:?}",
        ops(&c)
    );

    // Room for one render.
    set_free_space(&mut c, 2 * size);
    let path_x = show(&mut c, x);
    let path_y = show(&mut c, y);
    assert!(path.is_file(), "the render a stroke paints from stays");
    assert!(!path_x.exists(), "the other render is evicted");
    assert!(path_y.is_file());

    select_checkpoint_source(&mut c, pinned);
    assert_shown_at_once(&c, &path, "the pinned render");
    drag(&mut c, &[(22.0, 10.0)]);
    assert!(ops(&c).len() > painted, "the brush still paints from it");
}

// tier: synthetic; layer: GUI controller
#[test]
fn kept_result_renders_respect_the_free_space_probe() {
    let name = "kept_probe";
    let mut c = tab_with_results(name, 3, true);
    let path_a = show(&mut c, "held:1");
    let size = fs::metadata(&path_a).unwrap().len();
    let path_b = show(&mut c, "held:2");
    assert!(path_a.is_file(), "with room, the first render is kept");

    // Half the free space is less than one render.
    set_free_space(&mut c, size);
    let path_c = show(&mut c, "held:3");
    assert!(path_c.is_file(), "the chosen result shows");
    assert!(!path_a.exists() && !path_b.exists(), "nothing else is kept");
    assert_eq!(render_files(name), vec![path_c.clone()]);

    // The probe fails.
    c.set_free_space_probe_for_test(Arc::new(|_| Err(std::io::Error::other("no answer"))));
    let path_b = show(&mut c, "held:2");
    assert!(path_b.is_file(), "the chosen result shows");
    assert!(!path_c.exists(), "nothing beyond the choice is kept");
    assert_eq!(render_files(name), vec![path_b]);
}

// tier: synthetic; layer: GUI controller
#[test]
fn result_click_renders_are_limited() {
    for editing in [true, false] {
        let name = format!("kept_limited_{editing}");
        let mut c = tab_with_results(&name, 5, editing);
        let keys: Vec<String> = (1..=5).map(|i| format!("held:{i}")).collect();
        for key in &keys {
            choose(&mut c, key);
            assert!(
                c.checkpoint_renders_running() <= 1,
                "{name}: at most one render runs after choosing {key}"
            );
        }
        let last = settle_shown(&mut c);
        let files = render_files(&name);
        assert_eq!(files.len(), 2, "{name}: the first and the last: {files:?}");
        assert!(files.contains(&last), "{name}: the last result shows");

        // The first one was kept; the three in between never rendered.
        choose(&mut c, &keys[0]);
        assert!(c.background_idle(), "{name}: the first is kept");
        choose(&mut c, &keys[2]);
        assert_eq!(c.frame_pane(), Some(FramePane::Rendering));

        // A render a stroke paints from is not held back by a choice render.
        // The strokes of a saved row's ops paint from a picture that is not
        // kept.
        let name = format!("kept_limited_strokes_{editing}");
        let mut c = tab_with_results(&name, 3, true);
        set_free_space(&mut c, 0);
        let source = "held:1";
        select_checkpoint_source(&mut c, source);
        let path = c
            .edit_session()
            .unwrap()
            .checkpoint_source_path(source)
            .expect("the render is ready")
            .to_path_buf();
        set_size(&mut c, 10.0);
        set_brush_through_flyout(&mut c, "softness", 0.0);
        set_look(&mut c, BrushMode::Lighten, 70);
        drag(&mut c, &[(8.0, 10.0)]);
        let before = checkpoint_keys(&c);
        assert!(c.save_checkpoint());
        let painted_at = checkpoint_keys(&c)
            .iter()
            .position(|key| !before.contains(key))
            .expect("the stroke's checkpoint is listed");
        common::select_panel_row(&mut c, "held:0");
        common::settle_session(&mut c);
        show(&mut c, "held:3");
        assert!(!path.exists(), "{name}: the source render is not kept");
        save_to_proposed(&mut c);
        common::open_session(&mut c);
        common::settle_region_renders(&mut c);
        common::settle_thumbnails(&mut c);
        if !editing {
            common::stop_editing(&mut c);
            c.set_overlay_on(true);
        }
        let keys = checkpoint_keys(&c);

        c.hold_checkpoint_renders_for_test(true);
        choose(&mut c, &keys[2]);
        assert_eq!(c.checkpoint_renders_running(), 1, "{name}: the choice runs");
        common::select_panel_row(&mut c, &keys[painted_at]);
        let start = std::time::Instant::now();
        while c.checkpoint_renders_running() < 2 && start.elapsed().as_secs() < 10 {
            let _ = c.canvas_feed(None);
            let _ = c.settle_checkpoint_render();
            c.ensure_origin_readers();
            let _ = c.settle_origin_readers();
            let _ = c.settle_edit_session();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(
            c.checkpoint_renders_running(),
            2,
            "{name}: the stroke source renders beside the running choice; strokes {:?}",
            c.edit_session().map(|edit| edit.stroke_checkpoints())
        );
        c.hold_checkpoint_renders_for_test(false);
        settle_shown(&mut c);
    }
}

// tier: synthetic; layer: GUI controller
#[test]
fn kept_result_render_follows_held_changes_and_save() {
    let name = "kept_follows_save";
    let mut c = tab_with_results(name, 2, true);
    let before = checkpoint_keys(&c);
    let kept: Vec<_> = before.iter().map(|key| show(&mut c, key)).collect();
    save_to_proposed(&mut c);
    common::open_session(&mut c);
    common::settle_region_renders(&mut c);
    common::settle_thumbnails(&mut c);
    let after = checkpoint_keys(&c);
    assert_eq!(before.len(), after.len());
    assert!(
        after.iter().all(|key| !key.starts_with("held:")),
        "{after:?}"
    );
    let sources = kept_scratch(name).join("sources");
    for ((old, new), path) in before.iter().zip(&after).zip(&kept) {
        choose(&mut c, new);
        if path.starts_with(&sources) {
            assert_shown_at_once(&c, path, &format!("{old} saved as {new}"));
        } else {
            // A fuse was shown from its composite, which the save removed.
            assert_eq!(c.frame_pane(), Some(FramePane::Rendering));
        }
    }

    // A new fuse and retouch reuse the in-memory names: they show their own
    // pictures.
    common::fuse(&mut c);
    common::open_session(&mut c);
    common::retouch(&mut c, &[20]);
    common::open_session(&mut c);
    choose(&mut c, "held:1");
    assert_eq!(c.frame_pane(), Some(FramePane::Rendering));
    let fresh = settle_shown(&mut c);
    assert!(!kept.contains(&fresh), "the new result has its own render");
}

// tier: synthetic; layer: GUI controller
#[test]
fn kept_result_renders_survive_restore_and_new_fuse() {
    for editing in [true, false] {
        let name = format!("kept_survive_{editing}");
        let mut c = tab_with_results(&name, 2, editing);
        let path = show(&mut c, "held:1");

        common::select_panel_row(&mut c, "held:0");
        common::settle_session(&mut c);
        common::settle_thumbnails(&mut c);
        choose(&mut c, "held:1");
        assert_shown_at_once(&c, &path, &format!("{name}: after a restore"));

        c.set_fuse_algorithm("weighted-average");
        common::fuse(&mut c);
        common::open_session(&mut c);
        common::settle_thumbnails(&mut c);
        choose(&mut c, "held:1");
        assert_shown_at_once(&c, &path, &format!("{name}: after a new fuse"));
    }
}

// tier: synthetic; layer: GUI controller
#[test]
fn kept_result_renders_removed_on_tab_close() {
    let name = "kept_close";
    let mut c = tab_with_results(name, 3, true);
    show(&mut c, "held:1");
    show(&mut c, "held:2");
    assert_eq!(render_files(name).len(), 2);

    // A render still running at the close.
    choose(&mut c, "held:3");
    c.close_project(0);
    let start = std::time::Instant::now();
    while !c.settle_edit_session() {
        assert!(
            start.elapsed() < std::time::Duration::from_secs(60),
            "the render never settled"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert_eq!(render_files(name), Vec::<std::path::PathBuf>::new());
}

// ---------------------------------------------------------------------
// Result previews prepared ahead.
// ---------------------------------------------------------------------

/// Result indices by distance from `current`, ties toward the next row down.
fn nearest_first(count: usize, current: usize) -> Vec<usize> {
    let mut order: Vec<usize> = (0..count).collect();
    order.sort_by_key(|&i| (i.abs_diff(current), std::cmp::Reverse(i)));
    order
}

/// With the result worker held, lets the one preview it waits on finish and
/// holds again before the next is handed over.
fn finish_one_result_preview(c: &mut AppController) {
    let key = c.result_preview_rendering().expect("a preview waits");
    let start = std::time::Instant::now();
    while c.result_preview(&key).is_none() {
        assert!(start.elapsed() < std::time::Duration::from_secs(60));
        c.hold_result_previews_for_test(false);
        std::thread::sleep(std::time::Duration::from_millis(30));
        c.hold_result_previews_for_test(true);
        c.poll_source_previews();
    }
}

/// Polls a few times and asserts that no preview is being made.
fn assert_no_result_preview_runs(c: &mut AppController, what: &str) {
    for _ in 0..10 {
        c.poll_source_previews();
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert_eq!(c.result_preview_rendering(), None, "{what}");
}

/// The key of the result nearest `current` that is not `skip`.
fn nearest_key(keys: &[String], current: usize, skip: Option<usize>) -> String {
    let at = nearest_first(keys.len(), current)
        .into_iter()
        .find(|&i| Some(i) != skip)
        .unwrap();
    keys[at].clone()
}

// tier: mantis-64; layer: GUI controller
#[test]
fn render_ahead_fills_listed_results_nearest_first() {
    for editing in [true, false] {
        let name = format!("render_ahead_order_{editing}");
        let mut c = tab_with_results(&name, 3, editing);
        let keys = checkpoint_keys(&c);
        assert_eq!(keys.len(), 4, "{name}: a fuse and three retouches");
        let shown = 1;
        show(&mut c, &keys[shown]);
        assert_no_result_preview_runs(&mut c, &format!("{name}: no screen edge"));
        assert!(c.background_idle(), "{name}: no queue without an edge");

        c.hold_result_previews_for_test(true);
        c.set_screen_long_edge(64);
        let order: Vec<usize> = nearest_first(keys.len(), shown)
            .into_iter()
            .filter(|&i| i != shown)
            .collect();
        for (done, &i) in order.iter().enumerate() {
            assert_eq!(
                c.result_preview_rendering().as_deref(),
                Some(keys[i].as_str()),
                "{name}: preview {done} is for the nearest result left"
            );
            assert!(!c.background_idle(), "{name}: a result is left");
            finish_one_result_preview(&mut c);
            for &kept in &order[..=done] {
                assert!(c.result_preview(&keys[kept]).is_some(), "{name}: {kept}");
            }
        }
        assert_eq!(c.result_preview_rendering(), None, "{name}: all kept");
        assert!(c.background_idle(), "{name}: idle once all are kept");
        assert!(
            c.result_preview(&keys[shown]).is_none(),
            "{name}: a result whose full picture is kept gets none"
        );
        let preview = c.result_preview(&keys[order[0]]).unwrap();
        assert_eq!(
            preview.width.max(preview.height),
            32,
            "{name}: half the edge of a 64 px result"
        );
        c.hold_result_previews_for_test(false);
    }
}

/// `path` spelled from the working folder.
fn relative_to_cwd(path: &Path) -> PathBuf {
    use std::path::Component;
    let cwd = std::env::current_dir().expect("the test has a working folder");
    let named = |part: &Component| matches!(part, Component::Normal(_));
    cwd.components()
        .filter(named)
        .map(|_| Component::ParentDir)
        .chain(path.components().filter(named))
        .collect()
}

/// Opens `path` in a new tab that fuses without the real aligner.
fn open(c: &mut AppController, path: PathBuf) {
    let outcome = common::open_and_settle(c, &[path]);
    assert!(matches!(outcome, OpenOutcome::Opened(_)), "the frames open");
    c.set_align_algorithm("dummy-align");
}

/// Paints, saves to `target` and paints again on the fused active tab.
fn paint_save_paint(c: &mut AppController, target: &Path, what: &str) {
    common::enter_editor(c);
    common::stroke_at(c, 10);
    assert!(
        common::save_and_settle(c, |_| Some(target.to_path_buf())),
        "{what}: the project saves"
    );
    assert!(c.editor_enabled(), "{what}: the editor stays enabled");
    assert!(!c.project_tabs()[0].unsaved, "{what}: saved");
    common::enter_editor(c);
    let before = c.edit_session().expect("just entered").op_count();
    common::stroke_at(c, 40);
    let after = c.edit_session().expect("still editing").op_count();
    assert_eq!(after, before + 1, "{what}: the new stroke is recorded");
    assert!(c.project_tabs()[0].unsaved, "{what}: the stroke is unsaved");
}

// tier: mantis-64; layer: GUI controller
#[test]
fn retouching_continues_after_saving_a_project() {
    type Spell = fn(&Path) -> PathBuf;
    let spellings: [(&str, Spell); 3] = [
        ("relative", relative_to_cwd),
        ("absolute", Path::to_path_buf),
        ("dotdot", |dir| {
            dir.join("..")
                .join(dir.file_name().expect("a named folder"))
        }),
    ];
    for (spelling, spell) in spellings {
        for inside in [false, true] {
            let name = format!("retouch_after_save_{spelling}_{inside}");
            let root = common::fixture_copy("mantis-64", &name);
            let extra = root.join("extra");
            fs::create_dir(&extra).expect("a fresh copy");
            fs::rename(root.join("frames/02.tif"), extra.join("02.tif")).expect("the third frame");
            let folder = if inside {
                root.clone()
            } else {
                common::tree(&format!("{name}_out"))
            };
            let target = folder.join("saved.ffp");

            let mut c = common::scratch_controller(&name);
            open(&mut c, spell(&root.join("frames")));
            common::fuse(&mut c);
            assert!(c.editor_enabled(), "{name}: fused");
            paint_save_paint(&mut c, &target, &format!("{name}: opened"));

            common::stop_editing(&mut c);
            // Unsaved strokes would put a question in front of the re-fuse.
            assert!(common::save_and_settle(&mut c, |_| None), "{name}: saved");
            common::add_and_settle(&mut c, &[spell(&extra)]).expect("the frame is added");
            // The re-fuse the addition starts is cancelled, so the frames and
            // the last fuse stay apart.
            c.set_slow_run(1, Duration::from_secs(2));
            assert!(
                c.confirm_frame_change(),
                "{name}: the addition is confirmed"
            );
            c.cancel_fuse();
            common::settle_all(&mut c);
            assert!(!c.editor_enabled(), "{name}: the frame set changed");
            common::fuse(&mut c);
            paint_save_paint(&mut c, &target, &format!("{name}: frame added"));

            let mut reopened = common::scratch_controller(&format!("{name}_reopened"));
            open(&mut reopened, relative_to_cwd(&target));
            paint_save_paint(&mut reopened, &target, &format!("{name}: reopened"));
        }
    }
}

/// Polls as the window's timer does until no result row's thumbnail loads.
fn settle_result_thumbnails(c: &mut AppController, what: &str) {
    let start = Instant::now();
    loop {
        c.poll_source_previews();
        let rows: Vec<_> = c
            .images_panel()
            .rows
            .into_iter()
            .filter(|row| row.kind == RowKind::Checkpoint)
            .collect();
        assert!(!rows.is_empty(), "{what}: results are listed");
        let loading = rows
            .iter()
            .filter(|row| {
                let source = c.row_preview_source(row).expect("a result has a thumbnail");
                c.source_preview_state(&source, row.unresolved) == "loading"
            })
            .count();
        if loading == 0 {
            return;
        }
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "{what}: {loading} result thumbnails still load"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

// tier: mantis-64; layer: GUI controller
#[test]
fn result_previews_settle_after_saving_a_project() {
    let name = "previews_after_save";
    let root = common::fixture_copy("mantis-64", name);
    let mut c = common::scratch_controller(name);
    c.install_appearance(AppearanceSettings {
        presentation: SourcePresentation::ImageList,
        ..AppearanceSettings::default()
    });
    c.set_images_viewport_height(600.0);
    c.set_screen_long_edge(64);
    open(&mut c, relative_to_cwd(&root.join("frames")));
    common::fuse(&mut c);
    assert!(c.editor_enabled(), "{name}: fused");
    common::enter_editor(&mut c);
    common::retouch(&mut c, &[10]);
    common::settle_result_previews(&mut c);
    settle_result_thumbnails(&mut c, "before the save");

    let target = common::tree(&format!("{name}_out")).join("saved.ffp");
    assert!(common::save_and_settle(&mut c, |_| Some(target.clone())));
    common::settle_result_previews(&mut c);
    settle_result_thumbnails(&mut c, "after the save");
}

// tier: mantis-64; layer: GUI controller
#[test]
fn render_ahead_yields_to_user_work() {
    let name = "render_ahead_yields";
    let mut c = tab_with_results(name, 2, true);
    c.hold_result_previews_for_test(true);
    c.set_screen_long_edge(64);
    let first = c.result_preview_rendering().expect("a preview waits");
    let resumes = |c: &AppController, what: &str| {
        assert_eq!(
            c.result_preview_rendering().as_deref(),
            Some(first.as_str()),
            "{what}: the queue resumes with the cancelled key"
        );
        assert!(c.result_preview(&first).is_none(), "{what}: none was kept");
    };

    c.set_slow_run(1, std::time::Duration::from_secs(2));
    assert!(c.start_fuse());
    assert_eq!(c.result_preview_rendering(), None, "a fuse cancels it");
    assert_no_result_preview_runs(&mut c, "a fuse runs");
    c.cancel_fuse();
    common::settle_all(&mut c);
    resumes(&c, "after the fuse");

    c.checkpoint_export_requested();
    let out = common::tree("render_ahead_yields_export").join("out.tif");
    c.export_confirmed(|_| Some(out.clone()));
    assert_eq!(c.result_preview_rendering(), None, "an export cancels it");
    assert_no_result_preview_runs(&mut c, "an export runs");
    let start = std::time::Instant::now();
    while !c.settle_export() {
        assert!(start.elapsed() < std::time::Duration::from_secs(60));
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    resumes(&c, "after the export");

    // Starting the fuse left the editor; a stroke needs it back.
    assert!(c.set_mode(ShellMode::Editor));
    c.set_pane_geometry(LEFT, RIGHT);
    set_size(&mut c, 10.0);
    set_brush_through_flyout(&mut c, "softness", 0.0);
    set_look(&mut c, BrushMode::Lighten, 70);
    let at = at_pane(RIGHT, 8.0, 10.0);
    press(&mut c, at);
    assert!(!c.edit_session().unwrap().is_settled(), "a stroke is live");
    assert_eq!(c.result_preview_rendering(), None, "a stroke cancels it");
    release(&mut c, at);
    assert_no_result_preview_runs(&mut c, "the stroke's region render is not installed");
    common::settle_region_renders(&mut c);
    resumes(&c, "after the stroke");

    c.hold_checkpoint_renders_for_test(true);
    let keys = checkpoint_keys(&c);
    choose(&mut c, &keys[0]);
    assert_eq!(c.checkpoint_renders_running(), 1, "the choice renders");
    assert_eq!(c.result_preview_rendering(), None, "a choice cancels it");
    assert_no_result_preview_runs(&mut c, "a choice renders");
    c.hold_checkpoint_renders_for_test(false);
    settle_shown(&mut c);
    assert!(
        c.result_preview_rendering()
            .is_some_and(|key| key != keys[0]),
        "the queue resumes beside the chosen result"
    );
}

// tier: mantis-64; layer: GUI controller
#[test]
fn render_ahead_restarts_on_list_or_tab_change() {
    let name = "render_ahead_restarts";
    let mut c = tab_with_results(name, 3, true);
    let keys = checkpoint_keys(&c);
    c.hold_result_previews_for_test(true);
    c.set_screen_long_edge(64);
    let current = keys
        .iter()
        .position(|key| Some(key) == common::panel_selected(&c).as_ref())
        .expect("the current row is listed");
    assert_eq!(
        c.result_preview_rendering(),
        Some(nearest_key(&keys, current, None))
    );

    // The current row moves to the far end.
    let far = if current < 2 { keys.len() - 1 } else { 0 };
    show(&mut c, &keys[far]);
    assert_eq!(
        c.result_preview_rendering(),
        Some(nearest_key(&keys, far, Some(far))),
        "the queue restarts from the chosen row"
    );

    // A result is added.
    common::retouch(&mut c, &[44]);
    common::open_session(&mut c);
    let grown = checkpoint_keys(&c);
    assert_eq!(grown.len(), keys.len() + 1);
    let far = grown.iter().position(|key| *key == keys[far]).unwrap();
    assert_eq!(
        c.result_preview_rendering(),
        Some(nearest_key(&grown, far, Some(far))),
        "the queue restarts over the grown list"
    );

    // A result is deleted: its preview goes.
    finish_one_result_preview(&mut c);
    let kept = grown
        .iter()
        .find(|key| c.result_preview(key).is_some())
        .expect("one preview is kept")
        .clone();
    let row = c
        .checkpoints_panel()
        .entries
        .iter()
        .position(|entry| entry.id.as_deref() == Some(kept.as_str()))
        .unwrap();
    c.request_checkpoint_delete(row);
    c.confirm_checkpoint_delete();
    assert!(c.result_preview(&kept).is_none(), "a deleted result's");
    assert_ne!(c.result_preview_rendering().as_ref(), Some(&kept));

    // A tab change stops it; the way back restarts it.
    let before = c.result_preview_rendering();
    assert!(before.is_some());
    open_mantis64_tab(&mut c, "render_ahead_restarts_b", 2);
    assert_eq!(c.result_preview_rendering(), None, "the new tab has none");
    c.select_project(0);
    assert_eq!(c.result_preview_rendering(), before);
    c.hold_result_previews_for_test(false);
}

// tier: mantis-64; layer: GUI controller
#[test]
fn render_ahead_previews_belong_to_the_tab() {
    let name = "render_ahead_tab";
    let mut c = tab_with_results(name, 2, true);
    c.set_screen_long_edge(64);
    settle_result_previews(&mut c);
    let keys = checkpoint_keys(&c);
    let before: Vec<_> = keys
        .iter()
        .map(|key| c.result_preview(key).expect("every result has one"))
        .collect();
    let same = |c: &AppController, what: &str| {
        for (key, old) in keys.iter().zip(&before) {
            let now = c.result_preview(key).expect(what);
            assert!(Arc::ptr_eq(&now, old), "{what}: {key} is not made again");
        }
    };

    common::select_panel_row(&mut c, "held:0");
    settle_result_previews(&mut c);
    same(&c, "after a restore");
    c.set_fuse_algorithm("weighted-average");
    common::fuse(&mut c);
    common::open_session(&mut c);
    settle_result_previews(&mut c);
    same(&c, "after a new fuse");
    assert_eq!(checkpoint_keys(&c).len(), keys.len() + 1);

    save_to_proposed(&mut c);
    common::open_session(&mut c);
    common::settle_region_renders(&mut c);
    settle_result_previews(&mut c);
    let saved_keys = checkpoint_keys(&c);
    assert!(
        saved_keys.iter().all(|key| !key.starts_with("held:")),
        "{saved_keys:?}"
    );
    let answers = saved_keys
        .iter()
        .filter_map(|key| c.result_preview(key))
        .filter(|preview| before.iter().any(|old| Arc::ptr_eq(old, preview)))
        .count();
    assert_eq!(answers, keys.len(), "the previews answer under saved ids");

    // The in-memory names are reused by new results, which never show the
    // earlier previews.
    c.hold_result_previews_for_test(true);
    common::fuse(&mut c);
    common::open_session(&mut c);
    common::retouch(&mut c, &[20]);
    common::open_session(&mut c);
    assert!(c.result_preview("held:1").is_none(), "no stale preview");
    c.hold_result_previews_for_test(false);
    settle_result_previews(&mut c);
    let fresh = c.result_preview("held:1").expect("it is made again");
    assert!(!before.iter().any(|old| Arc::ptr_eq(old, &fresh)));

    // A closed tab keeps nothing.
    let mut d = tab_with_results("render_ahead_tab_close", 1, true);
    d.set_screen_long_edge(64);
    settle_result_previews(&mut d);
    let closed = checkpoint_keys(&d);
    assert!(closed.iter().all(|key| d.result_preview(key).is_some()));
    open_mantis64_tab(&mut d, "render_ahead_tab_close_b", 2);
    d.close_project(0);
    assert!(closed.iter().all(|key| d.result_preview(key).is_none()));
}

// tier: mantis-64; layer: GUI controller
#[test]
fn render_ahead_stops_at_the_memory_bound() {
    // Measured from one preview: its pixels and the working set of its
    // reduction, 46 bytes a cell beside the 4 of the kept RGBA.
    let mut probe = tab_with_results("render_ahead_bound_probe", 3, true);
    probe.set_screen_long_edge(64);
    settle_result_previews(&mut probe);
    let sample = probe.result_preview(&checkpoint_keys(&probe)[0]).unwrap();
    let kept = sample.rgba.len() as u64;
    let working = u64::from(sample.width) * u64::from(sample.height) * 46;
    let limit = working + kept + kept / 2;

    let name = "render_ahead_bound";
    let mut c = tab_with_results(name, 3, true);
    let keys = checkpoint_keys(&c);
    let current = keys
        .iter()
        .position(|key| Some(key) == common::panel_selected(&c).as_ref())
        .unwrap();
    c.install_performance(memory_cap(&limit.to_string()));
    c.set_screen_long_edge(64);
    settle_result_previews(&mut c);
    let kept_keys = |c: &AppController| -> Vec<usize> {
        (0..keys.len())
            .filter(|&i| c.result_preview(&keys[i]).is_some())
            .collect()
    };
    let mut near: Vec<usize> = nearest_first(keys.len(), current)[..2].to_vec();
    near.sort();
    assert_eq!(
        kept_keys(&c),
        near,
        "the two nearest fit and the queue stops"
    );
    common::settle_thumbnails(&mut c);
    assert!(c.background_idle());

    let far = if current < 2 { keys.len() - 1 } else { 0 };
    common::select_panel_row(&mut c, &keys[far]);
    settle_result_previews(&mut c);
    let mut near: Vec<usize> = nearest_first(keys.len(), far)[..2].to_vec();
    near.sort();
    assert_eq!(kept_keys(&c), near, "the farthest ones made room");

    // A saved result that cannot be read fails alone, silently.
    let mut c = scratch_controller("render_ahead_unreadable");
    open_fused_tab(&mut c, "render_ahead_unreadable_frames", 3);
    let (path, older, head) = common::save_two_fuses(&mut c);
    let blob = saved(&path).fuse_state(&older).unwrap().composite.blob;
    common::corrupt_blob(&path, &blob);
    let mut c = reopen(&path, "render_ahead_unreadable_reopened");
    let notices = c.notifications().len();
    c.set_screen_long_edge(64);
    settle_result_previews(&mut c);
    assert!(
        c.result_preview(&head).is_some(),
        "the others still get one"
    );
    assert!(
        c.result_preview(&older).is_none(),
        "the unreadable one fails"
    );
    assert_eq!(c.notifications().len(), notices, "no notice is raised");
    assert!(c.toast_deadline().is_none(), "no toast is raised");
    assert!(c.background_idle(), "a failure ends the queue");
}

// ---------------------------------------------------------------------
// A clicked result shows its preview while the full picture loads
// ---------------------------------------------------------------------

/// The variant `pane` is, without printing its pixels.
fn pane_kind(pane: Option<FramePane>) -> &'static str {
    match pane {
        None => "none",
        Some(FramePane::Frame(..)) => "Frame",
        Some(FramePane::Checkpoint(_)) => "Checkpoint",
        Some(FramePane::Preview { .. }) => "Preview",
        Some(FramePane::Rendering) => "Rendering",
        Some(FramePane::Refused) => "Refused",
    }
}

/// Asserts that the left pane shows result `key`'s own preview, stretched over
/// `extent` when that is given.
fn assert_preview_shown(c: &AppController, key: &str, extent: Option<(u32, u32)>, what: &str) {
    let Some(FramePane::Preview {
        pixels,
        extent: shown,
    }) = c.frame_pane()
    else {
        panic!(
            "{what}: {key} shows its preview, got {}",
            pane_kind(c.frame_pane())
        );
    };
    let ready = c.result_preview(key).expect("the preview is ready");
    assert!(Arc::ptr_eq(&pixels, &ready), "{what}: the shared pixels");
    assert_ne!(
        (pixels.width, pixels.height),
        shown,
        "{what}: the pixels are a reduction of the result"
    );
    if let Some(extent) = extent {
        assert_eq!(shown, extent, "{what}: the result's full width and height");
    }
}

/// Waits until the left pane is neither a preview nor `Rendering`.
fn settle_pane_change(c: &mut AppController) -> &'static str {
    let start = std::time::Instant::now();
    loop {
        match pane_kind(c.frame_pane()) {
            "Preview" | "Rendering" => {}
            kind => return kind,
        }
        assert!(
            start.elapsed() < std::time::Duration::from_secs(60),
            "the left pane never left its preview"
        );
        let _ = c.canvas_feed(None);
        c.settle_checkpoint_render();
        c.settle_edit_session();
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

// tier: mantis-64; layer: GUI controller
#[test]
fn result_preview_shows_at_the_click() {
    for (editing, saved) in [(true, false), (false, false), (true, true), (false, true)] {
        let name = format!("preview_click_{editing}_{saved}");
        let mut c = tab_with_results(&name, 2, true);
        if saved {
            save_to_proposed(&mut c);
            common::open_session(&mut c);
            common::settle_region_renders(&mut c);
        }
        let extent = c
            .edit_session()
            .expect("the editor session")
            .base
            .dimensions();
        if !editing {
            common::stop_editing(&mut c);
        }
        c.set_screen_long_edge(64);
        settle_result_previews(&mut c);
        c.hold_checkpoint_renders_for_test(true);

        // An unsaved fuse shows its own composite at once, with no preview.
        let previewed: Vec<String> = checkpoint_keys(&c)
            .into_iter()
            .filter(|key| key != "held:0")
            .collect();
        assert_eq!(previewed.len(), if saved { 3 } else { 2 }, "{name}");
        for key in &previewed {
            choose(&mut c, key);
            assert_preview_shown(&c, key, Some(extent), &format!("{name}: click {key}"));
        }

        let chosen = |key: &String| vec![(RowKind::Checkpoint, Some(key.clone()), None)];
        for (at, key) in previewed.iter().enumerate().rev().skip(1) {
            c.select_adjacent_image_row(-1);
            assert_eq!(selected_rows(&c), chosen(key), "{name}: Up");
            assert_preview_shown(&c, key, Some(extent), &format!("{name}: Up onto {at}"));
        }
        for (at, key) in previewed.iter().enumerate().skip(1) {
            c.select_adjacent_image_row(1);
            assert_eq!(selected_rows(&c), chosen(key), "{name}: Down");
            assert_preview_shown(&c, key, Some(extent), &format!("{name}: Down onto {at}"));
        }

        c.hold_checkpoint_renders_for_test(false);
        let path = settle_shown(&mut c);
        assert!(path.is_file(), "{name}: the full picture replaces it");
    }
}

// tier: mantis-64; layer: GUI controller
#[test]
fn result_preview_only_while_the_full_picture_loads() {
    for editing in [true, false] {
        // A held fuse and a kept result show their pictures at the click
        // although their previews exist.
        let name = format!("preview_only_{editing}");
        let mut c = tab_with_results(&name, 2, editing);
        c.set_screen_long_edge(64);
        settle_result_previews(&mut c);
        let keys = checkpoint_keys(&c);
        assert!(
            keys.iter().all(|key| c.result_preview(key).is_some()),
            "{name}: every result has a preview"
        );
        c.hold_checkpoint_renders_for_test(true);
        choose(&mut c, "held:0");
        assert_eq!(
            pane_kind(c.frame_pane()),
            "Checkpoint",
            "{name}: a held fuse"
        );
        c.hold_checkpoint_renders_for_test(false);
        let kept = show(&mut c, "held:1");
        assert!(c.result_preview("held:1").is_some(), "{name}: its preview");
        c.hold_checkpoint_renders_for_test(true);
        choose(&mut c, "held:2");
        assert_preview_shown(&c, "held:2", None, &format!("{name}: the next result"));
        choose(&mut c, "held:1");
        assert_eq!(
            c.frame_pane(),
            Some(FramePane::Checkpoint(kept)),
            "{name}: a kept result"
        );

        // With no screen edge no result has a preview.
        let name = format!("preview_only_none_{editing}");
        let mut c = tab_with_results(&name, 2, editing);
        c.hold_checkpoint_renders_for_test(true);
        choose(&mut c, "held:1");
        assert_eq!(pane_kind(c.frame_pane()), "Rendering", "{name}: no edge");
        c.hold_checkpoint_renders_for_test(false);
        let path = settle_shown(&mut c);
        assert_eq!(c.frame_pane(), Some(FramePane::Checkpoint(path)));

        // With the edge set and the worker held, none is ready yet.
        let name = format!("preview_only_worker_{editing}");
        let mut c = tab_with_results(&name, 2, editing);
        c.hold_result_previews_for_test(true);
        c.set_screen_long_edge(64);
        c.hold_checkpoint_renders_for_test(true);
        choose(&mut c, "held:1");
        assert!(c.result_preview("held:1").is_none(), "{name}: not made yet");
        assert_eq!(pane_kind(c.frame_pane()), "Rendering", "{name}: no preview");
        c.hold_checkpoint_renders_for_test(false);
        settle_shown(&mut c);
        c.hold_result_previews_for_test(false);

        // An in-memory name taken by a new result never shows the earlier
        // result's preview.
        let name = format!("preview_only_renamed_{editing}");
        let mut c = tab_with_results(&name, 2, true);
        c.set_screen_long_edge(64);
        settle_result_previews(&mut c);
        let old = c.result_preview("held:1").expect("the old preview");
        save_to_proposed(&mut c);
        common::open_session(&mut c);
        common::settle_region_renders(&mut c);
        settle_result_previews(&mut c);
        let saved_id = checkpoint_keys(&c)[1].clone();
        assert!(
            Arc::ptr_eq(&c.result_preview(&saved_id).expect("it moved"), &old),
            "{name}: the old preview answers under the saved id"
        );
        c.hold_result_previews_for_test(true);
        common::fuse(&mut c);
        common::open_session(&mut c);
        common::retouch(&mut c, &[20]);
        common::open_session(&mut c);
        if !editing {
            common::stop_editing(&mut c);
        }
        c.hold_checkpoint_renders_for_test(true);
        choose(&mut c, "held:1");
        assert_eq!(
            pane_kind(c.frame_pane()),
            "Rendering",
            "{name}: a new result"
        );
        choose(&mut c, &saved_id);
        assert_preview_shown(&c, &saved_id, None, &format!("{name}: the saved result"));
    }
}

/// What the editor reads while result `held:1` loads, with its preview ready
/// or without one: the pane's variant, the stroke source, the brush cursor's
/// colour hovering, armed and after an Alt click, the source that click left
/// and the ops a drag records.
fn loading_result_reads(name: &str, previewed: bool) -> LoadingReads {
    let mut c = tab_with_results(name, 2, true);
    if previewed {
        c.set_screen_long_edge(64);
        settle_result_previews(&mut c);
    }
    c.hold_checkpoint_renders_for_test(true);
    choose(&mut c, "held:1");
    let pane = pane_kind(c.frame_pane());
    let stroke_source = c.stroke_source();

    let (x, y) = at(30.0, 30.0);
    c.pointer(PointerKind::Move, Button::Left, x, y, NO_MODS);
    let hovered = c.brush_cursor_view().expect("a cursor").pick_color;

    set_size(&mut c, 10.0);
    set_brush_through_flyout(&mut c, "softness", 0.0);
    set_look(&mut c, BrushMode::Lighten, 70);
    drag(&mut c, &[(8.0, 10.0)]);
    let ops_recorded = ops(&c).len();

    c.select_function(FunctionId::Pipette);
    c.pointer(PointerKind::Move, Button::Left, x, y, NO_MODS);
    let armed = c.brush_cursor_view().expect("a cursor").pick_color;
    c.select_function(FunctionId::BRUSH);

    c.pointer(PointerKind::Move, Button::Left, x, y, ALT);
    c.pointer(PointerKind::Down, Button::Left, x, y, ALT);
    c.pointer(PointerKind::Up, Button::Left, x, y, ALT);
    LoadingReads {
        pane,
        stroke_source,
        hovered,
        armed,
        ops_recorded,
        after_alt_click: (
            c.source_checkpoint(),
            c.stroke_source(),
            c.brush_source(),
            c.brush_cursor_view().expect("a cursor").pick_color,
        ),
    }
}

#[derive(Debug, PartialEq)]
struct LoadingReads {
    pane: &'static str,
    stroke_source: Option<StrokeSource>,
    hovered: [u8; 3],
    armed: [u8; 3],
    ops_recorded: usize,
    after_alt_click: (Option<String>, Option<StrokeSource>, Option<u16>, [u8; 3]),
}

// tier: mantis-64; layer: GUI controller
#[test]
fn result_preview_feeds_no_samples() {
    let with_preview = loading_result_reads("preview_reads_shown", true);
    let without = loading_result_reads("preview_reads_none", false);
    assert_eq!(with_preview.pane, "Preview");
    assert_eq!(without.pane, "Rendering");
    assert_eq!(with_preview.stroke_source, None, "no stroke source");
    assert_eq!(with_preview.ops_recorded, 0, "a drag records no op");
    assert_eq!(
        LoadingReads {
            pane: "Rendering",
            ..with_preview
        },
        without,
        "the reads equal those with no preview"
    );
}

// tier: mantis-64; layer: GUI controller
#[test]
fn result_preview_gives_way_to_a_refusal() {
    let mut c = scratch_controller("preview_refusal");
    open_fused_tab(&mut c, "preview_refusal_frames", 3);
    let (path, older, head) = common::save_two_fuses(&mut c);
    let blob = saved(&path).fuse_state(&older).unwrap().composite.blob;
    let mut c = reopen(&path, "preview_refusal_reopened");
    c.set_screen_long_edge(64);
    settle_result_previews(&mut c);
    common::corrupt_blob(&path, &blob);

    c.hold_checkpoint_renders_for_test(true);
    choose(&mut c, &older);
    assert_preview_shown(&c, &older, None, "the unreadable result");
    c.hold_checkpoint_renders_for_test(false);
    assert_eq!(settle_pane_change(&mut c), "Refused");
    let label = c.frame_pane_label();
    assert!(
        label.starts_with("Checkpoint \u{b7} "),
        "the refusal is named by the result: {label}"
    );

    c.hold_checkpoint_renders_for_test(true);
    choose(&mut c, &head);
    assert_preview_shown(&c, &head, None, "the next result");
    c.hold_checkpoint_renders_for_test(false);
    assert_eq!(settle_pane_change(&mut c), "Checkpoint");
}

/// The preparer's result for the whole of `composite` at `step` under `draw`.
fn prepare_overlay(
    composite: &Path,
    zmap: Option<&Path>,
    draw: OverlayDraw,
    step: u32,
) -> focusforge_gui::canvas::Prepared {
    use focusforge_gui::canvas::{EditState, Pane, PaneJob, Preparer};
    let (done, landed) = std::sync::mpsc::channel();
    let preparer = Preparer::new(move || {
        let _ = done.send(());
    });
    let reader = focusforge_core::io::TiffStack::open_staged(composite).unwrap();
    let (width, height) = (reader.header(0).width, reader.header(0).height);
    let whole = (0.0, 0.0, width as f32, height as f32);
    preparer.submit(vec![PaneJob {
        pane: Pane::Composite,
        draw: focusforge_gui::viewport::PaneDraw {
            src: (0, 0, width, height),
            dst: whole,
            crop: whole,
            pixelated: false,
            step: std::num::NonZeroU32::new(step).unwrap(),
        },
        stamp: 1,
        reader: Arc::new(reader),
        indices: zmap.map(|path| Arc::new(focusforge_core::zmap::ZMapReader::open(path).unwrap())),
        state: EditState {
            generation: None,
            overlay: Some(draw),
        },
        backdrop: false,
        patch: None,
    }]);
    landed
        .recv_timeout(std::time::Duration::from_secs(30))
        .expect("the preparer reads the view");
    preparer.take().expect("a read landed").remove(0)
}

/// Waits until no focus peaking map is being computed.
fn settle_peaking(c: &mut AppController) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while !c.settle_focus_peaking() {
        assert!(std::time::Instant::now() < deadline, "the map never landed");
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

/// A fused tab with the overlay on under Focus Peaking, no map computed yet.
fn peaking_tab(name: &str) -> AppController {
    let mut c = scratch_controller(name);
    open_fused_tab(&mut c, name, 3);
    c.set_peaking_color([255, 128, 0]);
    c.set_overlay_mode(OverlayMode::FocusPeaking);
    c.set_overlay_on(true);
    c
}

#[test]
fn overlay_mode_defaults_to_depth_and_is_window_wide_and_session_only() {
    let name = "overlay_mode_session";
    let config = common::tree("overlay_mode_session_config");
    let mut c = scratch_controller(name);
    c.install_recent(Vec::new(), config.clone());
    open_mantis64_tab(&mut c, name, 2);
    open_mantis64_tab(&mut c, "overlay_mode_session_second", 3);
    assert_eq!(c.overlay_mode(), OverlayMode::Depth);
    assert_eq!(OverlayMode::Depth.label(), TextKey::OverlayDepth);
    assert_eq!(
        OverlayMode::FocusPeaking.label(),
        TextKey::OverlayFocusPeaking
    );

    let events = common::record_events(&mut c);
    c.set_overlay_mode(OverlayMode::FocusPeaking);
    assert_eq!(c.overlay_mode(), OverlayMode::FocusPeaking);
    assert!(events.lock().unwrap().contains(&ShellEvent::EditorChanged));

    c.select_project(0);
    assert_eq!(c.overlay_mode(), OverlayMode::FocusPeaking, "another tab");
    c.take_live_stack();
    assert!(c.live_stack_selected());
    assert_eq!(c.overlay_mode(), OverlayMode::FocusPeaking, "live stack");
    c.select_project(0);
    assert_eq!(c.overlay_mode(), OverlayMode::FocusPeaking, "back again");

    c.set_gpu_fusion(false);
    let written = fs::read_to_string(config.join("settings.toml")).expect("settings were saved");
    assert!(!written.contains("overlay"), "{written}");
    assert!(!written.to_lowercase().contains("peaking"), "{written}");
    let mut second = scratch_controller("overlay_mode_session_again");
    second.install_recent(Vec::new(), config);
    assert_eq!(second.overlay_mode(), OverlayMode::Depth);
}

#[test]
fn overlay_mode_menu_choice_sets_mode_and_closes() {
    let mut c = scratch_controller("overlay_menu_choice");
    open_fused_tab(&mut c, "overlay_menu_choice", 2);
    c.set_overlay_opacity_fraction(0.3);
    let events = common::record_events(&mut c);
    for on in [false, true] {
        c.set_overlay_on(on);
        // The other mode, then the one already active.
        for mode in [
            OverlayMode::FocusPeaking,
            OverlayMode::FocusPeaking,
            OverlayMode::Depth,
        ] {
            c.toggle_overlay_mode_menu();
            assert!(c.overlay_view().menu_open);
            events.lock().unwrap().clear();

            c.choose_overlay_mode(mode.id());
            let view = c.overlay_view();
            assert_eq!(c.overlay_mode(), mode);
            assert_eq!(
                (view.mode, view.menu_open, view.on, view.opacity),
                (mode, false, on, 0.3)
            );
            assert!(events.lock().unwrap().contains(&ShellEvent::EditorChanged));
        }
    }
}

#[test]
fn overlay_mode_menu_closes_without_a_choice() {
    let mut c = scratch_controller("overlay_menu_dismiss");
    open_fused_tab(&mut c, "overlay_menu_dismiss", 2);
    c.set_overlay_mode(OverlayMode::FocusPeaking);
    c.toggle_overlay_mode_menu();
    assert!(c.overlay_view().menu_open);
    c.toggle_overlay_mode_menu();
    assert!(!c.overlay_view().menu_open);
    assert_eq!(c.overlay_mode(), OverlayMode::FocusPeaking);
}

#[test]
fn overlay_mode_menu_closes_when_overlay_becomes_unavailable() {
    let mut c = scratch_controller("overlay_menu_unavailable");
    open_fused_tab(&mut c, "overlay_menu_unavailable", 2);
    open_mantis64_tab(&mut c, "overlay_menu_unfused", 2);
    c.set_overlay_mode(OverlayMode::FocusPeaking);

    c.toggle_overlay_mode_menu();
    assert!(!c.overlay_view().menu_open, "an unfused tab opens no list");
    c.select_project(0);
    assert!(!c.overlay_view().menu_open, "nor remembers the click");

    c.toggle_overlay_mode_menu();
    assert!(c.overlay_view().menu_open);
    c.select_project(1);
    assert!(!c.overlay_view().menu_open, "the unfused tab");
    c.select_project(0);
    assert!(!c.overlay_view().menu_open, "back on the fused tab");

    c.toggle_overlay_mode_menu();
    c.take_live_stack();
    c.select_project(0);
    assert!(!c.overlay_view().menu_open, "back from the Live stack tab");
    assert_eq!(c.overlay_mode(), OverlayMode::FocusPeaking);

    // A Z-Map that fails to read while the list is open.
    let (path, older, _head) = common::save_two_fuses(&mut c);
    common::corrupt_blob(&path, &saved_zmap_blob(&path, &older));
    let mut c = reopen(&path, "overlay_menu_unreadable");
    c.set_pane_geometry(LEFT, RIGHT);
    c.set_overlay_mode(OverlayMode::FocusPeaking);
    let row = row_index(&c, &older);
    c.select_checkpoint_row(row);
    c.toggle_overlay_mode_menu();
    assert!(c.overlay_view().menu_open, "the row's planes are pending");
    // The first feed asks for the row's planes, the second reads them.
    c.canvas_feed(None);
    common::settle_render(&mut c);
    c.canvas_feed(None);
    assert!(!c.overlay_available());
    assert!(!c.overlay_view().menu_open);
    assert_eq!(c.overlay_mode(), OverlayMode::FocusPeaking);
}

#[test]
fn depth_mode_draw_matches_the_rainbow_overlay() {
    let mut c = scratch_controller("depth_mode_draw");
    open_fused_tab(&mut c, "depth_mode_draw", 3);
    c.set_overlay_on(true);
    c.set_overlay_mode(OverlayMode::FocusPeaking);
    c.set_overlay_mode(OverlayMode::Depth);
    let draw = c.overlay_draw().expect("the rainbow overlay draws");
    assert_eq!(draw, overlay_for(3, 0.65));
    assert!(draw.peaking.is_none());

    let (composite, zmap) = c.materialize_active_tab_planes().unwrap();
    let prepared = prepare_overlay(&composite, Some(&zmap), draw.clone(), 1);
    let info = focusforge_core::zmap::ZMapReader::open(&zmap)
        .unwrap()
        .info();
    let (_, _, width, height) = prepared.job.draw.src;
    let rect = focusforge_core::tile::Rect::new(0, 0, width, height);
    assert_eq!(
        prepared.colors,
        draw.colors(info, rect, std::num::NonZeroU32::MIN, &prepared.indices)
    );
    assert!(prepared.weights.is_empty());
}

#[test]
fn focus_peaking_colours_follow_the_composite_sharpness_map() {
    use focusforge_core::sharpness_map::{
        sharpness_map_tile, sharpness_plan, stack_sharpness_scale,
    };
    // Larger than the smallest tile the sharpness plan takes, so the oracle's
    // tiles meet inside the composite.
    let mut c = scratch_controller("peaking_colours");
    common::open_fixture_tab(&mut c, "peaking_colours", "mantis-512", 2);
    fuse_to_one_checkpoint(&mut c, "peaking_colours");
    c.set_peaking_color([255, 128, 0]);
    c.set_overlay_mode(OverlayMode::FocusPeaking);
    c.set_overlay_on(true);
    c.ensure_focus_peaking();
    settle_peaking(&mut c);
    let draw = c.overlay_draw().expect("the map is ready");
    assert!(draw.ops.is_empty());

    let (composite, _) = c.materialize_active_tab_planes().unwrap();
    let reader =
        focusforge_core::io::TiffStack::open_files(std::slice::from_ref(&composite)).unwrap();
    let extent = (reader.header(0).width, reader.header(0).height);
    let spp = reader.header(0).samples_per_pixel;
    let control = focusforge_core::job::JobControl::new();
    let scale = stack_sharpness_scale(&reader, 1, extent, spp, 80, &*control).unwrap();
    let mut expected = vec![0u8; (extent.0 * extent.1) as usize];
    for tile in sharpness_plan(extent, 80).unwrap().tiles() {
        let values = sharpness_map_tile(&reader, 0, tile, spp, scale).unwrap();
        let interior = tile.interior();
        for (row, line) in values.chunks_exact(interior.width as usize).enumerate() {
            let at = ((interior.y + row as u32) * extent.0 + interior.x) as usize;
            for (out, &v) in expected[at..].iter_mut().zip(line) {
                *out = focusforge_core::display::peaking_weight(v);
            }
        }
    }
    assert!(
        expected.iter().any(|&w| w > 0),
        "the fixture has sharp areas"
    );
    assert!(expected.iter().any(|&w| w < 255), "and areas short of full");

    for step in [1u32, 2] {
        let prepared = prepare_overlay(&composite, None, draw.clone(), step);
        let sampled: Vec<u8> = (0..extent.1)
            .step_by(step as usize)
            .flat_map(|y| {
                (0..extent.0)
                    .step_by(step as usize)
                    .map(move |x| (y * extent.0 + x) as usize)
            })
            .map(|at| expected[at])
            .collect();
        assert_eq!(prepared.weights, sampled, "step {step}");
        assert_eq!(prepared.colors, vec![[255, 128, 0]; sampled.len()]);
    }
}

#[test]
fn focus_peaking_blend_follows_the_global_opacity() {
    use focusforge_core::display::{alpha_from_opacity, overlay_cpu, tonemap_cpu};
    let mut c = peaking_tab("peaking_opacity");
    c.ensure_focus_peaking();
    settle_peaking(&mut c);
    for opacity in [0.0f32, 0.3, 1.0] {
        c.set_overlay_opacity_fraction(opacity);
        for mode in [OverlayMode::FocusPeaking, OverlayMode::Depth] {
            c.set_overlay_mode(mode);
            let alpha = c.overlay_draw().expect("an overlay draws").alpha;
            assert_eq!(alpha, alpha_from_opacity(opacity), "{mode:?} {opacity}");
        }
    }

    c.set_overlay_mode(OverlayMode::FocusPeaking);
    let (composite, _) = c.materialize_active_tab_planes().unwrap();
    let prepared = prepare_overlay(&composite, None, c.overlay_draw().unwrap(), 1);
    let (_, _, width, height) = prepared.job.draw.src;
    let mut weights = prepared.weights.clone();
    weights[0] = 0;
    let mut plain = vec![0u8; (width * height * 4) as usize];
    tonemap_cpu(&prepared.samples, width, height, 3, 0, &mut plain);
    let blend = |alpha: u8| {
        let mut out = vec![0u8; plain.len()];
        overlay_cpu(
            &prepared.samples,
            &prepared.colors,
            &weights,
            width,
            height,
            alpha,
            &mut out,
        );
        out
    };
    assert_eq!(blend(0), plain, "opacity 0 leaves the composite");
    let full = blend(255);
    assert_eq!(full[..4], plain[..4], "a texel of weight 0 is untouched");
    assert_ne!(full, plain, "weighted texels are tinted");
}

/// Counts the warnings emitted on the current thread.
#[derive(Clone, Default)]
struct WarnCount(Arc<std::sync::atomic::AtomicUsize>);

impl tracing::Subscriber for WarnCount {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        *metadata.level() == tracing::Level::WARN
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, _: &tracing::Event<'_>) {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

#[test]
fn focus_peaking_while_computing_or_superseded_draws_no_overlay() {
    let mut c = peaking_tab("peaking_boundary");
    assert!(c.start_fuse());
    settle_all(&mut c);
    assert_eq!(c.checkpoint_count(), Some(2));
    let warnings = WarnCount::default();
    let count = || warnings.0.load(std::sync::atomic::Ordering::SeqCst);

    tracing::subscriber::with_default(warnings.clone(), || {
        c.select_checkpoint_row(row_index(&c, "held:0"));
        c.ensure_focus_peaking();
        assert_eq!(c.overlay_draw(), None, "still computing");

        // The row changes under the computation.
        c.select_checkpoint_row(row_index(&c, "held:1"));
        assert_eq!(c.overlay_draw(), None, "no map of another fuse");
        c.ensure_focus_peaking();
        settle_peaking(&mut c);
        let second = c.overlay_draw().expect("the selected row's map");
        c.select_checkpoint_row(row_index(&c, "held:0"));
        assert_eq!(c.overlay_draw(), None, "the stopped map was dropped");
        assert_eq!(count(), 0, "a superseded computation is silent");

        c.set_overlay_mode(OverlayMode::Depth);
        assert!(c.overlay_draw().is_some_and(|draw| draw.peaking.is_none()));
        c.set_overlay_mode(OverlayMode::FocusPeaking);
        c.select_checkpoint_row(row_index(&c, "held:1"));
        assert_eq!(c.overlay_draw(), Some(second), "kept for the session");
    });
}

#[test]
fn focus_peaking_failure_is_logged_once_and_not_retried() {
    let mut c = peaking_tab("peaking_failure");
    // A file where the maps' scratch directory goes.
    let blocked = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("peaking_failure_scratch")
        .join("peaking");
    fs::write(&blocked, b"").unwrap();
    let warnings = WarnCount::default();
    let count = || warnings.0.load(std::sync::atomic::Ordering::SeqCst);

    tracing::subscriber::with_default(warnings.clone(), || {
        c.ensure_focus_peaking();
        settle_peaking(&mut c);
        assert_eq!(c.overlay_draw(), None);
        assert_eq!(count(), 1);

        fs::remove_file(&blocked).unwrap();
        c.ensure_focus_peaking();
        settle_peaking(&mut c);
        assert_eq!(c.overlay_draw(), None, "not retried");
        assert_eq!(count(), 1);
    });
}

#[test]
fn focus_peaking_scratch_is_swept_with_the_other_stores() {
    let c = scratch_controller("peaking_sweep");
    let left = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("peaking_sweep_scratch")
        .join("peaking")
        .join(format!("focusforge-{}-0", std::process::id()));
    fs::create_dir_all(&left).unwrap();
    assert_eq!(c.remove_own_stores(), 1);
    assert!(!left.exists());
}

#[test]
fn focus_peaking_computes_nothing_while_the_overlay_is_off() {
    let mut c = peaking_tab("peaking_off");
    c.set_overlay_on(false);
    let maps = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("peaking_off_scratch")
        .join("peaking");
    c.ensure_focus_peaking();
    assert!(c.settle_focus_peaking(), "no worker started");
    assert!(!maps.exists(), "no weight file written");

    c.set_overlay_on(true);
    c.ensure_focus_peaking();
    settle_peaking(&mut c);
    assert!(maps.exists());
}

/// A controller started with `<base>/config` as its settings folder and
/// default settings location, and `<base>/data/{logs,crashes}` as its log and
/// crash report folders.
struct FolderRowsRig {
    controller: AppController,
    config: PathBuf,
}

impl FolderRowsRig {
    fn start(base: &Path) -> Self {
        let (config, data) = (base.join("config"), base.join("data"));
        fs::create_dir_all(&config).unwrap();
        fs::write(
            config.join("settings.toml"),
            "[appearance]\nreduce_motion = true\n",
        )
        .unwrap();
        let mut controller = AppController::new();
        controller.install_recent(Vec::new(), config.clone());
        controller.set_diagnostics_dirs(Some(data.clone()));
        controller.set_default_settings_folder(Some(config.clone()));
        controller.install_working_folder_in(Some(&config), Some(&data), false, false);
        Self { controller, config }
    }

    fn bytes(&self) -> Vec<u8> {
        fs::read(self.config.join("settings.toml")).unwrap()
    }

    fn table(&self) -> focusforge_gui::storage_settings::StorageTable {
        focusforge_gui::storage_settings::load(&self.config)
    }

    fn type_and_commit(&mut self, row: StorageFolder, path: &str) {
        self.controller.edit_folder(row, path);
        self.controller.commit_folder(row);
    }

    fn view(&self, row: StorageFolder) -> focusforge_gui::FolderRowView {
        self.controller.storage_view().row(row).clone()
    }

    fn line(&self, row: StorageFolder) -> String {
        english(&self.view(row).status)
    }

    fn in_use(&self, row: StorageFolder) -> PathBuf {
        PathBuf::from(self.view(row).folder)
    }
}

const NEW_ROWS: [StorageFolder; 3] = [
    StorageFolder::Settings,
    StorageFolder::Logs,
    StorageFolder::Crashes,
];

// tier: synthetic; layer: GUI controller
#[test]
fn storage_folder_rows_show_the_folder_in_use_and_an_equal_commit_changes_nothing() {
    let base = tempfile::tempdir().unwrap();
    let mut rig = FolderRowsRig::start(base.path());
    let data = base.path().join("data");
    assert_eq!(rig.in_use(StorageFolder::Settings), rig.config);
    assert_eq!(rig.in_use(StorageFolder::Logs), data.join("logs"));
    assert_eq!(rig.in_use(StorageFolder::Crashes), data.join("crashes"));
    let before = rig.bytes();
    for row in NEW_ROWS {
        let in_use = rig.in_use(row).display().to_string();
        for spelling in [
            in_use.clone(),
            format!("{in_use}{}", std::path::MAIN_SEPARATOR),
        ] {
            rig.type_and_commit(row, &spelling);
            let view = rig.controller.storage_view();
            assert!(view.dialog.is_none(), "{row:?} {spelling}");
            assert!(!view.row(row).pending, "{row:?}");
            assert_eq!(rig.bytes(), before, "{row:?}: nothing is saved");
        }
    }
}

// tier: synthetic; layer: GUI controller
#[test]
fn storage_folder_rows_refuse_a_relative_or_unwritable_path_without_a_dialog() {
    let base = tempfile::tempdir().unwrap();
    let mut rig = FolderRowsRig::start(base.path());
    let before = rig.bytes();
    let file = base.path().join("a-file");
    fs::write(&file, b"x").unwrap();
    for row in NEW_ROWS {
        for (typed, refusal) in [
            (
                "relative/dir".to_string(),
                "Type the full path of a folder.",
            ),
            (
                file.join("below").display().to_string(),
                "FocusForge cannot write to this folder.",
            ),
        ] {
            rig.type_and_commit(row, &typed);
            let view = rig.controller.storage_view();
            assert!(view.dialog.is_none(), "{row:?} {typed}");
            assert_eq!(english(&view.row(row).status), refusal, "{row:?}");
            assert_eq!(view.row(row).tone, StorageTone::Failure);
            assert_eq!(
                view.row(row).folder,
                typed,
                "the field keeps what was typed"
            );
            assert_eq!(rig.bytes(), before, "{row:?}: nothing is saved");
        }
        rig.controller.cancel_folder(row);
    }
    // Only the working folder refuses a folder inside the one in use.
    let inside = rig.in_use(StorageFolder::Logs).join("sub");
    rig.type_and_commit(StorageFolder::Logs, &inside.display().to_string());
    assert_eq!(
        rig.controller.storage_view().dialog.map(|d| d.kind),
        Some(FolderDialogKind::Logs)
    );
}

// tier: synthetic; layer: GUI controller
#[test]
fn storage_log_folder_keep_and_delete_save_their_keys_and_show_their_line() {
    for delete in [false, true] {
        let base = tempfile::tempdir().unwrap();
        let mut rig = FolderRowsRig::start(base.path());
        let (target, old) = (
            base.path().join("new-logs"),
            rig.in_use(StorageFolder::Logs),
        );
        rig.type_and_commit(StorageFolder::Logs, &target.display().to_string());
        let dialog = rig.controller.storage_view().dialog.expect("the dialog");
        assert_eq!(dialog.kind, FolderDialogKind::Logs);
        assert_eq!(dialog.context, target.display().to_string());
        assert!(english(&dialog.body[0]).starts_with("New logs go to this folder"));
        assert_eq!(rig.table().log, Default::default(), "typing saves nothing");

        rig.controller.confirm_folder(StorageFolder::Logs, delete);
        let log = rig.table().log;
        assert_eq!(log.folder.as_deref(), Some(target.as_path()));
        assert_eq!(log.clear, delete.then_some(old), "delete {delete}");
        let view = rig.view(StorageFolder::Logs);
        assert!(view.pending);
        assert_eq!(view.folder, target.display().to_string());
        assert_eq!(
            english(&view.status),
            if delete {
                "Used from the next start. Old logs are deleted then."
            } else {
                "Used from the next start. Old logs stay."
            }
        );
        assert_eq!(
            rig.table().crash,
            Default::default(),
            "other rows keep their keys"
        );
    }
}

// tier: synthetic; layer: GUI controller
#[test]
fn storage_crash_folder_saves_the_cut_off_and_counts_unsent_reports() {
    let base = tempfile::tempdir().unwrap();
    let mut rig = FolderRowsRig::start(base.path());
    let target = base.path().join("new-crashes");
    let old = rig.in_use(StorageFolder::Crashes);
    rig.type_and_commit(StorageFolder::Crashes, &target.display().to_string());
    let dialog = rig.controller.storage_view().dialog.expect("the dialog");
    assert_eq!(dialog.kind, FolderDialogKind::Crashes);
    assert_eq!(english(&dialog.info), "", "no unsent report, no line");
    rig.controller.cancel_folder(StorageFolder::Crashes);

    fs::create_dir_all(&old).unwrap();
    for stem in [
        "20260101T000000Z-focusforge-1",
        "20260101T000001Z-focusforge-2",
    ] {
        fs::write(old.join(format!("{stem}.json")), "{}").unwrap();
    }
    rig.type_and_commit(StorageFolder::Crashes, &target.display().to_string());
    let dialog = rig.controller.storage_view().dialog.expect("the dialog");
    assert_eq!(
        english(&dialog.info),
        "2 reports have not been sent yet. To send them first, cancel and open Diagnostics."
    );
    let (earliest, latest) = (unix_seconds(), unix_seconds() + 5);
    rig.controller.confirm_folder(StorageFolder::Crashes, true);
    let table = rig.table();
    assert_eq!(table.crash.folder.as_deref(), Some(target.as_path()));
    assert_eq!(table.crash.clear.as_deref(), Some(old.as_path()));
    assert_eq!(table.crash_from.as_deref(), Some(old.as_path()));
    assert!(
        (earliest..=latest).contains(&table.crash_since.expect("the cut-off")),
        "the cut-off is the confirmation time"
    );
    assert_eq!(
        rig.line(StorageFolder::Crashes),
        "Used from the next start. Old reports are deleted then."
    );

    // Keep: no clear, but the cut-off still names the old folder's late reports.
    rig.controller.undo_folder(StorageFolder::Crashes);
    assert_eq!(rig.table().crash, Default::default());
    assert_eq!(rig.table().crash_since, None);
    rig.type_and_commit(StorageFolder::Crashes, &target.display().to_string());
    rig.controller.confirm_folder(StorageFolder::Crashes, false);
    let table = rig.table();
    assert_eq!(table.crash.clear, None);
    assert!(table.crash_since.is_some() && table.crash_from.is_some());
    assert_eq!(
        rig.line(StorageFolder::Crashes),
        "Used from the next start. Old reports stay."
    );
}

fn unix_seconds() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

// tier: synthetic; layer: GUI controller
#[test]
fn storage_settings_folder_moves_after_one_confirmation_and_asks_when_the_target_has_settings() {
    let base = tempfile::tempdir().unwrap();
    let mut rig = FolderRowsRig::start(base.path());
    let empty = base.path().join("empty-target");
    rig.type_and_commit(StorageFolder::Settings, &empty.display().to_string());
    let dialog = rig.controller.storage_view().dialog.expect("the dialog");
    assert_eq!(dialog.kind, FolderDialogKind::SettingsMove);
    assert!(english(&dialog.body[0]).starts_with("Your preferences, shortcuts"));
    rig.controller
        .confirm_folder(StorageFolder::Settings, false);
    assert!(rig.controller.storage_view().dialog.is_none());
    let table = rig.table();
    assert_eq!(table.move_settings_to.as_deref(), Some(empty.as_path()));
    assert!(table.move_settings_keep_mine);
    assert_eq!(
        rig.line(StorageFolder::Settings),
        "Your settings move here at the next start."
    );

    // A folder with settings asks which win.
    let held = base.path().join("held");
    fs::create_dir_all(&held).unwrap();
    fs::write(
        held.join("settings.toml"),
        "[appearance]\nreduce_motion = false\n",
    )
    .unwrap();
    for (keep_mine, line) in [
        (
            false,
            "The settings in this folder are used from the next start.",
        ),
        (true, "Your settings move here at the next start."),
    ] {
        rig.type_and_commit(StorageFolder::Settings, &held.display().to_string());
        rig.controller
            .confirm_folder(StorageFolder::Settings, false);
        let dialog = rig
            .controller
            .storage_view()
            .dialog
            .expect("the second dialog");
        assert_eq!(dialog.kind, FolderDialogKind::SettingsExisting);
        assert!(english(&dialog.body[0]).starts_with("Use the settings that are in this folder"));
        rig.controller
            .confirm_folder(StorageFolder::Settings, keep_mine);
        let table = rig.table();
        assert_eq!(table.move_settings_to.as_deref(), Some(held.as_path()));
        assert_eq!(table.move_settings_keep_mine, keep_mine);
        assert_eq!(rig.line(StorageFolder::Settings), line);
    }
    assert_eq!(
        fs::read_to_string(held.join("settings.toml")).unwrap(),
        "[appearance]\nreduce_motion = false\n",
        "the target is untouched until the next start"
    );

    // A working folder saved in the same session keeps the move.
    let work = base.path().join("work");
    rig.type_and_commit(StorageFolder::Working, &work.display().to_string());
    rig.controller.confirm_folder(StorageFolder::Working, false);
    let table = rig.table();
    assert_eq!(table.working.folder, Some(work));
    assert_eq!(table.move_settings_to.as_deref(), Some(held.as_path()));

    rig.controller.undo_folder(StorageFolder::Settings);
    assert_eq!(rig.table().move_settings_to, None);
    assert!(!rig.view(StorageFolder::Settings).pending);
}

// tier: synthetic; layer: GUI controller
#[test]
fn storage_settings_folder_move_to_the_default_location_never_asks() {
    let base = tempfile::tempdir().unwrap();
    let mut rig = FolderRowsRig::start(base.path());
    let pointed = base.path().join("pointed");
    fs::create_dir_all(&pointed).unwrap();
    fs::write(pointed.join("settings.toml"), "").unwrap();
    // The settings live in `pointed`; the default location holds a pointer.
    let mut moved = AppController::new();
    moved.install_recent(Vec::new(), pointed.clone());
    moved.set_default_settings_folder(Some(rig.config.clone()));
    moved.install_working_folder_in(Some(&pointed), None, false, false);
    moved.edit_folder(StorageFolder::Settings, &rig.config.display().to_string());
    moved.commit_folder(StorageFolder::Settings);
    moved.confirm_folder(StorageFolder::Settings, false);
    assert!(moved.storage_view().dialog.is_none(), "no second question");
    assert_eq!(
        rig.table().move_settings_to.as_deref(),
        Some(rig.config.as_path())
    );
    rig.controller.cancel_folder(StorageFolder::Settings);
}

// tier: synthetic; layer: GUI controller
#[test]
fn storage_folder_rows_cancel_saves_nothing_and_removes_what_the_check_created() {
    let base = tempfile::tempdir().unwrap();
    let mut rig = FolderRowsRig::start(base.path());
    let before = rig.bytes();
    for row in NEW_ROWS {
        let target = base.path().join(format!("created/{row:?}/deep"));
        rig.type_and_commit(row, &target.display().to_string());
        assert!(rig.controller.storage_view().dialog.is_some(), "{row:?}");
        assert!(target.is_dir(), "the write check created it");
        rig.controller.cancel_folder(row);
        let view = rig.controller.storage_view();
        assert!(view.dialog.is_none());
        assert_eq!(view.row(row).folder, rig.in_use(row).display().to_string());
        assert!(!target.exists(), "{row:?}: the created folders are removed");
        assert_eq!(rig.bytes(), before, "{row:?}");
    }
}

// tier: synthetic; layer: GUI controller
#[test]
fn storage_folder_startup_warnings() {
    use focusforge_gui::notifications::{Kind, NotificationAction};
    use focusforge_gui::storage_start::StartOutcome::*;
    let p = |name: &str| PathBuf::from(format!("/mnt/{name}"));
    let mut controller = AppController::new();
    controller.publish_start_outcomes(&[]);
    assert!(
        startup_warnings(&controller).is_empty(),
        "a clean start says nothing"
    );
    controller.publish_start_outcomes(&[
        LogFolderUnavailable {
            folder: p("logs"),
            fallback: Some(p("fallback-logs")),
        },
        CrashFolderUnavailable {
            folder: p("crashes"),
            fallback: Some(p("fallback-crashes")),
        },
        SettingsNotMoved {
            folder: p("target"),
            old: p("old"),
        },
        SettingsNotFound { folder: p("gone") },
        OldFilesNotDeleted {
            folder: p("leftovers"),
        },
        LogFolderUnavailable {
            folder: p("logs"),
            fallback: None,
        },
    ]);
    let records = startup_warnings(&controller);
    let words: Vec<(String, String)> = records
        .iter()
        .map(|r| (english(&r.title), english(&r.message)))
        .collect();
    let expected = [
        (
            "Log folder not available",
            "FocusForge could not use /mnt/logs and writes logs to /mnt/fallback-logs for now. No logs were deleted.",
        ),
        (
            "Crash report folder not available",
            "FocusForge could not use /mnt/crashes and saves crash reports to /mnt/fallback-crashes for now. No reports were deleted.",
        ),
        (
            "Settings not moved",
            "FocusForge could not move your settings to /mnt/target. They stay in /mnt/old.",
        ),
        (
            "Settings not found",
            "/mnt/gone is not available. FocusForge started with default settings and saves no changes until it is back.",
        ),
        (
            "Old files not fully deleted",
            "Some files in /mnt/leftovers could not be deleted. You can delete them yourself.",
        ),
        (
            "Log folder not available",
            "FocusForge could not use /mnt/logs and writes no logs for now. No logs were deleted.",
        ),
    ];
    assert_eq!(
        words,
        expected
            .map(|(t, m)| (t.to_string(), m.to_string()))
            .to_vec()
    );
    for record in &records {
        assert_eq!(record.kind, Kind::Warning);
        assert_eq!(record.action, Some(NotificationAction::ChangeFolder));
    }
}
