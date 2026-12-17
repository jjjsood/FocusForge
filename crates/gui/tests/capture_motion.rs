// SPDX-License-Identifier: GPL-3.0-only

//! Rail motion in the Live stack tab: the jog bar, Set | Go to, the jog keys
//! and the warning for a rail that reports no travel limits.

mod common;

use focusforge_gui::Shell;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use common::Headless;
use common::capture::*;
use focusforge_capture::profile;
use focusforge_capture::setup::{Outcome, StepStatus};
use focusforge_core::params::ParamValue;
use focusforge_gui::analytics::AnalyticsView;
use focusforge_gui::bridge::{push_analytics, window_stop_key};
use focusforge_gui::input_map::{Action, ActionEvent, Modifiers};
use focusforge_gui::live_stack::{FindRangeView, JogBarView, RangeField};
use focusforge_gui::rig::{Column, FailureCause, RigStatus};
use focusforge_gui::texts::{Text, TextKey, english};
use focusforge_gui::{AppController, ChromeKey, ShellEvent};
use i_slint_backend_testing::{AccessibleRole, ElementHandle, ElementQuery, mock_elapsed_time};
use slint::platform::{Key, PointerEventButton, WindowEvent};
use slint::winit_030::winit::keyboard::{Key as WinitKey, ModifiersState, NamedKey};
use slint::{ComponentHandle as _, LogicalPosition, Model as _};
use tempfile::TempDir;

/// The simulated rail opens at the low end of its travel.
const LOW_NM: i64 = -10_000_000;

/// A connected simulated rig; `travel` false reports no travel limits.
fn jog_window(config: &Path, travel: bool, extra: &str) -> Headless {
    save_simulator(config, "sim", &format!("report_travel = {travel}\n{extra}"));
    connected_window(config)
}

fn position(w: &Headless) -> i64 {
    let c = w.controller.lock().unwrap();
    c.rig().position_nm().expect("the position is read back")
}

fn warned(w: &Headless) -> bool {
    w.controller.lock().unwrap().move_warning_open()
}

/// Applies `change` to the controller and waits for the rig to answer.
fn act(w: &Headless, change: impl FnOnce(&mut AppController)) {
    change(&mut w.controller.lock().unwrap());
    settle(w);
}

/// A coarse jog step of the default mechanics.
const STEP_NM: i64 = 100_000;

fn bar(w: &Headless) -> JogBarView {
    w.controller.lock().unwrap().jog_bar_view()
}

/// A connected simulated rig whose profile jogs by 250 µm, or 5 µm fine.
fn stepped_window(config: &Path, fine_um: f64) -> Headless {
    save_simulator(config, "sim", "");
    let dir = config.join("capture-profiles");
    let mut saved = profile::load(&dir, "sim").expect("the profile loads");
    for (id, um) in [("jog_step_um", 250.0), ("fine_jog_step_um", fine_um)] {
        saved
            .mechanics
            .insert(id.to_string(), ParamValue::Float(um));
    }
    profile::save(&dir, "sim", &saved).expect("the profile saves");
    connected_window(config)
}

/// Presses the jog bar's button `label` and waits for the rig to answer.
fn press_bar(w: &Headless, label: &str) {
    press_in(w, "FFJogBar", label);
    settle(w);
}

/// Opens or closes the bar's mode list.
fn toggle_mode_list(w: &Headless) {
    let field = ElementQuery::from_root(&w.app)
        .match_descendants()
        .match_accessible_role(AccessibleRole::Combobox)
        .match_accessible_label("Mode")
        .find_first()
        .expect("the bar holds the mode field");
    w.click(&field);
    w.pump();
}

/// Opens the bar's mode list and picks `mode`.
fn choose_mode(w: &Headless, mode: &str) {
    toggle_mode_list(w);
    common::settle_slide();
    w.press(mode);
    w.pump();
}

fn range(w: &Headless, field: RangeField, text: &str) {
    w.controller.lock().unwrap().live_edit_range(field, text);
    w.pump();
}

/// Lets a started move run for a while, then drains the rig worker.
fn run_a_while(w: &Headless) {
    thread::sleep(Duration::from_millis(300));
    poll(w);
}

#[test]
fn capture_motion_jog_buttons_move_by_the_chosen_step_and_show_the_read_back() {
    let config = TempDir::new().unwrap();
    let w = stepped_window(config.path(), 5.0);
    assert_eq!(position(&w), LOW_NM);

    press_bar(&w, "Forward");
    assert_eq!(position(&w), LOW_NM + 250_000);
    let shown = w.app.global::<Shell>().get_live_info();
    assert_eq!(shown.position, "\u{2212}9.750 mm");
    assert_eq!(shown.chip, "Counted");

    w.press(&words(&bar(&w).fine_label));
    w.pump();
    assert!(bar(&w).fine);
    press_bar(&w, "Forward");
    assert_eq!(position(&w), LOW_NM + 255_000);
    press_bar(&w, "Back");
    assert_eq!(position(&w), LOW_NM + 250_000);

    w.press(&words(&bar(&w).coarse_label));
    w.pump();
    press_bar(&w, "Back");
    assert_eq!(position(&w), LOW_NM);
}

#[test]
fn capture_motion_jog_raises_a_fine_step_below_the_minimum_and_says_so() {
    let config = TempDir::new().unwrap();
    let w = stepped_window(config.path(), 0.5);
    w.press(&words(&bar(&w).fine_label));
    w.pump();
    press_bar(&w, "Forward");
    assert_eq!(position(&w), LOW_NM + 1000);
    assert!(w.shows("Step raised to the rail's minimum, 1 \u{00B5}m"));
}

#[test]
fn capture_motion_jog_past_the_travel_stays_and_says_why() {
    let config = TempDir::new().unwrap();
    let w = stepped_window(config.path(), 5.0);
    press_bar(&w, "Back");
    assert_eq!(position(&w), LOW_NM);
    assert!(
        w.shows("Jog back: target \u{2212}10.250 mm is outside the travel \u{2212}10 to 100 mm")
    );
    assert_eq!(status(&w), RigStatus::Connected);
}

#[test]
fn capture_motion_jog_stop_ends_a_long_go_to_between_start_and_target() {
    let config = TempDir::new().unwrap();
    let w = stepped_window(config.path(), 5.0);
    range(&w, RangeField::Start, "0");
    range(&w, RangeField::End, "80");
    range(&w, RangeField::Step, "1000");
    choose_mode(&w, "Go to");
    press_in(&w, "FFJogBar", "End");
    run_a_while(&w);
    let moving = w.app.global::<Shell>().get_jog_bar();
    assert!(moving.moving);
    assert_eq!(
        w.app.global::<Shell>().get_live_info().position,
        "\u{2212}10.000 mm"
    );
    assert!(w.shows("Moving to End"));
    assert_eq!(reason(&w), "Wait for the rail to stop");

    press_bar(&w, "Stop");
    let stopped = position(&w);
    assert!(LOW_NM < stopped && stopped < 80_000_000, "{stopped}");
    assert_eq!(status(&w), RigStatus::Connected);
    assert_eq!(bar(&w).error, None);
    assert!(!w.app.global::<Shell>().get_jog_bar().moving);
}

#[test]
fn capture_motion_jog_on_a_lost_device_greys_the_bar() {
    let config = TempDir::new().unwrap();
    let w = jog_window(config.path(), true, "fault = \"device-not-responding\"");

    press_bar(&w, "Forward");
    assert!(matches!(
        status(&w),
        RigStatus::Failed {
            cause: FailureCause::Outcome(Outcome::DeviceNotResponding),
            ..
        }
    ));
    assert!(w.shows("Device not responding"), "{:?}", w.labels());
    let info = w.app.global::<Shell>().get_live_info();
    assert_eq!(info.position, "\u{2014} mm");
    assert_eq!(info.chip, "");
    let shown = w.app.global::<Shell>().get_jog_bar();
    for label in ["Back", "Forward", "Start", "End", "Stop"] {
        let button = ElementQuery::from_root(&w.app)
            .match_descendants()
            .match_predicate(|e| e.type_name().as_deref() == Some("FFJogBar"))
            .find_first()
            .expect("the bar is on screen")
            .query_descendants()
            .match_accessible_label(label)
            .find_first()
            .unwrap_or_else(|| panic!("the bar holds {label}"));
        assert_eq!(button.accessible_enabled(), Some(false), "{label}");
    }
    assert!(!shown.idle && !shown.moving, "the step switch and mode too");
}

#[test]
fn capture_motion_goto_set_writes_the_range_and_go_to_moves_to_each_end() {
    let config = TempDir::new().unwrap();
    let w = stepped_window(config.path(), 5.0);
    range(&w, RangeField::Step, "50");

    // Neither end set: Go to cannot be chosen.
    choose_mode(&w, "Go to");
    assert!(!bar(&w).goto_available && !bar(&w).goto_mode);
    toggle_mode_list(&w);
    assert_eq!(button_enabled(&w, "Go to"), Some(false));
    toggle_mode_list(&w);

    press_bar(&w, "Start");
    press_bar(&w, "Forward");
    press_bar(&w, "End");
    let settings = w
        .controller
        .lock()
        .unwrap()
        .live_settings_view()
        .expect("the Live stack tab");
    assert_eq!(settings.start.text, "\u{2212}10.000");
    assert_eq!(settings.end.text, "\u{2212}9.750");
    assert_eq!(settings.info.frames, "6");

    choose_mode(&w, "Go to");
    assert!(bar(&w).goto_mode);
    assert!(bar(&w).end_current);
    press_bar(&w, "Start");
    assert_eq!(position(&w), LOW_NM);
    assert!(bar(&w).start_current && !bar(&w).end_current);
    press_bar(&w, "End");
    assert_eq!(position(&w), LOW_NM + 250_000);
    assert!(bar(&w).end_current && !bar(&w).start_current);

    range(&w, RangeField::End, "");
    assert!(!bar(&w).end_enabled, "an end not set is greyed");
}

#[test]
fn capture_motion_goto_refuses_an_end_outside_the_travel_until_it_changes() {
    let config = TempDir::new().unwrap();
    let w = stepped_window(config.path(), 5.0);
    range(&w, RangeField::Start, "0");
    range(&w, RangeField::End, "120");
    range(&w, RangeField::Step, "1000");
    assert_eq!(reason(&w), "Range is outside the travel");
    choose_mode(&w, "Go to");
    assert!(bar(&w).end_enabled, "enabled until pressed");

    press_bar(&w, "End");
    assert_eq!(position(&w), LOW_NM, "refused before any move");
    assert!(w.shows("Go to end: target 120 mm is outside the travel \u{2212}10 to 100 mm"));
    assert!(!bar(&w).end_enabled);

    range(&w, RangeField::End, "-9");
    assert!(bar(&w).end_enabled);
    assert_ne!(reason(&w), "Range is outside the travel");
    press_bar(&w, "End");
    assert_eq!(position(&w), -9_000_000);
}

#[test]
fn capture_motion_goto_enables_a_refused_end_once_the_travel_changes() {
    let config = TempDir::new().unwrap();
    save_simulator(config.path(), "notravel", "report_travel = false");
    let w = stepped_window(config.path(), 5.0);
    range(&w, RangeField::End, "120");
    choose_mode(&w, "Go to");
    press_bar(&w, "End");
    assert_eq!(button_enabled(&w, "End"), Some(false));

    w.controller
        .lock()
        .unwrap()
        .select_rig_profile("notravel")
        .unwrap();
    connect(&w);
    assert_eq!(button_enabled(&w, "End"), Some(true));
}

#[test]
fn capture_motion_goto_refuses_nothing_on_a_rig_without_travel() {
    let config = TempDir::new().unwrap();
    let w = jog_window(config.path(), false, "");
    range(&w, RangeField::Start, "-11");
    range(&w, RangeField::End, "-10.5");
    range(&w, RangeField::Step, "100");
    assert_ne!(reason(&w), "Range is outside the travel");
    choose_mode(&w, "Go to");
    press_bar(&w, "Start");
    w.press("Move");
    settle(&w);
    assert_eq!(position(&w), -11_000_000);
    assert_eq!(bar(&w).error, None);
}

#[test]
fn capture_motion_move_warning_dialog_answers_through_the_window() {
    let config = TempDir::new().unwrap();
    let w = jog_window(config.path(), false, "");
    let ask = || {
        press_bar(&w, "Forward");
        assert!(w.shows("This rail does not know its ends"));
    };
    let closed = |how: &str, at: i64| {
        settle(&w);
        assert!(!warned(&w), "{how}");
        assert!(!w.shows("This rail does not know its ends"), "{how}");
        assert_eq!(position(&w), at, "{how}");
    };
    let start = position(&w);

    ask();
    tap(&w, Key::Escape, false);
    closed("Esc", start);
    ask();
    w.press("Close dialog");
    w.pump();
    closed("\u{d7}", start);
    ask();
    w.press("Cancel");
    w.pump();
    closed("Cancel", start);
    ask();
    w.press("Move");
    w.pump();
    closed("Move", start + STEP_NM);
    ask();
    w.press("Move, don't ask again this session");
    w.pump();
    closed("don't ask again", start + 2 * STEP_NM);
    press_bar(&w, "Forward");
    closed("a later move", start + 3 * STEP_NM);
}

#[test]
fn capture_motion_keys_jog_by_the_step_each_names() {
    let config = TempDir::new().unwrap();
    let w = stepped_window(config.path(), 5.0);
    for (key, shift, offset) in [
        (Key::RightArrow, false, 250_000),
        (Key::LeftArrow, false, 0),
        (Key::RightArrow, true, 5_000),
        (Key::LeftArrow, true, 0),
    ] {
        tap(&w, key, shift);
        settle(&w);
        assert_eq!(position(&w), LOW_NM + offset, "shift {shift}");
        assert!(!bar(&w).fine);
    }

    type Step = fn(&mut AppController);
    let blocked: [(&str, Step, Step); 5] = [
        (
            "project tab",
            |c| {
                common::open_mantis64_tab(c, "capture_motion_project_tab", 2);
            },
            |c| c.take_live_stack(),
        ),
        (
            "calculator",
            |c| {
                c.toggle_calculator();
            },
            |c| c.close_calculator(),
        ),
        (
            "Rig settings",
            |c| c.open_rig_settings(),
            |c| c.close_rig_settings(),
        ),
        (
            "Analytics",
            |c| {
                c.toggle_analytics();
            },
            |c| c.close_analytics(),
        ),
        (
            "another tab",
            |c| {
                c.select_plus();
            },
            |c| c.take_live_stack(),
        ),
    ];
    for (name, open, close) in blocked {
        act(&w, open);
        tap(&w, Key::RightArrow, false);
        assert!(!w.controller.lock().unwrap().rig().moving(), "{name}");
        settle(&w);
        assert_eq!(position(&w), LOW_NM, "{name}");
        act(&w, close);
    }
}

#[test]
fn capture_motion_keys_jog_start_nothing_while_a_move_runs() {
    let config = TempDir::new().unwrap();
    let w = jog_window(config.path(), true, "command_latency_ms = 300");
    tap(&w, Key::RightArrow, false);
    assert!(bar(&w).moving);
    tap(&w, Key::RightArrow, false);
    tap(&w, Key::RightArrow, true);
    settle(&w);
    assert_eq!(position(&w), LOW_NM + STEP_NM);
}

#[test]
fn capture_motion_keys_jog_nothing_without_a_connected_rig() {
    let config = TempDir::new().unwrap();
    save_simulator(config.path(), "sim", "");
    let w = window(config.path());
    w.controller
        .lock()
        .unwrap()
        .select_rig_profile("sim")
        .unwrap();
    w.pump();
    let events = common::record_events(&mut w.controller.lock().unwrap());
    tap(&w, Key::RightArrow, false);
    let events = events.lock().unwrap();
    assert!(
        events.iter().any(|e| matches!(
            e,
            ShellEvent::Input(ActionEvent::Fired {
                action: Action::JogForward,
                ..
            })
        )),
        "the key reaches the controller: {events:?}"
    );
    assert!(
        !events.contains(&ShellEvent::LiveStackChanged),
        "no move is requested: {events:?}"
    );
    assert!(!w.controller.lock().unwrap().rig().busy());
}

/// Starts a go-to across 90 mm, which is still running when this returns.
fn long_go_to(w: &Headless) {
    start_go_to(w, "80");
    run_a_while(w);
}

/// Presses the stop key during a [`long_go_to`] and checks that the rail stops
/// on the way.
fn stop_key_stops(w: &Headless, case: &str) {
    tap(w, Key::F8, false);
    stops_on_the_way(w, case);
}

/// Checks that the stop sent during a [`long_go_to`] ends the move on the way.
fn stops_on_the_way(w: &Headless, case: &str) {
    assert_eq!(words(&bar(w).motion), "Stopping\u{2026}", "{case}");
    settle(w);
    let stopped = position(w);
    assert!(
        LOW_NM < stopped && stopped < 80_000_000,
        "{case}: {stopped}"
    );
}

/// Covers a [`long_go_to`] with `open`, stops the rail with the overlay left in
/// place and closes it with Esc.
fn stop_key_stops_under(open: impl FnOnce(&Headless), is_open: fn(&Headless) -> bool) {
    let config = TempDir::new().unwrap();
    let w = jog_window(config.path(), true, "");
    long_go_to(&w);
    open(&w);
    assert!(is_open(&w), "opened");
    stop_key_stops(&w, "under the overlay");
    assert!(is_open(&w), "stays open");
    tap(&w, Key::Escape, false);
    assert!(!is_open(&w), "Esc closes");
}

#[test]
fn capture_motion_keys_escape_only_closes_while_the_rail_moves() {
    type Overlay = (&'static str, fn(&Headless), fn(&Headless) -> bool);
    let overlays: [Overlay; 3] = [
        ("calculator", open_calculator, |w| {
            w.app.global::<Shell>().get_calculator_open()
        }),
        ("settings", open_settings, |w| {
            w.app.global::<Shell>().get_settings_open()
        }),
        ("rig settings", open_rig_settings, |w| {
            w.app.global::<Shell>().get_rig_editor().open
        }),
    ];
    for (case, open, is_open) in overlays {
        let config = TempDir::new().unwrap();
        let w = jog_window(config.path(), true, "");
        long_go_to(&w);
        open(&w);
        assert!(is_open(&w), "{case}");
        let motion = bar(&w).motion;

        tap(&w, Key::Escape, false);
        assert!(!is_open(&w), "{case}: Esc closes");
        assert!(w.controller.lock().unwrap().rig().moving(), "{case}");
        assert_eq!(bar(&w).motion, motion, "{case}");

        stop_key_stops(&w, case);
    }
}

fn open_rig_settings(w: &Headless) {
    act_open(w, |c| c.open_rig_settings());
    common::settle_slide();
}

fn open_calculator(w: &Headless) {
    act_open(w, |c| {
        c.toggle_calculator();
    });
    common::settle_slide();
}

fn open_settings(w: &Headless) {
    w.app.global::<Shell>().invoke_settings_open_requested();
    w.pump();
}

#[test]
fn capture_motion_keys_stop_key_stops_under_rig_settings() {
    stop_key_stops_under(open_rig_settings, |w| {
        w.app.global::<Shell>().get_rig_editor().open
    });
}

#[test]
fn capture_motion_keys_stop_key_stops_from_a_rig_settings_field() {
    stop_key_stops_under(
        |w| {
            open_rig_settings(w);
            click_field(w, "FFRigOverlay", 0);
        },
        |w| w.app.global::<Shell>().get_rig_editor().open,
    );
}

#[test]
fn capture_motion_keys_stop_key_stops_under_the_calculator() {
    stop_key_stops_under(
        |w| {
            open_calculator(w);
            click_field(w, "FFCalculatorOverlay", 0);
        },
        |w| w.app.global::<Shell>().get_calculator_open(),
    );
}

#[test]
fn capture_motion_keys_stop_key_stops_under_settings() {
    stop_key_stops_under(open_settings, |w| {
        w.app.global::<Shell>().get_settings_open()
    });
}

#[test]
fn capture_motion_keys_stop_key_stops_from_a_settings_field() {
    stop_key_stops_under(
        |w| {
            open_settings(w);
            w.app
                .global::<Shell>()
                .invoke_settings_section_selected("performance".into());
            w.pump();
            click_field(w, "FFSettingsModal", 0);
        },
        |w| w.app.global::<Shell>().get_settings_open(),
    );
}

#[test]
fn capture_motion_keys_stop_key_stops_from_a_live_stack_field() {
    for (n, case) in ["Start", "End", "Step", "timing"].into_iter().enumerate() {
        let config = TempDir::new().unwrap();
        let w = jog_window(config.path(), true, "");
        long_go_to(&w);
        click_field(&w, "FFLiveSettingsPanel", n);
        stop_key_stops(&w, case);
    }
}

#[test]
fn capture_motion_keys_stop_key_stops_after_the_move_warning() {
    let config = TempDir::new().unwrap();
    let w = jog_window(config.path(), false, "");
    range(&w, RangeField::End, "80");
    choose_mode(&w, "Go to");
    click_field(&w, "FFLiveSettingsPanel", 2);
    press_in(&w, "FFJogBar", "End");
    w.pump();
    assert!(warned(&w));
    w.press("Move");
    w.pump();
    run_a_while(&w);
    stop_key_stops(&w, "after the dialog");
    assert!(!warned(&w), "stopping asks nothing");
}

/// A change that takes the focused field off screen while the rail moves.
struct Transition {
    name: &'static str,
    /// Makes the change; gets the window's configuration folder.
    leave: fn(&Headless, &Path),
    /// Whether a key still reaches a handler through Slint afterwards.
    slint_delivers: bool,
}

fn transitions() -> [Transition; 5] {
    [
        Transition {
            name: "Rig settings closed",
            leave: |w, _| {
                open_rig_settings(w);
                click_field(w, "FFRigOverlay", 0);
                act_open(w, |c| c.close_rig_settings());
                common::settle_slide();
            },
            slint_delivers: true,
        },
        Transition {
            name: "another tab",
            leave: |w, _| {
                click_field(w, "FFLiveSettingsPanel", 0);
                act_open(w, |c| {
                    c.select_plus();
                });
                common::settle_slide();
            },
            slint_delivers: true,
        },
        Transition {
            name: "Rig settings row removed",
            leave: remove_the_focused_rig_row,
            slint_delivers: false,
        },
        Transition {
            name: "calculator optics changed",
            leave: change_the_optics_under_the_focused_field,
            slint_delivers: false,
        },
        Transition {
            name: "project tab to project tab",
            leave: switch_project_tabs,
            slint_delivers: true,
        },
    ]
}

fn remove_the_focused_rig_row(w: &Headless, _: &Path) {
    // A new profile's editor takes rows once its rail kind is chosen.
    act_open(w, |c| c.open_new_rig_profile());
    common::settle_slide();
    act_open(w, |c| {
        c.edit_rig_settings(|e| e.choose_kind(Column::Rail, Some("simulator")))
    });
    let before = fields(w, "FFRigOverlay").len();
    act_open(w, |c| c.edit_rig_settings(|e| e.add_row(Column::Rail)));
    // The new row's key field is the lowest, leftmost one of the Rail column.
    let key = fields(w, "FFRigOverlay")
        .iter()
        .enumerate()
        .max_by(|(_, a), (_, b)| {
            let (a, b) = (a.absolute_position(), b.absolute_position());
            a.y.total_cmp(&b.y).then(b.x.total_cmp(&a.x))
        })
        .map(|(n, _)| n)
        .expect("the editor has fields");
    focus_field(w, "FFRigOverlay", key);
    let rows = |w: &Headless| {
        w.app
            .global::<Shell>()
            .get_rig_editor()
            .columns
            .row_data(0)
            .unwrap()
            .rows
    };
    let added = rows(w).row_data(0).expect("the row is added");
    assert_eq!(added.key, "7", "the added row holds focus");
    w.app
        .global::<Shell>()
        .invoke_rig_row_removed("backend".into(), 0);
    w.pump();
    assert_eq!(rows(w).row_count(), 0);
    assert_eq!(fields(w, "FFRigOverlay").len(), before);
}

fn change_the_optics_under_the_focused_field(w: &Headless, _: &Path) {
    open_calculator(w);
    // The lens magnification, which the objective has no field for.
    focus_field(w, "FFCalculatorOverlay", 1);
    let before = fields(w, "FFCalculatorOverlay").len();
    let ids = w.controller.lock().unwrap().calculator_view().optics_ids;
    w.app
        .global::<Shell>()
        .invoke_calculator_optics_chosen(ids[1].as_str().into());
    w.pump();
    common::settle_slide();
    assert!(w.controller.lock().unwrap().calculator_view().objective);
    assert_eq!(fields(w, "FFCalculatorOverlay").len(), before - 1);
}

fn switch_project_tabs(w: &Headless, config: &Path) {
    // Unique per window, so that tests running side by side share no folder.
    let tag = config.file_name().expect("a temporary folder has a name");
    let tag = tag.to_string_lossy();
    {
        let mut c = w.controller.lock().unwrap();
        c.set_scratch_root_for_test(common::tree(&format!("{tag}_scratch")));
        for name in ["first", "second"] {
            common::open_mantis64_tab(&mut c, &format!("{tag}_{name}"), 2);
        }
        c.select_project(0);
    }
    w.pump();
    common::settle_slide();
    // A project tab's settings are sliders; a press gives one keyboard focus.
    w.app.global::<Shell>().set_dock_tab("settings".into());
    w.pump();
    let first = |id: &str| {
        let found = ElementQuery::from_root(&w.app).match_id(id).find_first();
        found.expect("the settings panel holds a slider")
    };
    let value = || first("FFSlider::readout").accessible_label();
    w.click(&first("FFSlider::drag-area"));
    w.pump();
    let before = value();
    tap(w, Key::RightArrow, false);
    assert_ne!(value(), before, "the slider holds focus");
    w.app.global::<Shell>().invoke_tab_selected(1);
    w.pump();
    common::settle_slide();
    assert_eq!(w.controller.lock().unwrap().active_project(), Some(1));
}

/// Offers one winit key event to the window-level stop check.
fn window_key(
    w: &Headless,
    key: WinitKey,
    pressed: bool,
    synthetic: bool,
    mods: ModifiersState,
) -> bool {
    let mut c = w.controller.lock().unwrap();
    window_stop_key(&mut c, pressed, false, synthetic, &key, None, mods)
}

fn window_press(w: &Headless, key: WinitKey, mods: ModifiersState) -> bool {
    window_key(w, key, true, false, mods)
}

#[test]
fn capture_motion_window_stop_ends_a_move_after_every_transition() {
    for t in transitions() {
        let config = TempDir::new().unwrap();
        let w = jog_window(config.path(), true, "");
        long_go_to(&w);
        (t.leave)(&w, config.path());
        assert!(window_f8(&w, false), "{}", t.name);
        stops_on_the_way(&w, t.name);
    }
}

/// Whether the stop key still reaches the rail through Slint's own key
/// dispatch after each change. A change of outcome means the toolkit's focus
/// handling changed.
#[test]
fn capture_motion_window_stop_probe_slint_path() {
    let stops = |case: &str, leave: fn(&Headless, &Path), press: fn(&Headless)| {
        let config = TempDir::new().unwrap();
        let w = jog_window(config.path(), true, "");
        long_go_to(&w);
        leave(&w, config.path());
        press(&w);
        let stopped = words(&bar(&w).motion) == "Stopping\u{2026}";
        if !stopped {
            assert!(window_f8(&w, false), "{case}: the window-level check stops");
        }
        stops_on_the_way(&w, case);
        stopped
    };
    for t in transitions() {
        let stopped = stops(t.name, t.leave, |w| tap(w, Key::F8, false));
        assert_eq!(stopped, t.slint_delivers, "{}", t.name);
    }
    // The detached comparison window forwards its keys to the canvas key
    // callback, which the window's stop capture does not see.
    let forwarded = |w: &Headless| {
        w.app
            .invoke_canvas_key_pressed("\u{f70b}".into(), false, false, false);
        w.pump();
    };
    assert!(!stops("comparison window", |_, _| {}, forwarded));
}

#[test]
fn capture_motion_window_stop_answers_a_rebound_key_and_extra_modifiers() {
    // The modifier Slint reports as Control.
    let control = if cfg!(target_vendor = "apple") {
        ModifiersState::SUPER
    } else {
        ModifiersState::CONTROL
    };
    // `p` and `ctrl+k` are free on the Live stack tab.
    let letter = |c: &str| WinitKey::Character(c.into());
    let f8 = || WinitKey::Named(NamedKey::F8);
    let none = ModifiersState::empty();
    for (binding, key, mods) in [
        ("f8", f8(), control),
        ("p", letter("p"), none),
        ("ctrl+k", letter("k"), control),
    ] {
        let config = TempDir::new().unwrap();
        let w = jog_window(config.path(), true, "");
        if binding != "f8" {
            let input = TempDir::new().unwrap();
            let rows = format!(
                "[input]\n[[input.bindings]]\ntrigger = \"f8\"\n\
                 [[input.bindings]]\ntrigger = \"{binding}\"\nstacking = \"stop-motion\"\n"
            );
            std::fs::write(input.path().join("settings.toml"), rows).unwrap();
            let loaded = focusforge_gui::input_config::load(input.path());
            assert!(loaded.problems.is_empty(), "{:?}", loaded.problems);
            w.controller
                .lock()
                .unwrap()
                .install_input_table(loaded.table);
        }
        long_go_to(&w);
        if binding != "f8" {
            assert!(!window_f8(&w, false), "{binding}: f8 is unbound");
        }
        if binding == "ctrl+k" {
            assert!(
                !window_press(&w, letter("k"), none),
                "{binding} needs Control"
            );
        }
        assert!(window_press(&w, key, mods), "{binding}");
        stops_on_the_way(&w, binding);
    }
}

#[test]
fn capture_motion_window_stop_passes_every_other_event_on() {
    let config = TempDir::new().unwrap();
    let w = jog_window(config.path(), true, "");

    open_calculator(&w);
    assert!(!window_f8(&w, false), "nothing moves");
    assert!(w.app.global::<Shell>().get_calculator_open());
    assert!(!w.controller.lock().unwrap().rig().busy(), "no stop sent");
    tap(&w, Key::Escape, false);
    assert!(
        !w.app.global::<Shell>().get_calculator_open(),
        "Slint still closes it"
    );

    long_go_to(&w);
    let motion = bar(&w).motion;
    let f8 = || WinitKey::Named(NamedKey::F8);
    let escape = WinitKey::Named(NamedKey::Escape);
    let left = WinitKey::Named(NamedKey::ArrowLeft);
    let silent = WinitKey::Named(NamedKey::F5);
    for (case, key, pressed, synthetic) in [
        ("another key", left, true, false),
        ("a key without text", silent, true, false),
        ("Esc", escape, true, false),
        ("a release", f8(), false, false),
        ("a synthetic press", f8(), true, true),
    ] {
        let none = ModifiersState::empty();
        assert!(!window_key(&w, key, pressed, synthetic, none), "{case}");
        assert!(w.controller.lock().unwrap().rig().moving(), "{case}");
        assert_eq!(bar(&w).motion, motion, "{case}");
    }
    assert!(window_f8(&w, false), "the same press, real, stops");
    stops_on_the_way(&w, "after the others");
}

#[test]
fn capture_motion_window_stop_passes_on_without_a_connected_rig() {
    let config = TempDir::new().unwrap();
    save_simulator(config.path(), "sim", "");
    let w = window(config.path());
    w.controller
        .lock()
        .unwrap()
        .select_rig_profile("sim")
        .unwrap();
    w.pump();
    assert!(!window_f8(&w, false));
    let right = WinitKey::Named(NamedKey::ArrowRight);
    assert!(!window_press(&w, right, ModifiersState::empty()));
    assert!(!w.controller.lock().unwrap().rig().busy());
}

/// Clicks the `n`th text field of the `component` on screen, which moves
/// keyboard focus into it.
fn click_field(w: &Headless, component: &'static str, n: usize) {
    // The Live stack fields are on the dock's Settings tab.
    if component == "FFLiveSettingsPanel" {
        w.app.global::<Shell>().set_dock_tab("settings".into());
        w.pump();
    }
    let field = fields(w, component)
        .into_iter()
        .nth(n)
        .unwrap_or_else(|| panic!("{component} holds field {n}"));
    w.click(&field);
    w.pump();
}

/// The text fields of the `component` on screen.
fn fields(w: &Headless, component: &'static str) -> Vec<ElementHandle> {
    ElementQuery::from_root(&w.app)
        .match_descendants()
        .match_predicate(move |e| e.type_name().as_deref() == Some(component))
        .find_first()
        .unwrap_or_else(|| panic!("{component} is on screen"))
        .query_descendants()
        .match_accessible_role(AccessibleRole::TextInput)
        .find_all()
        .into_iter()
        .filter(|f| f.size().width > 0.0)
        .collect()
}

/// [`click_field`], then types a `7` to show that the field holds focus.
fn focus_field(w: &Headless, component: &'static str, n: usize) {
    click_field(w, component, n);
    for event in [
        WindowEvent::KeyPressed { text: "7".into() },
        WindowEvent::KeyReleased { text: "7".into() },
    ] {
        w.app.window().dispatch_event(event);
    }
    w.pump();
    let typed = fields(w, component)[n].accessible_value();
    assert!(
        typed.as_deref().is_some_and(|text| text.contains('7')),
        "{component} field {n} holds focus: {typed:?}"
    );
}

#[test]
fn capture_motion_keys_stop_key_stops_a_move_with_any_modifier_held() {
    let config = TempDir::new().unwrap();
    let w = jog_window(config.path(), true, "command_latency_ms = 500");
    let none = Modifiers::NONE;
    for mods in [
        Modifiers {
            shift: true,
            ..none
        },
        Modifiers { ctrl: true, ..none },
        Modifiers { alt: true, ..none },
        Modifiers {
            space: true,
            ..none
        },
    ] {
        {
            let mut c = w.controller.lock().unwrap();
            c.jog(1);
            assert!(c.rig().moving(), "{mods:?}");
            assert!(c.stop_key("\u{f70b}", mods, false), "{mods:?}");
            assert_eq!(
                words(&c.jog_bar_view().motion),
                "Stopping\u{2026}",
                "{mods:?}"
            );
        }
        settle(&w);
    }
}

#[test]
fn capture_motion_keys_escape_with_a_modifier_and_nothing_moving_only_closes_overlays() {
    let config = TempDir::new().unwrap();
    let w = jog_window(config.path(), true, "");
    let shift = Modifiers {
        shift: true,
        ..Modifiers::NONE
    };
    let mut c = w.controller.lock().unwrap();
    c.toggle_calculator();
    assert!(
        !c.stop_key("\u{f70b}", shift, false),
        "nothing moves, so the stop key passes on"
    );
    assert_eq!(c.chrome_key("\u{1b}", shift), ChromeKey::Consumed);
    assert!(!c.calculator_open());
    assert_eq!(c.chrome_key("\u{1b}", shift), ChromeKey::None);
    assert!(!c.rig().busy(), "no stop was sent");
}

/// A connected simulated rig replaying the 512 px frames, whose focus a sweep
/// can find, over 1.25 to 4.5 mm, with no settle wait and the Settings tab
/// shown.
fn sweep_window(config: &Path, extra: &str) -> Headless {
    save_sweeper(config, extra);
    let w = connected_window(config);
    ready_to_sweep(&w);
    w
}

/// Writes the profile `sim` of a [`sweep_window`].
fn save_sweeper(config: &Path, extra: &str) {
    let frames = common::workspace_root().join("fixtures/mantis-512/frames");
    let settings = format!(
        "frames = {:?}\nframes_span_mm = [1.25, 4.5]\n{extra}",
        frames.display().to_string()
    );
    save_profile(config, "sim", "simulator", &settings, None);
}

/// Drops the settle wait and shows the Settings tab.
fn ready_to_sweep(w: &Headless) {
    w.controller
        .lock()
        .unwrap()
        .live_edit_timing("settle_s", "0");
    w.app.global::<Shell>().set_dock_tab("settings".into());
    w.pump();
}

/// Lets the window's animations run to their end.
fn animate(w: &Headless) {
    w.pump();
    // A query builds the new elements, which starts their fade-in.
    w.labels();
    mock_elapsed_time(Duration::from_secs(1));
    w.pump();
}

fn find_range(w: &Headless) -> FindRangeView {
    w.controller
        .lock()
        .unwrap()
        .live_settings_view()
        .expect("the Live stack tab")
        .find_range
}

/// The English words of a line a view may leave out.
fn words(line: &Option<Text>) -> String {
    line.as_ref().map_or_else(String::new, english)
}

fn open_find_range(w: &Headless) {
    w.press("Find range");
    animate(w);
    assert!(find_range(w).open);
}

/// Presses the search card's button `label` without waiting for the rig.
fn press_card(w: &Headless, label: &str) {
    press_in(w, "FFInsetCard", label);
    w.pump();
}

fn sweeping(w: &Headless) -> bool {
    w.controller.lock().unwrap().rig().sweeping()
}

/// Fills the card with `from`, `to` and a 650 µm step.
fn card_fields(w: &Headless, from: &str, to: &str) {
    let mut c = w.controller.lock().unwrap();
    c.find_range_edit(RangeField::Start, from);
    c.find_range_edit(RangeField::End, to);
    c.find_range_edit(RangeField::Step, "650");
    drop(c);
    w.pump();
}

/// Presses Search and waits until a shot of the sweep is logged.
fn start_sweep(w: &Headless) {
    press_card(w, "Search");
    assert!(sweeping(w));
    wait_for(w, "the first shot", |c| {
        c.live_settings_view()
            .is_some_and(|v| !words(&v.find_range.swept).starts_with("Searching 0 "))
    });
    assert!(sweeping(w), "the sweep outlasts its first shot");
}

/// Waits for the stopped sweep: the card is idle again.
fn stopped(w: &Headless, case: &str) {
    settle(w);
    assert!(!sweeping(w), "{case}");
    let card = find_range(w);
    assert_eq!((card.state, card.swept), ("idle", None), "{case}");
    assert_eq!(status(w), RigStatus::Connected, "{case}");
}

#[test]
fn capture_motion_search_proposes_a_range_and_use_range_writes_it_and_closes_the_card() {
    let config = TempDir::new().unwrap();
    let w = sweep_window(config.path(), "");
    range(&w, RangeField::Start, "0");
    range(&w, RangeField::End, "6");
    range(&w, RangeField::Step, "650");
    open_find_range(&w);
    let card = w.app.global::<Shell>().get_live_settings().find_range;
    assert_eq!((card.from.text.as_str(), card.to.text.as_str()), ("0", "6"));
    assert_eq!(card.step.text, "");
    assert_eq!(button_enabled(&w, "Search"), Some(false));

    // The Step field, typed in the window.
    click_field(&w, "FFInsetCard", 2);
    for key in ["6", "5", "0"] {
        for event in [
            WindowEvent::KeyPressed { text: key.into() },
            WindowEvent::KeyReleased { text: key.into() },
        ] {
            w.app.window().dispatch_event(event);
        }
        w.pump();
    }
    assert_eq!(find_range(&w).step.text, "650");
    assert_eq!(button_enabled(&w, "Search"), Some(true));

    card_fields(&w, "0.6", "5.15");
    press_card(&w, "Search");
    settle(&w);
    animate(&w);
    let found = find_range(&w);
    assert_eq!(found.state, "proposed", "{found:?}");
    let (swept, subject) = (words(&found.swept), words(&found.subject));
    assert_eq!(swept, "Searching 8 of 8");
    assert!(subject.starts_with("subject in "), "{found:?}");
    for text in [&swept, &subject, &found.proposal] {
        assert!(w.shows(text), "{text}: {:?}", w.labels());
    }
    assert!(w.shows("Proposed range"));
    let (from, to) = proposal_ends(&found.proposal);
    assert!(from < to, "{found:?}");

    press_card(&w, "Use range");
    animate(&w);
    let settings = w.app.global::<Shell>().get_live_settings();
    assert_eq!(settings.start.text, format!("{from:.3}").as_str());
    assert_eq!(settings.end.text, format!("{to:.3}").as_str());
    assert!(!find_range(&w).open);
    assert!(!w.shows("Proposed range"), "the card is closed");

    // A second sweep, from high to low, has a folder of its own, and its range
    // keeps the sweep's direction.
    open_find_range(&w);
    assert_eq!(find_range(&w).step.text, "650", "the fields are kept");
    card_fields(&w, "5.15", "0.6");
    press_card(&w, "Search");
    settle(&w);
    let reversed = find_range(&w);
    assert_eq!(reversed.state, "proposed", "{reversed:?}");
    press_card(&w, "Use range");
    let (from, to) = proposal_ends(&reversed.proposal);
    assert!(from > to, "{reversed:?}");
    let settings = w.app.global::<Shell>().get_live_settings();
    assert_eq!(settings.start.text, format!("{from:.3}").as_str());
    assert_eq!(settings.end.text, format!("{to:.3}").as_str());
}

/// The two ends of a `<a> → <b> mm` proposal in millimetres.
fn proposal_ends(proposal: &str) -> (f64, f64) {
    let (from, to) = proposal
        .strip_suffix(" mm")
        .and_then(|ends| ends.split_once(" \u{2192} "))
        .unwrap_or_else(|| panic!("a proposed range: {proposal:?}"));
    (from.parse().unwrap(), to.parse().unwrap())
}

#[test]
fn capture_motion_search_ends_at_stop_the_cross_and_the_stop_key_and_holds_the_rail() {
    let config = TempDir::new().unwrap();
    let w = sweep_window(config.path(), "command_latency_ms = 300");
    range(&w, RangeField::Start, "0.6");
    range(&w, RangeField::End, "5.15");
    range(&w, RangeField::Step, "650");
    open_find_range(&w);
    card_fields(&w, "0.6", "5.15");

    start_sweep(&w);
    let card = find_range(&w);
    assert_eq!(card.state, "running");
    let swept = words(&card.swept);
    assert!(w.shows(&swept) && swept.ends_with(" of 8"));
    let done: i64 = swept.split(' ').nth(1).unwrap().parse().unwrap();
    let swept_to = format!("{:.3} mm", 0.6 + 0.65 * (done - 1) as f64);
    assert_eq!(
        w.app.global::<Shell>().get_live_info().position,
        swept_to.as_str()
    );
    assert_eq!(reason(&w), "Wait for Find range to finish");
    let shown = w.app.global::<Shell>().get_jog_bar();
    assert!(shown.sweeping && !shown.idle && !shown.moving);
    // No jog, go-to or second sweep starts.
    tap(&w, Key::RightArrow, false);
    {
        let mut c = w.controller.lock().unwrap();
        c.jog(1);
        c.search();
        assert!(!c.rig().moving() && !c.move_warning_open());
    }
    w.pump();
    for label in ["Back", "Forward", "Start", "End"] {
        assert_eq!(bar_button(&w, label), Some(false), "{label}");
    }
    assert_eq!(bar_button(&w, "Stop"), Some(true));

    // Esc leaves the sweep running; the stop key ends it with nothing focused.
    let escape = WinitKey::Named(NamedKey::Escape);
    assert!(!window_press(&w, escape, ModifiersState::empty()));
    tap(&w, Key::Escape, false);
    assert!(sweeping(&w));
    assert!(window_f8(&w, false));
    stopped(&w, "window stop key");
    assert!(find_range(&w).open);

    start_sweep(&w);
    tap(&w, Key::F8, false);
    stopped(&w, "stop key in the window");
    start_sweep(&w);
    press_card(&w, "Stop");
    stopped(&w, "the card's Stop");
    start_sweep(&w);
    press_in(&w, "FFJogBar", "Stop");
    stopped(&w, "the bar's Stop");
    start_sweep(&w);
    press_card(&w, "Close Find range");
    animate(&w);
    stopped(&w, "the card's cross");
    assert!(!find_range(&w).open);
    assert_eq!(button_enabled(&w, "Find range"), Some(true));
}

/// Whether the jog bar's button `label` is enabled.
fn bar_button(w: &Headless, label: &str) -> Option<bool> {
    ElementQuery::from_root(&w.app)
        .match_descendants()
        .match_predicate(|e| e.type_name().as_deref() == Some("FFJogBar"))
        .find_first()
        .expect("the bar is on screen")
        .query_descendants()
        .match_accessible_label(label)
        .find_first()
        .unwrap_or_else(|| panic!("the bar holds {label}"))
        .accessible_enabled()
}

#[test]
fn capture_motion_search_waits_on_the_move_warning_without_travel_limits() {
    let config = TempDir::new().unwrap();
    let w = sweep_window(config.path(), "report_travel = false");
    let start = position(&w);
    open_find_range(&w);
    card_fields(&w, "0.6", "5.15");
    press_card(&w, "Search");
    assert!(w.shows("This rail does not know its ends"));
    assert!(!sweeping(&w) && !w.controller.lock().unwrap().rig().busy());
    w.press("Cancel");
    settle(&w);
    assert_eq!(position(&w), start, "nothing moved");
    assert_eq!(find_range(&w).state, "idle");

    press_card(&w, "Search");
    assert!(!sweeping(&w));
    w.press("Move");
    w.pump();
    assert!(sweeping(&w));
    settle(&w);
    assert_eq!(words(&find_range(&w).swept), "Searching 8 of 8");
}

#[test]
fn capture_motion_search_shows_why_a_sweep_has_no_range_and_greys_without_frames() {
    let config = TempDir::new().unwrap();
    save_simulator(config.path(), "blind", "frame_source = false");
    save_simulator(config.path(), "lost", "fault = \"device-not-responding\"");
    let w = sweep_window(config.path(), "");
    open_find_range(&w);

    // Past the last frame every position sees the same one.
    card_fields(&w, "10", "13");
    press_card(&w, "Search");
    settle(&w);
    // The error row fades in.
    animate(&w);
    let none = "No subject found between From and To.";
    assert_eq!(
        (find_range(&w).state, find_range(&w).error),
        ("refused", Some(Text::new(TextKey::SweepNoSubject)))
    );
    assert!(w.shows(none), "{:?}", w.labels());
    assert_eq!(button_enabled(&w, "Use range"), None);

    // A sweep refused before it moves names its reason.
    card_fields(&w, "-20", "13");
    press_card(&w, "Search");
    settle(&w);
    let refused = find_range(&w);
    assert_eq!(refused.state, "refused");
    assert!(words(&refused.error).contains("travel"), "{refused:?}");
    assert_eq!(status(&w), RigStatus::Connected);

    let select = |name: &str| {
        let mut c = w.controller.lock().unwrap();
        c.select_rig_profile(name).unwrap();
        drop(c);
        connect(&w);
    };
    select("blind");
    animate(&w);
    assert_eq!(button_enabled(&w, "Find range"), Some(false));
    assert!(!find_range(&w).open);
    let blind = "Find range needs a rig that sends frames.";
    assert!(w.shows(blind), "{:?}", w.labels());

    // A device lost mid-sweep closes the rig and keeps the card's error.
    select("lost");
    animate(&w);
    card_fields(&w, "0.6", "5.15");
    press_card(&w, "Search");
    settle(&w);
    assert!(matches!(
        status(&w),
        RigStatus::Failed {
            cause: FailureCause::Outcome(Outcome::DeviceNotResponding),
            ..
        }
    ));
    animate(&w);
    let card = find_range(&w);
    assert!(card.open && card.state == "refused", "{card:?}");
    assert!(w.shows(&words(&card.error)), "{:?}", w.labels());

    // The next connection starts without it.
    select("sim");
    let card = find_range(&w);
    assert_eq!(
        (card.state, card.error.as_ref()),
        ("idle", None),
        "{card:?}"
    );
}

#[test]
fn capture_motion_search_result_goes_with_the_rig_connection() {
    let config = TempDir::new().unwrap();
    save_simulator(config.path(), "other", "");
    let w = sweep_window(config.path(), "");
    range(&w, RangeField::Start, "0");
    range(&w, RangeField::End, "6");
    open_find_range(&w);
    w.controller.lock().unwrap().toggle_analytics();

    for end in ["Disconnect", "profile change"] {
        card_fields(&w, "0.6", "5.15");
        w.controller.lock().unwrap().search();
        settle(&w);
        assert_eq!(find_range(&w).state, "proposed", "{end}");
        assert!(matches!(analytics(&w), AnalyticsView::Capture(..)), "{end}");

        {
            let mut c = w.controller.lock().unwrap();
            if end == "Disconnect" {
                c.press_rig_action();
            } else {
                c.select_rig_profile("other").unwrap();
            }
        }
        settle(&w);
        assert_eq!(analytics(&w), AnalyticsView::NoSweep, "{end}");
        connect(&w);
        let card = find_range(&w);
        assert_eq!(
            (card.state, card.swept, card.proposal.as_str()),
            ("idle", None, ""),
            "{end}"
        );
        w.controller.lock().unwrap().use_range();
        w.pump();
        let settings = w.app.global::<Shell>().get_live_settings();
        assert_eq!(
            (settings.start.text.as_str(), settings.end.text.as_str()),
            ("0", "6"),
            "{end}"
        );
        w.controller
            .lock()
            .unwrap()
            .select_rig_profile("sim")
            .unwrap();
        connect(&w);
    }
}

#[test]
fn capture_motion_second_axis_section_follows_the_rig_and_multiplies_the_plan() {
    let config = TempDir::new().unwrap();
    save_simulator(config.path(), "turn", "turntable_degrees = [0, 360]");
    save_simulator(config.path(), "sim", "");
    let w = connected_window(config.path());
    w.app.global::<Shell>().set_dock_tab("settings".into());
    w.pump();
    range(&w, RangeField::Start, "-10");
    range(&w, RangeField::End, "-5");
    range(&w, RangeField::Step, "422.4");
    assert!(!w.shows("Turntable"));

    w.controller
        .lock()
        .unwrap()
        .select_rig_profile("turn")
        .unwrap();
    connect(&w);
    w.pump();
    for text in ["Turntable", "Travel 0 to 360 degrees", "Stacks at", "13"] {
        assert!(w.shows(text), "{text}: {:?}", w.labels());
    }

    // Four positions typed in the window; a step of 0 is refused.
    click_field(&w, "FFLiveSettingsPanel", 5);
    for event in [
        WindowEvent::KeyPressed { text: "4".into() },
        WindowEvent::KeyReleased { text: "4".into() },
    ] {
        w.app.window().dispatch_event(event);
    }
    w.pump();
    assert!(w.shows("Step can't be 0 for several stacks"));
    let shown = w.app.global::<Shell>().get_live_settings().turntable;
    assert!(shown.step.invalid && !shown.count.invalid);
    assert_eq!(w.app.global::<Shell>().get_live_info().frames, "13");

    let edit = |id: &str, text: &str| {
        w.controller.lock().unwrap().live_edit_second_axis(id, text);
        w.pump();
    };
    edit("second_axis_step", "90");
    assert!(w.shows("0, 90, 180, 270"), "{:?}", w.labels());
    let info = w.app.global::<Shell>().get_live_info();
    assert_eq!(
        (info.frames.as_str(), info.duration.as_str()),
        ("4 \u{00D7} 13", "\u{2248} 52 s")
    );
    assert!(w.shows("4 \u{00D7} 13"));

    edit("second_axis_start", "40");
    edit("second_axis_step", "60");
    edit("second_axis_count", "7");
    let refusal = "400 degrees is outside the turntable's travel (0 to 360)";
    assert!(w.shows(refusal), "{:?}", w.labels());
    let shown = w.app.global::<Shell>().get_live_settings().turntable;
    assert!(shown.step.invalid && shown.count.invalid && !shown.start.invalid);
    assert!(w.shows("40 \u{2026} 400 degrees"), "{:?}", w.labels());
    assert_eq!(w.app.global::<Shell>().get_live_info().frames, "13");

    edit("second_axis_count", "3");
    assert_eq!(
        w.app.global::<Shell>().get_live_info().frames,
        "3 \u{00D7} 13"
    );
    w.controller.lock().unwrap().press_rig_action();
    settle(&w);
    assert!(!w.shows("Turntable"), "{:?}", w.labels());
    assert_eq!(w.app.global::<Shell>().get_live_info().frames, "13");
}

/// Pushes the Analytics overlay, which the window's event loop does otherwise.
fn analytics(w: &Headless) -> AnalyticsView {
    let c = w.controller.lock().unwrap();
    push_analytics(&w.app, &c);
    let view = c.analytics_view().clone();
    drop(c);
    animate(w);
    view
}

#[test]
fn capture_motion_analytics_shows_the_last_sweep_and_a_project_s_own_count() {
    let config = TempDir::new().unwrap();
    let w = sweep_window(config.path(), "");
    w.controller.lock().unwrap().toggle_analytics();
    assert_eq!(analytics(&w), AnalyticsView::NoSweep);
    for text in ["No sweep yet", "Run Find range to analyse it."] {
        assert!(w.shows(text), "{text}: {:?}", w.labels());
    }
    {
        let mut c = w.controller.lock().unwrap();
        c.close_analytics();
        c.open_find_range();
    }
    w.controller.lock().unwrap().toggle_analytics();
    card_fields(&w, "0.6", "5.15");
    // The overlay is open while the sweep ends.
    w.controller.lock().unwrap().search();
    settle(&w);
    let AnalyticsView::Capture(rows, proposal) = analytics(&w) else {
        panic!("the sweep's rows");
    };
    let mm: Vec<&str> = rows.iter().map(|row| row.mm_text.as_str()).collect();
    assert_eq!(
        mm,
        [
            "0.600 mm", "1.250 mm", "1.900 mm", "2.550 mm", "3.200 mm", "3.850 mm", "4.500 mm",
            "5.150 mm"
        ]
    );
    assert!(rows.iter().any(|row| row.tinted));
    assert!(rows.iter().all(|row| row.tinted == (row.count > 0)));
    let (from, to) = proposal_ends(&find_range(&w).proposal);
    let proposal = english(&proposal);
    assert_eq!(
        proposal,
        format!("Proposed range {from:.3} \u{2013} {to:.3} mm")
    );
    assert_eq!(w.app.global::<Shell>().get_analytics_state(), "capture");
    for text in [proposal.as_str(), "0.600 mm", "5.150 mm"] {
        assert!(w.shows(text), "{text}: {:?}", w.labels());
    }

    common::open_mantis64_tab(
        &mut w.controller.lock().unwrap(),
        "capture_motion_analytics",
        2,
    );
    match analytics(&w) {
        AnalyticsView::Counting(rows) | AnalyticsView::Rows(rows, _) => {
            assert_eq!(rows.len(), 2, "the project's own frames");
        }
        other => panic!("the project's count: {other:?}"),
    }
    assert!(!w.shows(&proposal));
    w.controller.lock().unwrap().take_live_stack();
    assert!(matches!(analytics(&w), AnalyticsView::Capture(..)));
}

/// The size of the jog bar's floating body.
fn bar_size(w: &Headless) -> (f32, f32) {
    let size = ElementQuery::from_root(&w.app)
        .match_descendants()
        .match_predicate(|e| e.type_name().as_deref() == Some("FFFloatingBar"))
        .find_first()
        .expect("the bar is on screen")
        .size();
    (size.width, size.height)
}

#[test]
fn capture_motion_info_stands_on_both_dock_tabs_and_the_bar_keeps_one_size() {
    let config = TempDir::new().unwrap();
    save_simulator(config.path(), "sim", "command_latency_ms = 300");
    let w = window(config.path());
    w.controller
        .lock()
        .unwrap()
        .select_rig_profile("sim")
        .unwrap();
    range(&w, RangeField::Start, "-10");
    range(&w, RangeField::End, "-5");
    range(&w, RangeField::Step, "422.4");
    let on_both_tabs = |texts: &[&str]| {
        for tab in ["images", "settings"] {
            w.app.global::<Shell>().set_dock_tab(tab.into());
            w.pump();
            for text in texts {
                assert!(w.shows(text), "{tab} {text}: {:?}", w.labels());
            }
        }
    };
    on_both_tabs(&["Position", "\u{2014} mm", "13", "\u{2248} 13 s", "5.000 mm"]);
    // Without a rig the Find range row is greyed with no line under it.
    assert_eq!(button_enabled(&w, "Find range"), Some(false));
    assert!(!w.shows("Find range needs a rig that sends frames."));
    let unconnected = bar_size(&w);

    connect(&w);
    on_both_tabs(&["\u{2212}10.000 mm", "Counted", "13", "5.000 mm"]);
    assert_eq!(bar_size(&w), unconnected, "connected");
    let shown_in_bar = ElementQuery::from_root(&w.app)
        .match_descendants()
        .match_predicate(|e| e.type_name().as_deref() == Some("FFJogBar"))
        .find_first()
        .expect("the bar is on screen")
        .query_descendants()
        .find_all()
        .into_iter()
        .filter_map(|e| e.accessible_label())
        .any(|label| label.ends_with(" mm") || label == "Counted");
    assert!(!shown_in_bar, "the bar holds no position");
    let step = w
        .app
        .global::<Shell>()
        .get_live_settings()
        .summary
        .row_data(1)
        .unwrap();
    assert_eq!(
        format!("{}{}", step.value, step.tail),
        "422.4 \u{00B5}m",
        "Next run names no frame count"
    );

    w.controller.lock().unwrap().jog(1);
    w.pump();
    assert!(bar(&w).moving);
    assert_eq!(bar_size(&w), unconnected, "moving");
    settle(&w);
    w.controller.lock().unwrap().open_find_range();
    card_fields(&w, "0.6", "5.15");
    w.controller.lock().unwrap().search();
    w.pump();
    assert!(sweeping(&w));
    assert_eq!(bar_size(&w), unconnected, "sweeping");
    press_in(&w, "FFJogBar", "Stop");
    settle(&w);

    range(&w, RangeField::Start, "");
    on_both_tabs(&["Planned run", "Start is empty"]);
    range(&w, RangeField::Start, "-11");
    on_both_tabs(&["Planned run", "Outside the travel", "6.000 mm"]);
    assert!(!w.shows("Duration"));
}

#[test]
fn capture_motion_settings_panel_scrolls_by_thumb_drag_and_track_press() {
    let config = TempDir::new().unwrap();
    save_simulator(config.path(), "sim", "turntable_degrees = [0, 360]");
    let w = connected_window(config.path());
    w.app.window().set_size(slint::PhysicalSize::new(1200, 600));
    w.app.global::<Shell>().set_dock_tab("settings".into());
    w.controller.lock().unwrap().open_find_range();
    animate(&w);
    let offset = || -w.app.global::<Shell>().get_live_settings_viewport_y();
    let track = ElementQuery::from_root(&w.app)
        .match_descendants()
        .match_predicate(|e| e.type_name().as_deref() == Some("FFLiveSettingsPanel"))
        .find_first()
        .expect("the panel is on screen")
        .query_descendants()
        .match_predicate(|e| e.type_name().as_deref() == Some("FFScrollbar"))
        .find_first()
        .expect("the panel holds its scrollbar");
    let (at, size) = (track.absolute_position(), track.size());
    assert_eq!(offset(), 0.0, "the panel opens at its top");
    let drag = |from: LogicalPosition, by: f32| {
        let to = LogicalPosition::new(from.x, from.y + by);
        for event in [
            WindowEvent::PointerMoved { position: from },
            WindowEvent::PointerPressed {
                position: from,
                button: PointerEventButton::Left,
            },
            WindowEvent::PointerMoved { position: to },
            WindowEvent::PointerReleased {
                position: to,
                button: PointerEventButton::Left,
            },
        ] {
            w.app.window().dispatch_event(event);
            w.pump();
        }
    };
    let x = at.x + size.width / 2.0;
    drag(LogicalPosition::new(x, at.y + 4.0), 30.0);
    let dragged = offset();
    assert!(dragged >= 30.0, "the content follows the thumb: {dragged}");
    drag(LogicalPosition::new(x, at.y + size.height - 4.0), 0.0);
    assert!(
        offset() > dragged,
        "a press on the bare track below the thumb jumps: {dragged} -> {}",
        offset()
    );
    for tab in ["images", "settings"] {
        w.app.global::<Shell>().set_dock_tab(tab.into());
        animate(&w);
    }
    assert_eq!(offset(), 0.0, "the tab opens at its top again");
}

#[test]
fn capture_motion_quit_teardown_closes_a_moving_rig() {
    let config = TempDir::new().unwrap();
    let w = jog_window(config.path(), true, "");
    long_go_to(&w);
    assert!(w.controller.lock().unwrap().rig().moving());
    act(&w, AppController::stop_background_work);
    let c = w.controller.lock().unwrap();
    assert_eq!(c.rig().status(), RigStatus::NotConnected);
    assert!(!c.rig().moving());
    assert!(!c.rig().busy());
}

// --- Closing the window while the rail moves --------------------------------

const RAIL_QUESTION: &str = "The rail is moving";
const CONFIRM_RAIL: &str = "Stop rail and quit";

/// Records the events from here on and asks the window to close, as its ×
/// does.
fn close_window(w: &Headless) -> Events {
    let events = common::record_events(&mut w.controller.lock().unwrap());
    act_open(w, AppController::window_close);
    events
}

fn asking(w: &Headless) -> bool {
    w.controller.lock().unwrap().rail_close_open()
}

fn moving(w: &Headless) -> bool {
    w.controller.lock().unwrap().rig().moving()
}

fn testing(w: &Headless) -> bool {
    let c = w.controller.lock().unwrap();
    c.rig().test().is_some_and(|t| t.running())
}

/// Whether the connection test reported a `return` step that passed, and
/// whether it reported one at all.
fn return_step(w: &Headless) -> (bool, bool) {
    let c = w.controller.lock().unwrap();
    let test = c.rig().test().expect("the connection test is open");
    let step = test.steps.iter().find(|s| s.name == "return");
    (
        step.is_some_and(|s| matches!(s.status, StepStatus::Passed(_))),
        step.is_some(),
    )
}

fn quit_title(w: &Headless) -> Option<String> {
    let c = w.controller.lock().unwrap();
    c.pending_quit_copy()
        .map(|copy| focusforge_gui::texts::english(&copy.title))
}

/// Starts a go-to to `end` millimetres without waiting for the rig.
fn start_go_to(w: &Headless, end: &str) {
    range(w, RangeField::End, end);
    choose_mode(w, "Go to");
    press_in(w, "FFJogBar", "End");
    w.pump();
    assert!(moving(w));
}

/// A tab over three `mantis-64` frames holding one unsaved fused checkpoint.
fn unsaved_controller(config: &Path, name: &str) -> AppController {
    let mut c = AppController::with_capture_config_dir(Some(config.to_path_buf()));
    common::open_mantis64_tab(&mut c, name, 3);
    c.set_scratch_root_for_test(common::tree(&format!("{name}_scratch")));
    assert!(c.start_fuse());
    common::settle_all(&mut c);
    assert_eq!(c.checkpoint_count(), Some(1));
    c
}

/// A window over `controller` on the Live stack tab with the rig of profile
/// `sim` connected.
fn connected_over(controller: AppController) -> Headless {
    let w = common::headless(controller);
    act(&w, |c| {
        c.take_live_stack();
        c.select_rig_profile("sim").unwrap();
    });
    connect(&w);
    w
}

#[test]
fn close_while_moving_asks() {
    let asked = |w: &Headless, events: &Events, case: &str| {
        assert!(asking(w), "{case}");
        for text in [
            RAIL_QUESTION,
            "Quitting stops the rail where it is.",
            CONFIRM_RAIL,
        ] {
            assert!(w.shows(text), "{case}: {text}");
        }
        assert_eq!(closes(events), 0, "{case}");
        poll(w);
    };

    let config = TempDir::new().unwrap();
    let w = jog_window(config.path(), true, "");
    long_go_to(&w);
    let events = close_window(&w);
    asked(&w, &events, "go-to");
    assert!(moving(&w));

    let config = TempDir::new().unwrap();
    let w = sweep_window(config.path(), "command_latency_ms = 300");
    open_find_range(&w);
    card_fields(&w, "0.6", "5.15");
    start_sweep(&w);
    let events = close_window(&w);
    asked(&w, &events, "sweep");
    assert!(sweeping(&w));

    let config = TempDir::new().unwrap();
    let w = jog_window(config.path(), true, "command_latency_ms = 1000");
    act_open(&w, AppController::test_rig);
    assert!(testing(&w));
    let events = close_window(&w);
    asked(&w, &events, "connection test");
    assert!(testing(&w));
}

#[test]
fn close_while_moving_answers() {
    let ask = || {
        let config = TempDir::new().unwrap();
        let w = jog_window(config.path(), true, "");
        long_go_to(&w);
        let events = close_window(&w);
        assert!(w.shows(RAIL_QUESTION));
        (config, w, events)
    };
    type Answer = fn(&Headless);
    let kept: [(&str, Answer); 3] = [
        ("Cancel", |w| w.press("Cancel")),
        ("\u{d7}", |w| w.press("Close dialog")),
        ("Esc", |w| tap(w, Key::Escape, false)),
    ];
    for (case, answer) in kept {
        let (_config, w, events) = ask();
        answer(&w);
        w.pump();
        assert!(!asking(&w) && !w.shows(RAIL_QUESTION), "{case}");
        assert_eq!(closes(&events), 0, "{case}");
        assert!(moving(&w), "{case}");
        assert_ne!(words(&bar(&w).motion), "Stopping\u{2026}", "{case}");
    }

    let (_config, w, events) = ask();
    w.press(CONFIRM_RAIL);
    assert!(!asking(&w) && !w.shows(RAIL_QUESTION));
    assert_eq!(closes(&events), 1);
    stops_on_the_way(&w, "confirm");
    act(&w, AppController::stop_background_work);
    assert_eq!(status(&w), RigStatus::NotConnected);
    assert_eq!(closes(&events), 1);
}

#[test]
fn close_while_idle_does_not_ask() {
    let closes_at_once = |w: &Headless, case: &str| {
        let events = close_window(w);
        assert!(!asking(w), "{case}");
        assert_eq!(closes(&events), 1, "{case}");
    };

    let config = TempDir::new().unwrap();
    closes_at_once(&jog_window(config.path(), true, ""), "idle");

    let config = TempDir::new().unwrap();
    let w = jog_window(config.path(), false, "");
    act_open(&w, |c| c.jog(1));
    assert!(warned(&w) && !moving(&w));
    closes_at_once(&w, "held behind the warning");

    let config = TempDir::new().unwrap();
    closes_at_once(&window(config.path()), "no rig");
}

#[test]
fn close_while_moving_holds_the_native_close() {
    let config = TempDir::new().unwrap();
    let w = jog_window(config.path(), true, "");
    w.app.show().unwrap();
    long_go_to(&w);
    let events = common::record_events(&mut w.controller.lock().unwrap());
    let close_natively = || {
        w.app.window().dispatch_event(WindowEvent::CloseRequested);
        w.pump();
    };
    let held = |case: &str| {
        assert!(w.app.window().is_visible(), "{case}");
        assert!(asking(&w) && w.shows(RAIL_QUESTION), "{case}");
        assert_eq!(closes(&events), 0, "{case}");
    };

    close_natively();
    held("first");
    close_natively();
    held("second native close");
    act_open(&w, AppController::window_close);
    held("second app close");
    w.press("Cancel");
    assert!(!asking(&w), "one question was open");
}

#[test]
fn close_while_moving_with_unsaved_work() {
    let config = TempDir::new().unwrap();
    save_simulator(config.path(), "sim", "");
    let w = connected_over(unsaved_controller(config.path(), "close_moving_unsaved"));
    let ask = || {
        long_go_to(&w);
        let events = close_window(&w);
        assert!(asking(&w));
        assert_eq!(quit_title(&w), None, "the rail question comes first");
        w.press(CONFIRM_RAIL);
        assert!(!asking(&w));
        assert_eq!(quit_title(&w).as_deref(), Some("Quit without saving?"));
        assert!(w.shows("Quit without saving?"));
        assert_eq!(closes(&events), 0);
        events
    };

    let events = ask();
    stops_on_the_way(&w, "at the click");
    w.press("Cancel");
    assert_eq!(quit_title(&w), None);
    assert_eq!(closes(&events), 0);
    assert_eq!(status(&w), RigStatus::Connected);
    assert!(!moving(&w));
    let rest = position(&w);
    tap(&w, Key::RightArrow, false);
    settle(&w);
    assert_eq!(position(&w), rest + STEP_NM);

    let events = ask();
    w.press("Quit without saving");
    assert_eq!(closes(&events), 1);
}

#[test]
fn close_while_moving_when_the_move_ends() {
    for (answer, closed) in [(CONFIRM_RAIL, 1), ("Cancel", 0)] {
        let config = TempDir::new().unwrap();
        let w = jog_window(config.path(), true, "");
        start_go_to(&w, "-9");
        let events = close_window(&w);
        settle(&w);
        assert!(!moving(&w));
        assert_eq!(position(&w), -9_000_000);
        assert!(asking(&w) && w.shows(RAIL_QUESTION), "{answer}");
        w.press(answer);
        assert!(!asking(&w), "{answer}");
        assert_eq!(closes(&events), closed, "{answer}");
    }
}

#[test]
fn close_while_moving_stop_key() {
    for (answer, closed) in [(CONFIRM_RAIL, 1), ("Cancel", 0)] {
        let config = TempDir::new().unwrap();
        let w = jog_window(config.path(), true, "");
        long_go_to(&w);
        let events = close_window(&w);
        assert!(window_f8(&w, false));
        w.pump();
        stops_on_the_way(&w, answer);
        assert!(asking(&w) && w.shows(RAIL_QUESTION), "{answer}");
        w.press(answer);
        assert!(!asking(&w), "{answer}");
        assert_eq!(closes(&events), closed, "{answer}");
    }
}

#[test]
fn close_while_moving_when_a_tab_save_settles() {
    let config = TempDir::new().unwrap();
    save_simulator(config.path(), "sim", "");
    let mut c = unsaved_controller(config.path(), "close_moving_save");
    common::enter_editor(&mut c);
    let target = common::tree("close_moving_save_target").join("saved.ffp");
    c.request_close(0);
    assert!(c.start_save_and_close(|_| Some(target.clone())));
    // A stroke painted during the write keeps the tab unsaved.
    common::stroke_at(&mut c, 20);
    let w = connected_over(c);
    long_go_to(&w);
    let events = close_window(&w);
    assert!(asking(&w));

    act_open(&w, |c| assert!(c.finish_saves()));
    assert!(asking(&w));
    assert!(
        w.controller.lock().unwrap().pending_close().is_none(),
        "no tab question opens under the rail question"
    );
    w.press(CONFIRM_RAIL);
    assert_eq!(quit_title(&w).as_deref(), Some("Quit without saving?"));
    assert_eq!(closes(&events), 0);
}

#[test]
fn close_while_moving_confirm_stops_at_once() {
    let confirm = |w: &Headless| {
        let events = close_window(w);
        assert!(asking(w));
        w.press(CONFIRM_RAIL);
        assert_eq!(quit_title(w).as_deref(), Some("Quit without saving?"));
        assert_eq!(closes(&events), 0);
    };

    let config = TempDir::new().unwrap();
    save_sweeper(config.path(), "command_latency_ms = 300");
    let w = connected_over(unsaved_controller(config.path(), "close_moving_sweep"));
    ready_to_sweep(&w);
    open_find_range(&w);
    card_fields(&w, "0.6", "5.15");
    start_sweep(&w);
    confirm(&w);
    stopped(&w, "sweep");
    let rest = position(&w);
    assert!(rest < 5_150_000, "short of the sweep's end: {rest}");
    w.press("Cancel");
    act(&w, |c| c.jog(1));
    assert_eq!(position(&w), rest + STEP_NM, "the rail stood still");

    let config = TempDir::new().unwrap();
    save_simulator(config.path(), "sim", "command_latency_ms = 1000");
    let w = connected_over(unsaved_controller(config.path(), "close_moving_test"));
    act_open(&w, AppController::test_rig);
    assert!(testing(&w));
    confirm(&w);
    settle(&w);
    assert!(!testing(&w));
    assert_eq!(return_step(&w), (false, false), "no return move");
    let rest = position(&w);
    assert!([LOW_NM, LOW_NM + 1_000_000].contains(&rest), "{rest}");
    w.press("Cancel");
    assert_eq!(status(&w), RigStatus::Connected);
    act_open(&w, AppController::close_rig_test);
    act(&w, AppController::test_rig);
    assert_eq!(return_step(&w), (true, true), "the next test runs through");
}

/// Holds Right down through three repeats.
fn hold_right(w: &Headless) {
    let text = || Key::RightArrow.into();
    for event in [
        WindowEvent::KeyPressed { text: text() },
        WindowEvent::KeyPressRepeated { text: text() },
        WindowEvent::KeyPressRepeated { text: text() },
        WindowEvent::KeyPressRepeated { text: text() },
        WindowEvent::KeyReleased { text: text() },
    ] {
        w.app.window().dispatch_event(event);
        w.pump();
    }
}

type Step = fn(&Headless);

/// A dialog's name, whether it is open, and how to raise and close it.
type Dialog = (&'static str, fn(&Headless) -> bool, Step, Step);

fn settings_dialog() -> Dialog {
    (
        "Settings",
        |w| w.app.global::<Shell>().get_settings_open(),
        open_settings,
        |w| tap(w, Key::Escape, false),
    )
}

fn profile_delete_dialog() -> Dialog {
    (
        "profile delete",
        |w| w.controller.lock().unwrap().rig_delete_asked(),
        |w| {
            open_rig_settings(w);
            act_open(w, AppController::ask_rig_profile_delete);
        },
        |w| {
            act_open(w, |c| {
                c.cancel_rig_profile_delete();
                c.close_rig_settings();
            });
        },
    )
}

/// Taps and holds a jog key under the dialog `case` and checks that the rail
/// stays.
fn jog_keys_move_nothing(w: &Headless, case: &str) {
    let rest = position(w);
    tap(w, Key::RightArrow, false);
    assert!(!moving(w), "{case}: tap");
    hold_right(w);
    assert!(!moving(w), "{case}: held");
    settle(w);
    assert_eq!(position(w), rest, "{case}");
}

#[test]
fn capture_motion_keys_jog_nothing_under_a_dialog() {
    let config = TempDir::new().unwrap();
    save_simulator(config.path(), "sim", "");
    let w = connected_over(unsaved_controller(config.path(), "jog_under_a_dialog"));
    for (case, press) in [
        ("tap", (|w| tap(w, Key::RightArrow, false)) as fn(&Headless)),
        ("held", hold_right),
    ] {
        let rest = position(&w);
        press(&w);
        assert!(moving(&w), "no dialog: {case}");
        settle(&w);
        assert_eq!(position(&w), rest + STEP_NM, "no dialog: {case}");
    }

    let dialogs: [Dialog; 5] = [
        settings_dialog(),
        (
            "rail question",
            asking,
            |w| {
                start_go_to(w, "-9");
                act_open(w, AppController::window_close);
                settle(w);
            },
            |w| act_open(w, AppController::rail_close_cancelled),
        ),
        profile_delete_dialog(),
        (
            "ended connection test",
            |w| w.controller.lock().unwrap().rig().test().is_some(),
            |w| act(w, AppController::test_rig),
            |w| act_open(w, AppController::close_rig_test),
        ),
        (
            "quit question",
            |w| quit_title(w).is_some(),
            |w| act_open(w, AppController::window_close),
            |w| act_open(w, AppController::cancel_quit),
        ),
    ];
    for (case, is_open, open, close) in dialogs {
        open(&w);
        assert!(is_open(&w), "{case} is open");
        jog_keys_move_nothing(&w, case);
        assert!(is_open(&w), "{case} stays open");
        close(&w);
        assert!(!is_open(&w), "{case} closes");
    }

    let config = TempDir::new().unwrap();
    let w = jog_window(config.path(), false, "");
    act_open(&w, |c| c.jog(1));
    assert!(warned(&w));
    jog_keys_move_nothing(&w, "move warning");
    assert!(warned(&w));
}

// --- The connection test card's close ---------------------------------------

const TEST_QUESTION: &str = "The connection test is running";

fn test_card_open(w: &Headless) -> bool {
    w.app.global::<Shell>().get_rig_test().open
}

fn test_question(w: &Headless) -> bool {
    w.controller.lock().unwrap().test_close_open()
}

/// The button `label` inside the component `type_name`.
fn button_in(w: &Headless, type_name: &'static str, label: &str) -> ElementHandle {
    ElementQuery::from_root(&w.app)
        .match_descendants()
        .match_predicate(move |e| e.type_name().as_deref() == Some(type_name))
        .find_first()
        .unwrap_or_else(|| panic!("{type_name} is on screen"))
        .query_descendants()
        .match_accessible_role(AccessibleRole::Button)
        .match_accessible_label(label)
        .find_first()
        .unwrap_or_else(|| panic!("{type_name} holds {label}"))
}

/// Starts a connection test, waits for its move and answers the card's close
/// with `Stop test`, ahead of the run's end. Returns where the rail started.
fn stop_after_the_move(w: &Headless) -> i64 {
    let start = position(w);
    act_open(w, AppController::test_rig);
    wait_for(w, "the test's move", |c| {
        c.rig()
            .test()
            .is_some_and(|t| t.steps.iter().any(|s| s.name == "move"))
    });
    press_in(w, "FFConnectionTest", "Close");
    w.press("Stop test");
    assert!(!test_card_open(w) && !test_question(w));
    assert!(testing(w), "the card closes ahead of the run's end");
    start
}

#[test]
fn test_card_close_asks_before_stopping() {
    let config = TempDir::new().unwrap();
    let w = jog_window(config.path(), true, "command_latency_ms = 1000");
    act_open(&w, AppController::test_rig);
    animate(&w);
    for label in ["Close dialog", "Close"] {
        let opacity = button_in(&w, "FFConnectionTest", label).computed_opacity();
        assert_eq!(opacity, 1.0, "{label} draws undimmed");
    }

    type Close = fn(&Headless);
    let closes: [(&str, Close); 3] = [
        ("\u{d7}", |w| {
            press_in(w, "FFConnectionTest", "Close dialog")
        }),
        ("Close", |w| press_in(w, "FFConnectionTest", "Close")),
        ("Esc", |w| tap(w, Key::Escape, false)),
    ];
    for (case, close) in closes {
        close(&w);
        for text in [
            TEST_QUESTION,
            "Closing stops the test and the rail where it is.",
            "Stop test",
        ] {
            assert!(w.shows(text), "{case}: {text}");
        }
        assert!(test_question(&w), "{case}");
        w.press("Cancel");
        assert!(!test_question(&w) && !w.shows(TEST_QUESTION), "{case}");
        assert!(testing(&w) && test_card_open(&w), "{case}");
    }

    // The test ends under the question.
    press_in(&w, "FFConnectionTest", "Close");
    settle(&w);
    assert!(!testing(&w));
    assert!(test_question(&w) && w.shows(TEST_QUESTION));
    w.press("Cancel");
    assert!(!test_question(&w) && test_card_open(&w), "Cancel");
    press_in(&w, "FFConnectionTest", "Close");
    assert!(!test_card_open(&w) && !test_question(&w), "an ended card");

    act_open(&w, AppController::test_rig);
    press_in(&w, "FFConnectionTest", "Close");
    settle(&w);
    w.press("Stop test");
    assert!(!test_card_open(&w) && !test_question(&w));
    assert_eq!(status(&w), RigStatus::Connected);

    let start = stop_after_the_move(&w);
    settle(&w);
    assert!(!test_card_open(&w));
    assert!(w.controller.lock().unwrap().rig().test().is_none());
    assert_eq!(status(&w), RigStatus::Connected);
    assert_eq!(position(&w), start + 1_000_000, "no return move");

    // A second press of Test connection ahead of the stopped run's end shows
    // that run again; the stop still holds.
    let start = stop_after_the_move(&w);
    act_open(&w, AppController::test_rig);
    assert!(test_card_open(&w), "the stopped run shows again");
    assert!(
        w.app
            .global::<Shell>()
            .get_rig_test()
            .steps
            .iter()
            .any(|s| s.state == "passed")
    );
    settle(&w);
    assert_eq!(return_step(&w), (false, false), "no return move");
    assert_eq!(position(&w), start + 1_000_000);
    assert_eq!(status(&w), RigStatus::Connected);
}

/// Tries every control that starts a move or a sweep during a connection test:
/// none queues one, and the bar and the search card draw locked, Stop usable,
/// with the bar's row reading `motion`.
fn rail_held(w: &Headless, motion: &str, case: &str) {
    type Press = fn(&Headless);
    let commands: [(&str, Press); 4] = [
        ("jog key", |w| tap(w, Key::RightArrow, false)),
        ("jog", |w| act_open(w, |c| c.jog(1))),
        ("Go to End", |w| {
            w.app.global::<Shell>().invoke_jog_end_pressed();
            w.pump();
        }),
        ("sweep", |w| act_open(w, AppController::search)),
    ];
    for (command, press) in commands {
        press(w);
        assert!(!moving(w) && !sweeping(w), "{case}: {command}");
    }
    let bar = bar(w);
    assert!(!bar.idle && bar.moving, "{case}: locked");
    assert_eq!(words(&bar.motion), motion, "{case}");
    for (label, enabled) in [
        ("Back", false),
        ("Forward", false),
        ("Start", false),
        ("End", false),
        ("Stop", true),
    ] {
        assert_eq!(bar_button(w, label), Some(enabled), "{case}: {label}");
    }
    assert!(!find_range(w).search_enabled, "{case}: Search");
    assert!(testing(w), "{case}: the run has not ended");
}

#[test]
fn nothing_moves_while_a_stopped_test_winds_down() {
    const STOPPING: &str = "Stopping\u{2026}";
    let config = TempDir::new().unwrap();
    save_sweeper(config.path(), "command_latency_ms = 1000");
    save_simulator(config.path(), "other", "");
    let w = connected_over(unsaved_controller(config.path(), "winding_down"));
    ready_to_sweep(&w);
    open_find_range(&w);
    card_fields(&w, "0.6", "5.15");
    range(&w, RangeField::End, "80");
    choose_mode(&w, "Go to");

    let start = stop_after_the_move(&w);
    rail_held(&w, STOPPING, "dismissed");
    let events = close_window(&w);
    assert!(asking(&w));
    w.press(CONFIRM_RAIL);
    assert_eq!(quit_title(&w).as_deref(), Some("Quit without saving?"));
    w.press("Cancel");
    assert_eq!(closes(&events), 0);
    rail_held(&w, STOPPING, "after Stop rail and quit");
    settle(&w);
    assert!(!testing(&w));
    assert_eq!(position(&w), start + 1_000_000, "only the test's move");
    assert!(bar(&w).idle && bar(&w).motion.is_none(), "the end unlocks");
    assert_eq!(bar_button(&w, "Stop"), Some(false));
    assert!(find_range(&w).search_enabled);

    // A run still on its card holds the rail too, and the stop key ends it.
    act_open(&w, AppController::test_rig);
    rail_held(&w, "", "shown");
    assert!(window_f8(&w, false), "the stop key stops a connection test");
    w.pump();
    assert_eq!(words(&bar(&w).motion), STOPPING);
    settle(&w);
    assert_eq!(return_step(&w), (false, false), "no return move");
    act_open(&w, AppController::close_rig_test);

    // A profile switch leaves the rail held: no connect is queued, and the
    // bar's Stop still reaches the test.
    act_open(&w, AppController::test_rig);
    act_open(&w, |c| c.select_rig_profile("other").unwrap());
    assert!(testing(&w), "the switch drops no running test");
    act_open(&w, AppController::connect_rig);
    assert_eq!(status(&w), RigStatus::NotConnected, "no connect queued");
    assert_eq!(button_enabled(&w, "Connect"), Some(false));
    assert!(bar(&w).moving);
    assert_eq!(bar_button(&w, "Stop"), Some(true));
    w.app.global::<Shell>().invoke_jog_stop_pressed();
    w.pump();
    assert_eq!(words(&bar(&w).motion), STOPPING);
    settle(&w);
    assert_eq!(return_step(&w), (false, false), "no return move");
    assert_eq!(status(&w), RigStatus::NotConnected);
    assert_eq!(button_enabled(&w, "Connect"), Some(true));
    connect(&w);

    // Without travel limits no move is held behind the warning either.
    let config = TempDir::new().unwrap();
    let w = jog_window(config.path(), false, "command_latency_ms = 1000");
    let start = stop_after_the_move(&w);
    act_open(&w, |c| c.jog(1));
    assert!(!warned(&w), "no move held");
    settle(&w);
    assert_eq!(position(&w), start + 1_000_000);
}

// --- Dialogs over the window -------------------------------------------------

/// The tab strip's element `id`.
fn strip(w: &Headless, id: &str) -> ElementHandle {
    ElementQuery::from_root(&w.app)
        .match_id(format!("FFTabStrip::{id}"))
        .find_first()
        .unwrap_or_else(|| panic!("the strip holds {id}"))
}

/// Presses the window's own close button.
fn press_window_close(w: &Headless) {
    w.click(&strip(w, "window-close"));
}

#[test]
fn quit_question_sits_above_the_test_dialog() {
    let config = TempDir::new().unwrap();
    save_simulator(config.path(), "sim", "");
    let w = connected_over(unsaved_controller(config.path(), "quit_over_test"));
    act(&w, AppController::test_rig);
    animate(&w);
    let ask = || {
        press_window_close(&w);
        animate(&w);
        assert!(w.shows("Quit without saving?"));
        assert!(test_card_open(&w), "the test dialog stays underneath");
    };

    ask();
    press_in(&w, "FFCloseGuard", "Cancel");
    assert_eq!(quit_title(&w), None, "the question takes the click");
    assert!(test_card_open(&w));

    ask();
    tap(&w, Key::Escape, false);
    assert_eq!(quit_title(&w), None, "Esc answers the question first");
    assert!(test_card_open(&w));
    tap(&w, Key::Escape, false);
    assert!(!test_card_open(&w), "the next Esc closes the test dialog");
}

#[test]
fn window_buttons_work_under_a_dialog() {
    let config = TempDir::new().unwrap();
    save_simulator(config.path(), "sim", "report_travel = false");
    let w = connected_over(unsaved_controller(config.path(), "window_buttons"));
    let projects = || {
        ElementQuery::from_root(&w.app)
            .match_descendants()
            .match_accessible_label("Projects")
            .find_first()
            .expect("the strip holds Projects")
    };
    let projects_open = || w.controller.lock().unwrap().projects_overlay_open();
    let live_stack = || w.app.global::<Shell>().get_live_stack_selected();

    // Both clicks act with no dialog open.
    w.click(&projects());
    assert!(projects_open());
    w.click(&projects());
    assert!(!projects_open());
    w.press("tab-0");
    assert!(!live_stack());
    act_open(&w, AppController::take_live_stack);

    let dialogs: [Dialog; 4] = [
        settings_dialog(),
        (
            "connection test",
            test_card_open,
            |w| act(w, AppController::test_rig),
            |w| act_open(w, AppController::close_rig_test),
        ),
        profile_delete_dialog(),
        (
            "move warning",
            warned,
            |w| act_open(w, |c| c.jog(1)),
            |w| tap(w, Key::Escape, false),
        ),
    ];
    for (case, is_open, open, close) in dialogs {
        open(&w);
        animate(&w);
        assert!(is_open(&w), "{case} is open");

        w.click(&projects());
        assert!(!projects_open(), "{case}: Projects stays blocked");
        w.press("tab-0");
        assert!(live_stack(), "{case}: the tabs stay blocked");

        let events = common::record_events(&mut w.controller.lock().unwrap());
        for id in ["window-minimize", "window-maximize", "window-maximize"] {
            w.click(&strip(&w, id));
        }
        {
            use ShellEvent::{WindowMaximizeToggled, WindowMinimizeRequested};
            let events = events.lock().unwrap();
            let chrome: Vec<&ShellEvent> = events
                .iter()
                .filter(|e| matches!(e, WindowMinimizeRequested | WindowMaximizeToggled(_)))
                .collect();
            assert_eq!(
                chrome,
                [
                    &WindowMinimizeRequested,
                    &WindowMaximizeToggled(true),
                    &WindowMaximizeToggled(false)
                ],
                "{case}"
            );
        }
        press_window_close(&w);
        assert!(w.shows("Quit without saving?"), "{case}: close");
        press_in(&w, "FFCloseGuard", "Cancel");
        assert_eq!(quit_title(&w), None, "{case}");
        assert!(is_open(&w), "{case} stays open");
        close(&w);
        assert!(!is_open(&w), "{case} closes");
    }
}

#[test]
fn close_while_moving_asks_over_other_questions() {
    let config = TempDir::new().unwrap();
    save_simulator(config.path(), "sim", "");
    let mut c = unsaved_controller(config.path(), "close_moving_over");
    assert!(c.start_fuse());
    common::settle_all(&mut c);
    common::enter_editor(&mut c);
    common::stroke_at(&mut c, 20);
    let w = connected_over(c);

    type Raise = fn(&mut AppController);
    type IsOpen = fn(&AppController) -> bool;
    let questions: [(&str, &str, Raise, IsOpen); 4] = [
        (
            "tab close",
            "FFCloseGuard",
            |c| c.request_close(0),
            |c| c.pending_close().is_some(),
        ),
        (
            "fuse",
            "FFCloseGuard",
            |c| assert!(!c.start_fuse()),
            |c| c.pending_fuse_copy().is_some(),
        ),
        (
            "restore",
            "FFCloseGuard",
            |c| {
                let rows = c.checkpoints_panel().entries;
                let other = rows.iter().position(|e| e.id.is_some() && !e.selected);
                c.select_checkpoint_row(other.expect("a second checkpoint row"));
            },
            |c| c.pending_restore_copy().is_some(),
        ),
        (
            "checkpoint delete",
            "FFCheckpointDelete",
            |c| {
                let rows = c.checkpoints_panel().entries;
                let row = rows.iter().position(|e| e.id.is_some());
                c.request_checkpoint_delete(row.expect("a checkpoint row"));
            },
            |c| c.pending_checkpoint_delete_copy().is_some(),
        ),
    ];
    let open = |is_open: IsOpen| is_open(&w.controller.lock().unwrap());
    for (case, dialog, raise, is_open) in questions {
        let raise_over_the_tab = || {
            act_open(&w, |c| {
                c.select_project(0);
                raise(c);
            });
            animate(&w);
            assert!(open(is_open), "{case} is asked");
        };

        raise_over_the_tab();
        let events = common::record_events(&mut w.controller.lock().unwrap());
        press_window_close(&w);
        assert!(!asking(&w) && open(is_open), "{case}: idle");
        assert_eq!(quit_title(&w), None, "{case}: idle");
        assert_eq!(closes(&events), 0, "{case}: idle");
        press_in(&w, dialog, "Cancel");
        assert!(!open(is_open), "{case}: cancelled");

        act_open(&w, AppController::take_live_stack);
        long_go_to(&w);
        raise_over_the_tab();
        let checkpoints = w.controller.lock().unwrap().checkpoint_count();
        press_window_close(&w);
        animate(&w);
        assert!(asking(&w) && open(is_open), "{case}: asked over it");
        w.press(CONFIRM_RAIL);
        assert!(!asking(&w), "{case}");
        assert!(!open(is_open), "{case}: dropped");
        assert_eq!(quit_title(&w).as_deref(), Some("Quit without saving?"));
        assert_eq!(closes(&events), 0, "{case}");
        assert_eq!(
            w.controller.lock().unwrap().checkpoint_count(),
            checkpoints,
            "{case}: unanswered"
        );
        settle(&w);
        assert!(position(&w) < 80_000_000, "{case}: stopped on the way");
        press_in(&w, "FFCloseGuard", "Cancel");
    }
}

// --- Redraw after rig input ---------------------------------------------------

/// Lets the window's own timers and animations run, pushing no view.
fn run_window(w: &Headless) {
    // A query builds the new elements, which starts their fade-in.
    w.labels();
    mock_elapsed_time(Duration::from_secs(1));
}

/// Clicks `element` and pushes nothing by hand.
fn input(w: &Headless, element: &ElementHandle) {
    w.click_unpushed(element);
    run_window(w);
}

/// [`input`] on the first element labelled `label`.
fn input_on(w: &Headless, label: &str) {
    let element = ElementQuery::from_root(&w.app)
        .match_accessible_label(label)
        .find_first()
        .unwrap_or_else(|| panic!("{label} is on screen: {:?}", w.labels()));
    input(w, &element);
}

/// [`input`] on the button `label` inside the component `type_name`.
fn input_in(w: &Headless, type_name: &'static str, label: &str) {
    input(w, &button_in(w, type_name, label));
}

/// Clicks beside the open rig popover, which closes it.
fn close_popover_outside(w: &Headless) {
    let outside = LogicalPosition::new(300.0, 500.0);
    for event in [
        WindowEvent::PointerPressed {
            position: outside,
            button: PointerEventButton::Left,
        },
        WindowEvent::PointerReleased {
            position: outside,
            button: PointerEventButton::Left,
        },
    ] {
        w.app.window().dispatch_event(event);
    }
    run_window(w);
    assert!(!w.shows("Test connection\u{2026}"), "a click outside");
}

/// Runs the window's timers until `done` shows on screen.
fn shown_by_itself(w: &Headless, what: &str, done: impl Fn(&Headless) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !done(w) {
        assert!(Instant::now() < deadline, "waited a minute for {what}");
        thread::sleep(Duration::from_millis(10));
        run_window(w);
    }
}

#[test]
fn rig_input_redraws_without_a_hand_push() {
    let config = TempDir::new().unwrap();
    let w = jog_window(config.path(), true, "");
    animate(&w);
    let popover = |w: &Headless| w.shows("Test connection\u{2026}");
    let open_popover = || {
        let name = ElementQuery::from_root(&w.app)
            .match_id("FFRigHeader::name")
            .find_first()
            .expect("the header names the rig");
        input(&w, &name);
        assert!(popover(&w), "a click on the rig name shows the popover");
    };

    open_popover();
    close_popover_outside(&w);
    input_in(&w, "FFRigHeader", "Disconnect");
    shown_by_itself(&w, "the disconnect", |w| w.shows("Not connected"));
    input_in(&w, "FFRigHeader", "Connect");
    shown_by_itself(&w, "the connect", |w| {
        w.app.global::<Shell>().get_rig().connected
    });

    open_popover();
    input_on(&w, "Test connection\u{2026}");
    assert!(test_card_open(&w) && w.shows("Connection test"));
    shown_by_itself(&w, "the test's end", |w| {
        !w.app.global::<Shell>().get_rig_test().running
    });
    input_in(&w, "FFConnectionTest", "Close");
    assert!(!test_card_open(&w) && !w.shows("Connection test"));

    open_popover();
    input_on(&w, "Edit profile\u{2026}");
    assert!(w.app.global::<Shell>().get_rig_editor().open);
    input_in(&w, "FFRigOverlay", "Close");
    assert!(!w.app.global::<Shell>().get_rig_editor().open);
    open_popover();
    input_on(&w, "New profile\u{2026}");
    assert!(w.app.global::<Shell>().get_rig_editor().open);
    // A column takes settings once it names a kind.
    w.app
        .global::<Shell>()
        .invoke_rig_kind_chosen("backend".into(), "simulator".into());
    run_window(&w);
    let rows = fields(&w, "FFRigOverlay").len();
    input_on(&w, "Add setting");
    assert!(fields(&w, "FFRigOverlay").len() > rows, "the edit shows");
    // Esc leaves through the controller's key handler, which announces the
    // change for the event loop to push.
    let events = common::record_events(&mut w.controller.lock().unwrap());
    for event in [
        WindowEvent::KeyPressed {
            text: Key::Escape.into(),
        },
        WindowEvent::KeyReleased {
            text: Key::Escape.into(),
        },
    ] {
        w.app.window().dispatch_event(event);
    }
    assert!(!w.controller.lock().unwrap().rig_settings_open());
    assert!(
        events
            .lock()
            .unwrap()
            .contains(&ShellEvent::LiveStackChanged),
        "Esc announces the closed overlay"
    );
    w.pump();

    let mode = || {
        let field = ElementQuery::from_root(&w.app)
            .match_descendants()
            .match_accessible_role(AccessibleRole::Combobox)
            .match_accessible_label("Mode")
            .find_first()
            .expect("the bar holds the mode field");
        input(&w, &field);
        common::settle_slide();
    };
    mode();
    assert!(w.app.global::<Shell>().get_jog_bar().menu_open && w.shows("Go to"));
    mode();
    assert!(!w.app.global::<Shell>().get_jog_bar().menu_open && !w.shows("Go to"));

    w.app.global::<Shell>().set_dock_tab("settings".into());
    run_window(&w);
    input_on(&w, "Find range");
    assert!(w.app.global::<Shell>().get_live_settings().find_range.open);
    input_in(&w, "FFInsetCard", "Close Find range");
    assert!(!w.app.global::<Shell>().get_live_settings().find_range.open);
}

/// Whether the bottom bar holds `text` and the jog bar does not.
fn on_the_bottom_bar(w: &Headless, text: &str) -> bool {
    let within = |component: &'static str| {
        ElementQuery::from_root(&w.app)
            .match_descendants()
            .match_predicate(move |e| e.type_name().as_deref() == Some(component))
            .find_first()
            .expect("the component is on screen")
            .query_descendants()
            .match_accessible_label(text)
            .find_first()
            .is_some()
    };
    within("FFBottomBar") && !within("FFJogBar")
}

#[test]
fn capture_motion_rail_messages_stand_on_the_bottom_bar() {
    // A refused jog, then a raised step.
    let config = TempDir::new().unwrap();
    let w = stepped_window(config.path(), 0.5);
    press_bar(&w, "Back");
    let refused = words(&bar(&w).error);
    assert!(!refused.is_empty());
    assert!(on_the_bottom_bar(&w, &refused), "{:?}", w.labels());
    assert!(
        w.shows("Not ready"),
        "the stage word stays beside the message"
    );
    assert_eq!(w.app.global::<Shell>().get_rail_tone(), "failure");
    w.press(&words(&bar(&w).fine_label));
    w.pump();
    press_bar(&w, "Forward");
    let note = words(&bar(&w).note);
    assert!(on_the_bottom_bar(&w, &note), "{note}");
    assert_eq!(w.app.global::<Shell>().get_rail_tone(), "info");

    // A running go-to, and its stop.
    long_go_to(&w);
    assert!(on_the_bottom_bar(&w, "Moving to End"));
    assert_eq!(w.app.global::<Shell>().get_rail_tone(), "busy");
    tap(&w, Key::F8, false);
    assert!(on_the_bottom_bar(&w, "Stopping\u{2026}"));
    settle(&w);
    assert_eq!(w.app.global::<Shell>().get_rail_message(), "");

    // A sweep counts its shots there, and says it stops as soon as asked.
    let config = TempDir::new().unwrap();
    let w = sweep_window(config.path(), "command_latency_ms = 300");
    range(&w, RangeField::Start, "0.6");
    range(&w, RangeField::End, "5.15");
    range(&w, RangeField::Step, "650");
    open_find_range(&w);
    card_fields(&w, "0.6", "5.15");
    start_sweep(&w);
    let swept = words(&find_range(&w).swept).replacen("Searching", "Searching, swept", 1);
    assert!(on_the_bottom_bar(&w, &swept), "{swept}: {:?}", w.labels());
    assert_eq!(
        bar(&w).motion.map(|line| line.key),
        Some(TextKey::JogSearchingSwept)
    );
    press_in(&w, "FFJogBar", "Stop");
    assert!(on_the_bottom_bar(&w, "Stopping\u{2026}"));
    stopped(&w, "jog bar Stop");
    assert_eq!(w.app.global::<Shell>().get_rail_message(), "");
}
