// SPDX-License-Identifier: GPL-3.0-only
//! The keyboard in the dialogs: Tab and Shift+Tab walk each dialog's buttons,
//! and Return, Space and Escape act on what they should.

use std::cell::RefCell;
use std::rc::Rc;

use focusforge_gui::{AppWindow, Shell};
use i_slint_backend_testing::{ElementHandle, ElementQuery};
use slint::ComponentHandle;
use slint::platform::{Key, PointerEventButton, WindowEvent};

use crate::common;

const CLOSE: &str = "Close dialog";

fn window() -> AppWindow {
    common::init_window_backend();
    let app = AppWindow::new().unwrap();
    app.window().set_size(slint::PhysicalSize::new(1440, 900));
    app
}

fn settle() {
    slint::platform::update_timers_and_animations();
}

fn send(app: &AppWindow, text: slint::SharedString, held: &[Key]) {
    for key in held {
        app.window().dispatch_event(WindowEvent::KeyPressed {
            text: (*key).into(),
        });
    }
    app.window()
        .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
    app.window()
        .dispatch_event(WindowEvent::KeyReleased { text });
    for key in held {
        app.window().dispatch_event(WindowEvent::KeyReleased {
            text: (*key).into(),
        });
    }
    settle();
}

fn press(app: &AppWindow, key: Key) {
    send(app, key.into(), &[]);
}

fn tab(app: &AppWindow) {
    press(app, Key::Tab);
}

fn shift_tab(app: &AppWindow) {
    send(app, Key::Tab.into(), &[Key::Shift]);
}

fn space(app: &AppWindow) {
    send(app, " ".into(), &[]);
}

fn outlines(app: &AppWindow) -> usize {
    ElementQuery::from_root(app)
        .match_id("FFFocusOutline::ring")
        .find_all()
        .len()
}

/// The label of the button drawing the focus outline, empty when none does.
fn outlined(app: &AppWindow) -> String {
    let labels: Vec<String> = ["FFButton", "FFIconButton"]
        .into_iter()
        .flat_map(|kind| {
            ElementQuery::from_root(app)
                .match_type_name(kind)
                .find_all()
        })
        .filter(|button| {
            button
                .query_descendants()
                .match_id("FFFocusOutline::ring")
                .find_first()
                .is_some()
        })
        .map(|button| button.accessible_label().unwrap_or_default().to_string())
        .collect();
    assert_eq!(
        labels.len(),
        outlines(app),
        "an outline outside the buttons"
    );
    labels.join(" + ")
}

fn tab_to(app: &AppWindow, label: &str) {
    for _ in 0..8 {
        tab(app);
        if outlined(app) == label {
            return;
        }
    }
    panic!("Tab never reached {label}");
}

fn button(app: &AppWindow, label: &str) -> ElementHandle {
    ElementQuery::from_root(app)
        .match_type_name("FFButton")
        .match_predicate({
            let label = label.to_string();
            move |e| e.accessible_label().is_some_and(|l| l == label.as_str())
        })
        .find_first()
        .unwrap_or_else(|| panic!("{label} is on screen"))
}

fn rig_dialog(app: &AppWindow, change: impl FnOnce(&mut focusforge_gui::RigView)) {
    let shell = app.global::<Shell>();
    shell.set_live_stack_selected(true);
    let mut rig = shell.get_rig();
    change(&mut rig);
    shell.set_rig(rig);
}

fn open(app: &AppWindow, dialog: &str) {
    let shell = app.global::<Shell>();
    match dialog {
        "question" => {
            shell.set_question_project_count(2);
            shell.set_question_open(true);
        }
        "merge" => shell.set_merge_open(true),
        "refusal" => {
            shell.set_refusal_dismiss_label("Cancel".into());
            shell.set_refusal_confirm_label("Retry".into());
            shell.set_refusal_closable(true);
            shell.set_refusal_open(true);
        }
        "mismatch" => shell.set_mismatch_open(true),
        "sources-missing" => shell.set_sources_missing_open(true),
        "export" => {
            shell.set_export_stage("ready".into());
            shell.set_export_open(true);
        }
        "frame-warning" => {
            shell.set_frame_warning_tertiary_label("Third".into());
            shell.set_frame_warning_secondary_label("Second".into());
            shell.set_frame_warning_confirm_label("Change".into());
            shell.set_frame_warning_open(true);
        }
        "divergence" => shell.set_divergence_open(true),
        "close-guard" => {
            shell.set_close_guard_secondary_label("Save".into());
            shell.set_close_guard_confirm_label("Discard".into());
            shell.set_close_guard_open(true);
        }
        "checkpoint-delete" => shell.set_checkpoint_delete_open(true),
        "working" | "logs" | "crashes" | "settings" => shell.set_folder_change_row(dialog.into()),
        "settings-existing" => {
            shell.set_folder_change_existing(true);
            shell.set_folder_change_row("settings".into());
        }
        "resume-runs" => shell.set_resume_list_open(true),
        "device-choice" => shell.set_device_choice_open(true),
        "rig-delete" => {
            shell.set_live_stack_selected(true);
            let mut editor = shell.get_rig_editor();
            editor.delete_asked = true;
            shell.set_rig_editor(editor);
        }
        "move-warning" => {
            shell.set_live_stack_selected(true);
            let mut jog = shell.get_jog_bar();
            jog.warning_open = true;
            shell.set_jog_bar(jog);
        }
        "driver" => rig_dialog(app, |rig| rig.driver_open = true),
        "connection-test" => {
            shell.set_live_stack_selected(true);
            let mut test = shell.get_rig_test();
            test.open = true;
            shell.set_rig_test(test);
        }
        "test-close" => shell.set_test_close_open(true),
        "live-close" => shell.set_live_close_open(true),
        "rail-close" => shell.set_rail_close_open(true),
        "series-stop" => shell.set_series_stop_open(true),
        other => panic!("no dialog {other}"),
    }
    settle();
}

/// Each dialog with its buttons from left to right, then the close control.
const DIALOGS: &[(&str, &[&str])] = &[
    (
        "question",
        &["Cancel", "Open as one project", "Open as 2 projects"],
    ),
    ("merge", &["Cancel", "Merge", CLOSE]),
    ("refusal", &["Cancel", "Retry", CLOSE]),
    (
        "mismatch",
        &["Cancel", "Find frames…", "Open anyway", CLOSE],
    ),
    ("sources-missing", &["Close", "Find frames…", CLOSE]),
    ("export", &["Cancel", "Export", CLOSE]),
    (
        "frame-warning",
        &["Cancel", "Third", "Second", "Change", CLOSE],
    ),
    ("divergence", &["Discard", "Keep"]),
    ("close-guard", &["Cancel", "Save", "Discard", CLOSE]),
    ("checkpoint-delete", &["Cancel", "Delete", CLOSE]),
    (
        "working",
        &["Cancel", "Keep old files", "Delete old files", CLOSE],
    ),
    (
        "logs",
        &["Cancel", "Keep old logs", "Delete old logs", CLOSE],
    ),
    (
        "crashes",
        &["Cancel", "Keep old reports", "Delete old reports", CLOSE],
    ),
    ("settings", &["Cancel", "Move settings", CLOSE]),
    (
        "settings-existing",
        &["Cancel", "Use its settings", "Keep my settings", CLOSE],
    ),
    ("resume-runs", &["Cancel", "Resume", CLOSE]),
    ("device-choice", &["Cancel", "Choose", CLOSE]),
    ("rig-delete", &["Cancel", "Delete", CLOSE]),
    (
        "move-warning",
        &[
            "Cancel",
            "Move, don't ask again this session",
            "Move",
            CLOSE,
        ],
    ),
    ("driver", &["Decline", "Run and connect", CLOSE]),
    ("connection-test", &["Close", CLOSE]),
    ("test-close", &["Cancel", "Stop test", CLOSE]),
    ("live-close", &["Cancel", "Stop and close", CLOSE]),
    ("rail-close", &["Cancel", "Stop rail and quit", CLOSE]),
    ("series-stop", &["Continue", "Stop", CLOSE]),
];

#[test]
fn tab_and_shift_tab_walk_every_dialogs_buttons_and_stay_inside() {
    for (dialog, buttons) in DIALOGS {
        let app = window();
        open(&app, dialog);
        assert_eq!(outlines(&app), 0, "{dialog}: opening outlines nothing");
        for label in buttons.iter().chain(buttons.iter()) {
            tab(&app);
            assert_eq!(outlined(&app), *label, "{dialog}: Tab");
        }

        let app = window();
        open(&app, dialog);
        for label in buttons.iter().rev() {
            shift_tab(&app);
            assert_eq!(outlined(&app), *label, "{dialog}: Shift+Tab");
        }
        // One stop without an outline lies between the first and the last.
        shift_tab(&app);
        assert_eq!(outlined(&app), "", "{dialog}: Shift+Tab past the first");
        shift_tab(&app);
        assert_eq!(
            outlined(&app),
            *buttons.last().unwrap(),
            "{dialog}: Shift+Tab wraps"
        );
    }
}

type Log = Rc<RefCell<Vec<&'static str>>>;

fn logged(app: &AppWindow) -> Log {
    let log = Log::default();
    let shell = app.global::<Shell>();
    macro_rules! log_each {
        ($($on:ident => $name:literal),*) => {$(
            shell.$on({
                let log = log.clone();
                move || log.borrow_mut().push($name)
            });
        )*};
    }
    log_each!(
        on_checkpoint_delete_cancelled => "delete cancelled",
        on_checkpoint_delete_confirmed => "delete confirmed",
        on_close_guard_cancelled => "guard cancelled",
        on_close_guard_secondary_pressed => "guard saved",
        on_close_guard_confirmed => "guard discarded"
    );
    log
}

#[test]
fn return_and_space_activate_only_the_focused_button() {
    let cases = [
        ("checkpoint-delete", "Cancel", "delete cancelled"),
        ("checkpoint-delete", "Delete", "delete confirmed"),
        ("checkpoint-delete", CLOSE, "delete cancelled"),
        ("close-guard", "Cancel", "guard cancelled"),
        ("close-guard", "Save", "guard saved"),
        ("close-guard", "Discard", "guard discarded"),
    ];
    for (dialog, label, expected) in cases {
        let app = window();
        let log = logged(&app);
        open(&app, dialog);
        tab_to(&app, label);
        press(&app, Key::Return);
        assert_eq!(*log.borrow(), [expected], "{dialog} {label}: Return");
        log.borrow_mut().clear();
        space(&app);
        assert_eq!(*log.borrow(), [expected], "{dialog} {label}: Space");
    }
}

#[test]
fn a_modified_return_on_a_focused_cancel_confirms_nothing() {
    let app = window();
    let log = logged(&app);
    open(&app, "checkpoint-delete");
    tab_to(&app, "Cancel");
    send(&app, Key::Return.into(), &[Key::Shift]);
    send(&app, Key::Return.into(), &[Key::Control]);
    assert_eq!(*log.borrow(), [""; 0]);
}

#[test]
fn escape_from_a_focused_button_cancels_the_dialog() {
    for (dialog, label, cancelled) in [
        ("checkpoint-delete", "Delete", "delete cancelled"),
        ("close-guard", CLOSE, "guard cancelled"),
    ] {
        let app = window();
        let log = logged(&app);
        open(&app, dialog);
        press(&app, Key::Return);
        tab_to(&app, label);
        press(&app, Key::Escape);
        assert_eq!(*log.borrow(), [cancelled], "{dialog}: Escape on {label}");
    }
}

#[test]
fn a_dialog_raised_over_another_takes_the_keys() {
    let app = window();
    let log = logged(&app);
    open(&app, "checkpoint-delete");
    tab_to(&app, "Delete");
    open(&app, "close-guard");
    assert_eq!(outlines(&app), 0, "the covered button loses the focus");
    press(&app, Key::Return);
    space(&app);
    assert_eq!(*log.borrow(), [""; 0]);
    tab(&app);
    assert_eq!(outlined(&app), "Cancel");
    press(&app, Key::Return);
    assert_eq!(*log.borrow(), ["guard cancelled"]);

    app.global::<Shell>().set_close_guard_open(false);
    settle();
    log.borrow_mut().clear();
    press(&app, Key::Return);
    assert_eq!(*log.borrow(), [""; 0]);
    tab(&app);
    assert_eq!(outlined(&app), "Cancel", "the dialog below takes Tab again");
}

#[test]
fn a_click_draws_no_outline_and_a_reopened_dialog_none_either() {
    let app = window();
    let log = logged(&app);
    open(&app, "checkpoint-delete");
    button(&app, "Cancel").mock_single_click(PointerEventButton::Left);
    settle();
    assert_eq!(*log.borrow(), ["delete cancelled"]);
    assert_eq!(outlines(&app), 0);

    tab_to(&app, "Delete");
    app.global::<Shell>().set_checkpoint_delete_open(false);
    settle();
    open(&app, "checkpoint-delete");
    assert_eq!(outlines(&app), 0);
}
