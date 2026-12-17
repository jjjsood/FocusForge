// SPDX-License-Identifier: GPL-3.0-only

//! The Live stack tab: opening, selecting and closing it beside project
//! tabs, its greyed Start capture, and its Settings tab, driven through
//! `AppController` and a headless window.

use crate::common;
use focusforge_gui::Shell;
use std::path::PathBuf;

use focusforge_capture::reshoot::RESHOOT_PARAMS;
use focusforge_capture::sequencer::SEQUENCER_PARAMS;
use focusforge_core::params::ParamKind;
use focusforge_gui::AppController;
use focusforge_gui::live_stack::RangeField;
use focusforge_gui::texts::{Text, english};
use i_slint_backend_testing::ElementQuery;
use slint::platform::WindowEvent;
use slint::{ComponentHandle, Model};

use common::headless as rig_with;

/// The strip's rows as (title, glyph, selected).
fn tabs(controller: &AppController) -> Vec<(String, String, bool)> {
    controller
        .project_tabs()
        .into_iter()
        .map(|t| {
            let title = t.title_key.map_or(t.title, |key| english(&Text::new(key)));
            (title, t.leading_icon, t.selected)
        })
        .collect()
}

#[test]
fn live_stack_tab_opens_once_beside_project_tabs() {
    let rig = rig_with(common::controller_with_frames("live_stack_tab", 2));
    rig.controller.lock().unwrap().select_plus();
    rig.pump();

    // The new-tab card keeps its copy and offers "Take live stack".
    assert!(rig.app.global::<Shell>().get_show_empty_state());
    for text in ["No project open", "Open\u{2026}", "Take live stack"] {
        assert!(rig.shows(text), "{text}: {:?}", rig.labels());
    }
    assert!(
        rig.labels().iter().any(|l| l.starts_with("Drop")),
        "{:?}",
        rig.labels()
    );

    rig.press("Take live stack");
    let project = rig.controller.lock().unwrap().project_tabs()[0]
        .title
        .clone();
    let opened = vec![
        (project.clone(), String::new(), false),
        ("Live stack".to_string(), "camera".to_string(), true),
    ];
    assert_eq!(tabs(&rig.controller.lock().unwrap()), opened);
    assert!(rig.app.global::<Shell>().get_live_stack_selected());
    assert!(!rig.app.global::<Shell>().get_show_empty_state());

    // Canvas, dock and toolbar of the empty tab.
    assert!(rig.found("FFCanvas::live-frame-placeholder"));
    assert!(rig.found("FFCanvas::live-composite-placeholder"));
    assert!(!rig.found("FFDock::mode-switch"));
    assert!(!rig.found("FFDock::checkpoint-panel"));
    for text in [
        "Images",
        "Settings",
        "Next run",
        "Range not set yet",
        "Set it in Settings or with the jog bar.",
        "No frames yet",
        "Waiting for the first frame",
        "The composite builds up here",
    ] {
        assert!(rig.shows(text), "{text}: {:?}", rig.labels());
    }
    // The bottom bar keeps its overlay-mode selector on the Live stack.
    assert!(rig.found("FFBottomBar::overlay-selector"));
    // The rig status names the missing plan, then counts it.
    let duration = "\u{2248} 13 s";
    assert!(rig.shows("Start is empty"), "{:?}", rig.labels());
    assert!(!rig.shows(duration));
    {
        let mut controller = rig.controller.lock().unwrap();
        controller.live_edit_range(RangeField::Start, "-10");
        controller.live_edit_range(RangeField::End, "-5");
        controller.live_edit_range(RangeField::Step, "422.4");
    }
    rig.pump();
    assert!(rig.shows("13") && rig.shows(duration), "{:?}", rig.labels());
    assert!(!rig.shows("Range not set yet"));
    rig.controller
        .lock()
        .unwrap()
        .live_edit_range(RangeField::End, "abc");
    rig.pump();
    assert!(rig.shows("End is not valid") && !rig.shows(duration));

    // Pressed again it selects the one tab.
    rig.controller.lock().unwrap().select_plus();
    rig.pump();
    rig.press("Take live stack");
    assert_eq!(tabs(&rig.controller.lock().unwrap()), opened);

    // The project tab beside it still selects, and the strip index selects
    // the Live stack tab back.
    rig.controller.lock().unwrap().select_project(0);
    rig.pump();
    assert_eq!(
        tabs(&rig.controller.lock().unwrap()),
        vec![
            (project.clone(), String::new(), true),
            ("Live stack".to_string(), "camera".to_string(), false),
        ]
    );
    assert!(!rig.app.global::<Shell>().get_live_stack_selected());
    assert!(rig.found("FFDock::mode-switch"));
    rig.controller.lock().unwrap().select_project(1);
    assert_eq!(tabs(&rig.controller.lock().unwrap()), opened);

    // Closing it returns to "+" with the project tab still open.
    rig.controller.lock().unwrap().request_close(1);
    rig.pump();
    let controller = rig.controller.lock().unwrap();
    assert!(controller.plus_selected());
    assert_eq!(tabs(&controller), vec![(project, String::new(), false)]);
    assert!(rig.app.global::<Shell>().get_show_empty_state());
}

#[test]
fn start_capture_reason_names_the_rig_then_the_calculator() {
    let rig = rig_with(AppController::new());
    rig.controller.lock().unwrap().take_live_stack();
    rig.pump();

    let button = ElementQuery::from_root(&rig.app)
        .match_accessible_label("Start capture")
        .find_first()
        .expect("Start capture is on the toolbar");
    assert_eq!(button.accessible_enabled(), Some(false));
    assert_eq!(
        rig.app.global::<Shell>().get_start_capture_reason(),
        "Choose a rig"
    );
    assert!(rig.shows("Choose a rig"));
    assert_eq!(rig.app.global::<Shell>().get_stage_word(), "Not ready");

    rig.controller.lock().unwrap().toggle_calculator();
    rig.pump();
    assert_eq!(
        rig.app.global::<Shell>().get_start_capture_reason(),
        "Close Step calculator"
    );
    rig.controller.lock().unwrap().toggle_calculator();
    rig.pump();
    assert_eq!(
        rig.app.global::<Shell>().get_start_capture_reason(),
        "Choose a rig"
    );
}

#[test]
fn live_settings_follow_the_capture_schemas() {
    let rig = rig_with(AppController::new());
    rig.controller.lock().unwrap().take_live_stack();
    rig.pump();
    let settings = rig.app.global::<Shell>().get_live_settings();

    // TIMING reads SEQUENCER_PARAMS, Backlash prerun absent; Re-shoot reads
    // RESHOOT_PARAMS.
    let timing: Vec<(String, String, String)> = settings
        .timing
        .iter()
        .map(|row| {
            (
                row.id.to_string(),
                row.label.to_string(),
                row.text.to_string(),
            )
        })
        .collect();
    let expected: Vec<(String, String, String)> = ["settle_s", "post_shot_s", "frame_timeout_s"]
        .iter()
        .map(|id| {
            let desc = SEQUENCER_PARAMS.iter().find(|d| d.id == *id).unwrap();
            let value = desc.default.as_f64().unwrap().to_string();
            (id.to_string(), desc.label.clone(), value)
        })
        .collect();
    assert_eq!(timing, expected);
    assert!(!timing.iter().any(|(id, ..)| id == "prerun_mm"));
    assert_eq!(settings.reshoot_label, RESHOOT_PARAMS[0].label.as_str());
    assert_eq!(
        settings.reshoot_text,
        RESHOOT_PARAMS[0].default.as_i64().unwrap().to_string()
    );

    // A refused TIMING value shows its violation and keeps the last value.
    let ParamKind::Float { max, .. } = SEQUENCER_PARAMS
        .iter()
        .find(|d| d.id == "settle_s")
        .unwrap()
        .kind
    else {
        panic!("settle_s is a float parameter");
    };
    let refused = (max + 10.0).to_string();
    rig.controller
        .lock()
        .unwrap()
        .live_edit_timing("settle_s", &refused);
    rig.pump();
    let row = rig
        .app
        .global::<Shell>()
        .get_live_settings()
        .timing
        .row_data(0)
        .unwrap();
    assert_eq!(
        row.error.as_str(),
        format!("value {refused} is outside the allowed range [0, {max}]")
    );
    let entered = rig.controller.lock().unwrap().calculator_view().entered;
    assert!(
        entered.contains(&("Wait before shot".to_string(), "1 s".to_string())),
        "{entered:?}"
    );

    // Re-shoot passes stops at its bounds.
    let (min, max) = match RESHOOT_PARAMS[0].kind {
        ParamKind::Int { min, max } => (min, max),
        _ => panic!("re-shoot passes is an int parameter"),
    };
    rig.controller.lock().unwrap().live_step_reshoot(100);
    rig.pump();
    let settings = rig.app.global::<Shell>().get_live_settings();
    assert_eq!(settings.reshoot_text, max.to_string());
    assert!(!settings.reshoot_can_increment && settings.reshoot_can_decrement);
    rig.controller.lock().unwrap().live_step_reshoot(-100);
    rig.pump();
    let settings = rig.app.global::<Shell>().get_live_settings();
    assert_eq!(settings.reshoot_text, min.to_string());
    assert!(settings.reshoot_can_increment && !settings.reshoot_can_decrement);

    // The range: rig status and Next run for -10 -> -5 mm at 422.4 um,
    // then an End that is not a number.
    {
        let mut controller = rig.controller.lock().unwrap();
        controller.live_edit_range(RangeField::Start, "-10");
        controller.live_edit_range(RangeField::End, "-5");
        controller.live_edit_range(RangeField::Step, "422,4");
    }
    rig.pump();
    let settings = rig.app.global::<Shell>().get_live_settings();
    let info = rig.app.global::<Shell>().get_live_info();
    assert_eq!(
        (info.frames.as_str(), info.duration.as_str()),
        ("13", "\u{2248} 13 s")
    );
    assert_eq!(info.depth_range, "5.000 mm");
    let summary: Vec<(String, String)> = settings
        .summary
        .iter()
        .map(|row| (row.label.to_string(), row.value.to_string()))
        .collect();
    assert_eq!(summary.len(), 3, "{summary:?}");
    assert_eq!(
        summary[0],
        (
            "Range".into(),
            "\u{2212}10.000 \u{2192} \u{2212}5.000 mm".into()
        )
    );
    assert_eq!(summary[1], ("Step".into(), "422.4 \u{00B5}m".into()));
    assert_eq!(summary[2], ("Re-shoot".into(), format!("{min} passes")));
    rig.controller
        .lock()
        .unwrap()
        .live_edit_range(RangeField::End, "abc");
    rig.pump();
    let settings = rig.app.global::<Shell>().get_live_settings();
    assert!(settings.end.invalid && !settings.start.invalid);
    assert_eq!(rig.app.global::<Shell>().get_live_info().frames, "");
    assert_eq!(settings.summary.row_count(), 0);

    // The output folder defaults to the FocusForge folder under Pictures (the
    // parent of the runs), shown with its caption, and is not created.
    let view = rig.controller.lock().unwrap().live_settings_view().unwrap();
    let shown = view.output_folder.clone();
    assert!(
        shown.ends_with("/FocusForge") || shown.ends_with("\\FocusForge"),
        "{shown}"
    );
    assert!(!shown.contains("live-stack-"), "{shown}");
    // The bridge sets the dock tab from its event loop, which does not run here.
    rig.app.global::<Shell>().set_dock_tab("settings".into());
    rig.pump();
    // The parent may already exist on the host (an earlier real run made it), so
    // the caption must follow the disk, not be assumed.
    assert_eq!(
        rig.shows("Created at start"),
        !std::path::Path::new(&shown).exists(),
        "{shown}: {:?}",
        rig.labels()
    );
    for heading in ["Range", "Timing", "Output"] {
        assert!(rig.shows(heading), "{heading}: {:?}", rig.labels());
    }
    assert!(!rig.labels().iter().any(|l| l.contains("Backlash")));

    // A picked folder replaces the default.
    rig.controller
        .lock()
        .unwrap()
        .live_set_output_folder(PathBuf::from("/shoots/mantis"));
    let view = rig.controller.lock().unwrap().live_settings_view().unwrap();
    assert_eq!(view.output_folder, "/shoots/mantis");
}

#[test]
fn live_stack_pane_leaves_without_its_card_and_docks_back() {
    let rig = rig_with(AppController::new());
    rig.press("Take live stack");
    let undock_controls = || {
        ElementQuery::from_root(&rig.app)
            .match_id("FFPane::pane-undock")
            .find_all()
    };
    let cards = || {
        [
            rig.found("FFCanvas::live-frame-placeholder"),
            rig.found("FFCanvas::live-composite-placeholder"),
        ]
    };
    for (index, pane, cards_left) in [(0, "frame", [false, true]), (1, "composite", [true, false])]
    {
        assert_eq!(cards(), [true, true], "{pane}: docked");
        let controls = undock_controls();
        assert_eq!(controls.len(), 2, "{pane}: one per pane without a project");

        rig.click(&controls[index]);
        rig.pump();
        assert_eq!(rig.app.global::<Shell>().get_detached_pane(), pane);
        assert_eq!(cards(), cards_left, "{pane}: detached");
        assert!(undock_controls().is_empty(), "{pane}: the last pane stays");

        focusforge_gui::bridge::dock_comparison_for_inspection();
        rig.pump();
        assert_eq!(rig.app.global::<Shell>().get_detached_pane(), "");
    }
}

/// Before its first frame the Live frame pane is labelled "Frame" with no
/// project open; off the Live stack the same pane shows no label.
#[test]
fn live_frame_pane_is_labelled_frame_before_the_first_frame() {
    let rig = rig_with(AppController::new());
    rig.press("Take live stack");
    assert_eq!(rig.controller.lock().unwrap().frame_pane_label(), "Frame");

    let shell = rig.app.global::<Shell>();
    shell.set_frame_label("Frame".into());
    assert!(rig.shows("Frame"), "{:?}", rig.labels());
    shell.set_live_stack_selected(false);
    assert!(!rig.shows("Frame"), "{:?}", rig.labels());
}

#[test]
fn live_stack_output_folder_field_shows_the_whole_path_and_takes_typing() {
    let rig = rig_with(AppController::new());
    rig.press("Take live stack");
    // The bridge sets the dock tab from its event loop, which does not run here.
    rig.app.global::<Shell>().set_dock_tab("settings".into());
    let field = |path: &str| {
        rig.controller
            .lock()
            .unwrap()
            .live_set_output_folder(PathBuf::from(path));
        rig.pump();
        assert_eq!(
            rig.app.global::<Shell>().get_live_settings().output_folder,
            path
        );
        let wanted = path.to_string();
        ElementQuery::from_root(&rig.app)
            .match_descendants()
            .match_predicate(|e| e.type_name().as_deref() == Some("FFFolderField"))
            .find_all()
            .into_iter()
            .find(|field| {
                let wanted = wanted.clone();
                field
                    .query_descendants()
                    .match_predicate(move |e| e.accessible_value().as_deref() == Some(&*wanted))
                    .find_first()
                    .is_some()
            })
            .unwrap_or_else(|| panic!("a field holds {path}"))
    };
    let width = field("/s").size().width;
    let long = "/shoots/a-folder-name-that-is-far-wider-than-its-field/and/more/below/it";
    let shown = field(long);
    assert_eq!(shown.size().width, width, "the field keeps its width");

    rig.click(&shown);
    for pressed in [true, false] {
        let text = "#".into();
        rig.app.window().dispatch_event(if pressed {
            WindowEvent::KeyPressed { text }
        } else {
            WindowEvent::KeyReleased { text }
        });
    }
    rig.pump();
    let typed = rig.controller.lock().unwrap().live_output_folder().unwrap();
    let typed = typed.to_str().unwrap();
    assert_eq!(typed.replacen('#', "", 1), long, "{typed}");
    assert_ne!(typed, long, "the click set a cursor and the key typed");
}
