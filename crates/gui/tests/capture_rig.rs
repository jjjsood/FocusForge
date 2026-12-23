// SPDX-License-Identifier: GPL-3.0-only

//! The Live stack tab's capture rig: the profile list, connecting, the
//! connection test modal, the driver confirmation and the Rig settings
//! overlay, driven through `AppController` and a headless window over the
//! simulated rig.
//!
//! Every test reads profiles from its own temporary configuration folder and
//! writes only simulated, nonexistent or non-executable driver backends.

mod common;

use focusforge_gui::Shell;
use slint::ComponentHandle as _;
use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::Headless;
use common::capture::*;
use focusforge_capture::profile::{self, Part};
use focusforge_capture::setup::{Outcome, STEP_NAMES};
use focusforge_capture_backends::{DeviceList, FoundDevice, check_part, compiled_backends};
use focusforge_core::params::ParamValue;
use focusforge_core::update::UpdateCheck;
use focusforge_gui::live_stack::RangeField;
use focusforge_gui::rig::{Column, DeviceLister, FailureCause, RigEditor, RigStatus};
use focusforge_gui::texts::{Text, TextKey};
use focusforge_gui::{AppController, RigColumnView, RigFieldView};
use i_slint_backend_testing::{AccessibleRole, ElementHandle, ElementQuery};
use slint::platform::Key;
use slint::{LogicalPosition, Model};
use tempfile::TempDir;

/// The test modal's rows as (state, name).
fn rows(w: &Headless) -> Vec<(&'static str, String)> {
    let c = w.controller.lock().unwrap();
    c.rig()
        .test()
        .expect("the connection test is open")
        .rows()
        .into_iter()
        .map(|row| (row.state, focusforge_gui::texts::render(&w.app, &row.name)))
        .collect()
}

fn profile_dir(config: &Path) -> PathBuf {
    config.join("capture-profiles")
}

fn profile_file(config: &Path, name: &str) -> Vec<u8> {
    std::fs::read(profile_dir(config).join(format!("{name}.toml")))
        .expect("the profile file exists")
}

fn stored(config: &Path) -> Vec<String> {
    profile::list(&profile_dir(config)).expect("the profile folder lists")
}

/// A window with the Rig settings overlay open on profile `name`.
fn overlay(config: &Path, name: &str) -> Headless {
    let w = window(config);
    open_overlay(&w, name);
    w
}

fn open_overlay(w: &Headless, name: &str) {
    {
        let mut c = w.controller.lock().unwrap();
        c.select_rig_profile(name).unwrap();
        c.open_rig_settings();
        assert!(c.rig_settings_open());
    }
    w.pump();
}

/// Applies `change` to the open overlay's editor, as its fields do.
fn edit(w: &Headless, change: impl FnOnce(&mut RigEditor)) {
    w.controller.lock().unwrap().edit_rig_settings(change);
    w.pump();
}

/// The open editor's column `name`: `backend`, `trigger` or `frames`.
fn column(w: &Headless, name: &str) -> RigColumnView {
    w.app
        .global::<Shell>()
        .get_rig_editor()
        .columns
        .iter()
        .find(|column| column.name == name)
        .unwrap_or_else(|| panic!("the editor has a {name} column"))
}

/// The field `id` of column `name`.
fn field(w: &Headless, name: &str, id: &str) -> RigFieldView {
    column(w, name)
        .fields
        .iter()
        .find(|field| field.id == id)
        .unwrap_or_else(|| panic!("the {name} column shows {id}"))
}

fn footer(w: &Headless) -> String {
    w.app.global::<Shell>().get_rig_editor().footer.to_string()
}

fn outcome(w: &Headless) -> Option<String> {
    let c = w.controller.lock().unwrap();
    c.rig()
        .test()
        .and_then(|t| t.outcome)
        .map(|o| o.id().to_string())
}

/// Every element of component `type_name`, in tree order.
fn of_type(w: &Headless, type_name: &str) -> Vec<ElementHandle> {
    let type_name = type_name.to_string();
    ElementQuery::from_root(&w.app)
        .match_descendants()
        .match_predicate(move |e| e.type_name().as_deref() == Some(type_name.as_str()))
        .find_all()
}

/// The box of `handle` as (left, top, right, bottom).
fn bounds(handle: &ElementHandle) -> (f32, f32, f32, f32) {
    let (at, size) = (handle.absolute_position(), handle.size());
    (at.x, at.y, at.x + size.width, at.y + size.height)
}

fn within(point: LogicalPosition, (left, top, right, bottom): (f32, f32, f32, f32)) -> bool {
    point.x >= left && point.x <= right && point.y >= top && point.y <= bottom
}

/// Which overlay a layering case opens, and how it reads whether it is open.
type OverlayCase = (
    &'static str,
    fn(&mut AppController),
    fn(&AppController) -> bool,
);

/// An [`OverlayCase`] with the call that closes it again.
type Closable = (OverlayCase, fn(&mut AppController));

#[test]
fn capture_rig_layering_popover_draws_above_each_overlay() {
    let config = TempDir::new().unwrap();
    save_simulator(config.path(), "sim", "");
    save_simulator(config.path(), "other", "");
    let overlays: [OverlayCase; 3] = [
        (
            "FFRigOverlay",
            |c| c.open_rig_settings(),
            |c| c.rig_settings_open(),
        ),
        (
            "FFCalculatorOverlay",
            |c| c.toggle_calculator(),
            |c| c.calculator_open(),
        ),
        (
            "FFAnalyticsOverlay",
            |c| drop(c.toggle_analytics()),
            |c| c.analytics_open(),
        ),
    ];
    for (overlay, open, is_open) in overlays {
        let w = window(config.path());
        let reopen_popover = || {
            w.controller.lock().unwrap().toggle_rig_menu();
            w.pump();
            common::settle_slide();
        };
        {
            let mut c = w.controller.lock().unwrap();
            c.select_rig_profile("sim").unwrap();
            open(&mut c);
            assert!(is_open(&c), "{overlay} opens");
        }
        reopen_popover();
        let popover = bounds(&of_type(&w, "FFPopover")[0]);
        let dock = bounds(&of_type(&w, "FFDock")[0]);
        assert_eq!(
            dock.2 - popover.2,
            9.0,
            "{overlay}: the popover ends 9 px inside the dock's right edge"
        );
        assert_eq!(
            popover.2 - popover.0,
            288.0,
            "{overlay}: the popover is whole"
        );

        // A click in its leftmost 20 px reaches the popover row.
        let row = ElementHandle::find_by_accessible_label(&w.app, "other")
            .find(|row| within(common::element_center(row), popover))
            .unwrap_or_else(|| panic!("{overlay}: a profile row in the popover"));
        let centre = common::element_center(&row);
        w.click_at(LogicalPosition::new(popover.0 + 10.0, centre.y));
        w.pump();
        assert_eq!(
            w.controller.lock().unwrap().rig().view().name,
            Text::plain("other"),
            "{overlay}: the popover's leftmost 20 px take the click"
        );

        // A click outside it closes it and reaches no control beneath.
        reopen_popover();
        let beneath = of_type(&w, overlay)
            .remove(0)
            .query_descendants()
            .match_accessible_role(AccessibleRole::Button)
            .find_all()
            .iter()
            .flat_map(|button| {
                let (left, top, right, bottom) = bounds(button);
                // The centre, then the corners drawn clear of the popover.
                [(0.5, 0.5), (0.5, 0.1), (0.1, 0.5), (0.9, 0.5)].map(|(x, y)| {
                    LogicalPosition::new(left + (right - left) * x, top + (bottom - top) * y)
                })
            })
            .find(|at| !within(*at, popover) && !within(*at, dock))
            .unwrap_or_else(|| panic!("{overlay}: a button outside the popover"));
        w.click_at(beneath);
        w.pump();
        let c = w.controller.lock().unwrap();
        assert!(
            !c.rig_menu_open(),
            "{overlay}: the click closes the popover"
        );
        assert!(is_open(&c), "{overlay}: and reaches nothing beneath it");
    }
}

/// A raised toast sits in the overlay's own top-left corner, so an open
/// overlay must take the click on its close button.
#[test]
fn capture_rig_layering_open_overlays_draw_above_the_toast() {
    let config = TempDir::new().unwrap();
    save_simulator(config.path(), "sim", "");
    let overlays: [Closable; 3] = [
        (
            (
                "FFRigOverlay",
                |c| c.open_rig_settings(),
                |c| c.rig_settings_open(),
            ),
            |c| c.close_rig_settings(),
        ),
        (
            (
                "FFCalculatorOverlay",
                |c| c.toggle_calculator(),
                |c| c.calculator_open(),
            ),
            |c| c.close_calculator(),
        ),
        (
            (
                "FFAnalyticsOverlay",
                |c| drop(c.toggle_analytics()),
                |c| c.analytics_open(),
            ),
            |c| drop(c.toggle_analytics()),
        ),
    ];
    for ((overlay, open, is_open), shut) in overlays {
        let w = window(config.path());
        {
            let mut c = w.controller.lock().unwrap();
            c.set_window_focused(1, true);
            c.select_rig_profile("sim").unwrap();
            open(&mut c);
            assert!(is_open(&c), "{overlay} opens");
            c.finish_update_check(UpdateCheck::Newer {
                version: "999.0.0".parse().unwrap(),
                url: "https://example.org/release".to_string(),
            });
            assert!(c.visible_toast().is_some(), "{overlay}: a toast is raised");
        }
        w.pump();
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(1000));
        slint::platform::update_timers_and_animations();
        let click_close = |what: &str| {
            let button = ElementHandle::find_by_accessible_label(&w.app, "Dismiss notification")
                .next()
                .unwrap_or_else(|| panic!("{overlay}: {what}, the toast has a close button"));
            w.click_at(common::element_center(&button));
        };
        let toast_raised = || w.controller.lock().unwrap().visible_toast().is_some();

        click_close("open");
        assert!(
            toast_raised(),
            "{overlay}: the open overlay takes the click over the toast"
        );
        assert!(
            is_open(&w.controller.lock().unwrap()),
            "{overlay}: stays open"
        );

        shut(&mut w.controller.lock().unwrap());
        w.pump();
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(1000));
        slint::platform::update_timers_and_animations();
        assert!(!is_open(&w.controller.lock().unwrap()), "{overlay}: closes");
        click_close("closed");
        assert!(
            !toast_raised(),
            "{overlay}: with the overlay closed the toast takes the click"
        );
    }
}

/// An open kind list takes the click on a row that lies over the column's
/// own text fields.
#[cfg(all(feature = "capture-grbl", feature = "capture-process"))]
#[test]
fn capture_rig_layering_kind_menu_draws_above_its_own_rows() {
    let config = TempDir::new().unwrap();
    save_simulator(config.path(), "sim", "");
    let w = overlay(config.path(), "sim");
    let chosen = Rc::new(RefCell::new(Vec::new()));
    let touched = Rc::new(Cell::new(0));
    w.app.global::<Shell>().on_rig_kind_chosen({
        let chosen = chosen.clone();
        move |column, id| {
            chosen
                .borrow_mut()
                .push((column.to_string(), id.to_string()))
        }
    });
    w.app.global::<Shell>().on_rig_row_added({
        let touched = touched.clone();
        move |_| touched.set(touched.get() + 1)
    });
    w.app.global::<Shell>().on_rig_field_edited({
        let touched = touched.clone();
        move |_, _, _| touched.set(touched.get() + 1)
    });

    // Two free settings under the fields, the Rail list open.
    edit(&w, |e| {
        for index in 0..2 {
            e.add_row(Column::Rail);
            e.edit_row(Column::Rail, index, &format!("key{index}"), "1");
        }
    });
    w.controller
        .lock()
        .unwrap()
        .toggle_rig_settings_menu("backend");
    w.pump();
    common::settle_slide();

    let rail = of_type(&w, "RigColumn").remove(0);
    let column_box = bounds(&rail);
    let later: Vec<_> = rail
        .query_descendants()
        .match_accessible_role(AccessibleRole::TextInput)
        .find_all()
        .iter()
        .map(bounds)
        .collect();
    let menu = column(&w, "backend");
    let (id, row) = menu
        .choices
        .iter()
        .zip(menu.choice_ids.iter())
        .flat_map(|(label, id)| {
            ElementHandle::find_by_accessible_label(&w.app, &label)
                .map(|row| (id.to_string(), row))
                .collect::<Vec<_>>()
        })
        .find(|(_, row)| {
            let centre = common::element_center(row);
            within(centre, column_box)
                && centre.y > column_box.1 + 40.0
                && later.iter().any(|b| centre.y > b.1 && centre.y < b.3)
        })
        .unwrap_or_else(|| panic!("a list row over a later control: {column_box:?} {later:?}"));
    w.click(&row);
    assert_eq!(*chosen.borrow(), [("backend".to_string(), id)]);
    assert_eq!(touched.get(), 0, "no control beneath gets the click");
}

#[test]
fn capture_rig_footer_buttons_share_one_centre() {
    let config = TempDir::new().unwrap();
    save_simulator(config.path(), "sim", "");
    let w = overlay(config.path(), "sim");
    let frame = of_type(&w, "FFRigOverlay").remove(0);
    let centre_y = |label: &str| {
        let button = frame
            .query_descendants()
            .match_accessible_label(label)
            .find_first()
            .unwrap_or_else(|| panic!("the footer holds {label}"));
        common::element_center(&button).y
    };
    let trash = centre_y("Delete");
    for label in ["Cancel", "Save"] {
        let centre = centre_y(label);
        assert!(
            (centre - trash).abs() <= 1.0,
            "{label} sits at {centre}, the trash button at {trash}"
        );
    }
}

/// How many pressable buttons labelled `label` are on screen.
fn buttons(w: &Headless, label: &str) -> usize {
    let mut boxes: Vec<_> = ElementQuery::from_root(&w.app)
        .match_descendants()
        .match_accessible_role(AccessibleRole::Button)
        .match_accessible_label(label)
        .find_all()
        .iter()
        .filter(|button| button.size().width > 0.0 && button.size().height > 0.0)
        .map(|button| format!("{:?}{:?}", button.absolute_position(), button.size()))
        .collect();
    boxes.sort();
    boxes.dedup();
    boxes.len()
}

/// The popover holds the profiles, Test connection… and Edit profile… and
/// none of the rows the header button took over.
fn assert_trimmed_popover(w: &Headless, state: &str) {
    w.controller.lock().unwrap().toggle_rig_menu();
    w.pump();
    common::settle_slide();
    assert_eq!(buttons(w, "Edit profile…"), 1, "{state}");
    for gone in ["Retry connection", "Rig settings…", "Retry"] {
        assert_eq!(buttons(w, gone), 0, "{state}: no {gone}");
    }
    let header = buttons(w, "Connect") + buttons(w, "Disconnect");
    assert_eq!(header, 1, "{state}: the header button is the only one");
    w.controller.lock().unwrap().toggle_rig_menu();
    w.pump();
    common::settle_slide();
}

#[test]
fn capture_rig_header_button_reads_connect_or_disconnect() {
    let config = TempDir::new().unwrap();
    save_simulator(config.path(), "sim", "");
    save_simulator(config.path(), "gone", "fault = \"device-not-found\"");
    let w = window(config.path());
    let select = |name: &str| {
        w.controller
            .lock()
            .unwrap()
            .select_rig_profile(name)
            .unwrap();
        w.pump();
    };

    assert_eq!(button_enabled(&w, "Connect"), Some(false), "no rig chosen");
    w.press("Connect");
    assert_eq!(status(&w), RigStatus::NoneChosen);
    assert!(
        !w.controller.lock().unwrap().rig().busy(),
        "a greyed press opens nothing"
    );
    assert_trimmed_popover(&w, "no rig");

    select("gone");
    assert_eq!(button_enabled(&w, "Connect"), Some(true), "chosen");
    w.press("Connect");
    assert_eq!(status(&w), RigStatus::Connecting);
    assert_eq!(
        button_enabled(&w, "Connect"),
        Some(false),
        "while connecting"
    );
    settle(&w);
    assert!(matches!(status(&w), RigStatus::Failed { .. }));
    assert_eq!(
        button_enabled(&w, "Connect"),
        Some(true),
        "after a failed connect"
    );
    assert_eq!(button_enabled(&w, "Retry"), None);
    assert_trimmed_popover(&w, "failed");

    select("sim");
    w.press("Connect");
    settle(&w);
    assert_eq!(status(&w), RigStatus::Connected);
    assert_eq!(button_enabled(&w, "Disconnect"), Some(true), "connected");
    assert_eq!(button_enabled(&w, "Connect"), None);
    assert_trimmed_popover(&w, "connected");

    w.press("Disconnect");
    settle(&w);
    assert_eq!(status(&w), RigStatus::NotConnected);
    assert_eq!(button_enabled(&w, "Connect"), Some(true), "disconnected");
}

#[test]
fn capture_rig_profiles_empty_store_offers_only_the_choice() {
    let config = TempDir::new().unwrap();
    let w = window(config.path());
    assert!(w.controller.lock().unwrap().rig().profiles().is_empty());
    assert!(w.shows("No rig"));
    assert_eq!(reason(&w), "Choose a rig");

    assert_eq!(
        button_enabled(&w, "Connect"),
        Some(false),
        "the header button is greyed"
    );
    w.controller.lock().unwrap().toggle_rig_menu();
    w.pump();
    common::settle_slide();
    assert!(w.shows("No saved profiles yet"));
    for label in ["Test connection…", "Edit profile…"] {
        assert_eq!(button_enabled(&w, label), Some(false), "{label} is greyed");
    }
    assert_eq!(button_enabled(&w, "New profile…"), Some(true));
    assert!(!w.controller.lock().unwrap().rig().busy(), "nothing opened");
}

#[test]
fn capture_rig_profiles_select_then_connect_on_a_press_only() {
    let config = TempDir::new().unwrap();
    save_simulator(config.path(), "sim", "");
    save_simulator(config.path(), "sim-b", "");
    let w = window(config.path());
    assert_eq!(
        w.controller.lock().unwrap().rig().profiles(),
        ["sim", "sim-b"]
    );

    w.controller.lock().unwrap().toggle_rig_menu();
    w.pump();
    common::settle_slide();
    assert!(w.shows("sim") && w.shows("sim-b"));
    assert_eq!(button_enabled(&w, "Edit profile…"), Some(false), "greyed");
    assert_eq!(button_enabled(&w, "New profile…"), Some(true));
    w.press("sim-b");
    assert!(
        !w.controller.lock().unwrap().rig_menu_open(),
        "choosing closes the popover"
    );
    assert_eq!(status(&w), RigStatus::NotConnected);
    assert!(w.shows("Not connected"));
    assert_eq!(reason(&w), "Connect the rig");
    assert!(
        !w.controller.lock().unwrap().rig().busy(),
        "choosing a profile opens nothing"
    );

    w.press("Connect");
    assert_eq!(status(&w), RigStatus::Connecting);
    settle(&w);
    assert_eq!(status(&w), RigStatus::Connected);
    assert!(w.shows("sim-b"));
    assert!(w.shows("Connected"));
    assert_eq!(reason(&w), "Set the range");

    {
        let mut c = w.controller.lock().unwrap();
        c.live_edit_range(RangeField::Start, "-10");
        c.live_edit_range(RangeField::End, "-5");
        c.live_edit_range(RangeField::Step, "422.4");
        c.live_edit_timing("settle_s", "0");
        c.live_set_output_folder(config.path().join("run"));
    }
    w.pump();
    assert_eq!(reason(&w), "");
    assert_eq!(button_enabled(&w, "Start capture"), Some(true));
    w.press("Start capture");
    poll(&w);
    assert_eq!(
        status(&w),
        RigStatus::Connected,
        "Start capture leaves the rig connected"
    );
    settle(&w);
    assert_eq!(reason(&w), "");
    assert!(w.controller.lock().unwrap().rig().test().is_none());

    w.press("Disconnect");
    settle(&w);
    assert_eq!(status(&w), RigStatus::NotConnected);
    assert_eq!(reason(&w), "Connect the rig");
}

#[test]
fn capture_rig_profiles_failed_connect_names_the_outcome_and_connects_again() {
    let config = TempDir::new().unwrap();
    save_simulator(config.path(), "gone", "fault = \"device-not-found\"");
    let w = window(config.path());
    w.controller
        .lock()
        .unwrap()
        .select_rig_profile("gone")
        .unwrap();
    w.pump();
    w.press("Connect");
    settle(&w);

    assert!(matches!(
        status(&w),
        RigStatus::Failed {
            cause: FailureCause::Outcome(Outcome::DeviceNotFound),
            ..
        }
    ));
    assert!(w.shows("Device not found"));
    assert_eq!(reason(&w), "Rig not connected: device not found");
    assert_eq!(button_enabled(&w, "Connect"), Some(true));
    assert_eq!(button_enabled(&w, "Retry"), None);

    w.press("Connect");
    assert_eq!(status(&w), RigStatus::Connecting);
    settle(&w);
    assert!(matches!(status(&w), RigStatus::Failed { .. }));
}

#[test]
fn capture_rig_profiles_without_a_frame_source_pass_with_the_frame_not_checked() {
    let config = TempDir::new().unwrap();
    save_simulator(config.path(), "blind", "frame_source = false");
    let w = window(config.path());
    w.controller
        .lock()
        .unwrap()
        .select_rig_profile("blind")
        .unwrap();
    w.controller.lock().unwrap().test_rig();
    settle(&w);

    assert_eq!(outcome(&w).as_deref(), Some("ok"));
    assert!(rows(&w).contains(&("not-checked", "Frame".to_string())));
    let test = w.app.global::<Shell>().get_rig_test();
    assert_eq!(test.outcome_tone.as_str(), "success");
    assert!(w.shows("Skipped: this rig does not send frames"));
    assert!(w.shows("Passed, frame not checked"));
    assert!(!w.shows("capability-missing"));
    assert!(!w.shows("ok"));
    assert_eq!(status(&w), RigStatus::Connected);
}

#[test]
fn capture_rig_connection_each_fault_ends_with_its_named_outcome() {
    let config = TempDir::new().unwrap();
    let faults = [
        "device-not-found",
        "device-not-responding",
        "axis-did-not-move",
        "trigger-failed",
        "no-frame-arrived",
        "refuse-move",
    ];
    for fault in faults {
        save_simulator(config.path(), fault, &format!("fault = {fault:?}"));
    }
    save_profile(config.path(), "missing", "nonesuch", "", None);
    let w = window(config.path());
    // `capture test` names refuse-move as the axis not moving.
    fn expected(fault: &str) -> &str {
        match fault {
            "refuse-move" => "axis-did-not-move",
            "missing" => "backend-not-available",
            other => other,
        }
    }
    for name in faults.into_iter().chain(["missing"]) {
        w.controller
            .lock()
            .unwrap()
            .select_rig_profile(name)
            .unwrap();
        w.controller.lock().unwrap().test_rig();
        settle(&w);
        assert_eq!(outcome(&w).as_deref(), Some(expected(name)), "{name}");
        let band = w.app.global::<Shell>().get_rig_test().outcome.to_string();
        assert!(
            band.starts_with("Failed at "),
            "{name}: the band reads words, not the id: {band}"
        );
    }

    // A rig that stops answering still opens; the test names it.
    w.controller
        .lock()
        .unwrap()
        .select_rig_profile("device-not-responding")
        .unwrap();
    w.controller.lock().unwrap().connect_rig();
    settle(&w);
    assert_eq!(status(&w), RigStatus::Connected);
    w.controller.lock().unwrap().test_rig();
    settle(&w);
    assert_eq!(outcome(&w).as_deref(), Some("device-not-responding"));
}

#[test]
fn capture_rig_connection_device_loss_drops_the_connection() {
    let config = TempDir::new().unwrap();
    save_simulator(config.path(), "lost", "fault = \"device-not-responding\"");
    save_simulator(config.path(), "stuck", "fault = \"axis-did-not-move\"");
    let w = window(config.path());
    for (name, connected) in [("lost", false), ("stuck", true)] {
        w.controller
            .lock()
            .unwrap()
            .select_rig_profile(name)
            .unwrap();
        w.controller.lock().unwrap().connect_rig();
        settle(&w);
        assert_eq!(status(&w), RigStatus::Connected, "{name} opens");
        w.controller.lock().unwrap().test_rig();
        settle(&w);
        press_in(&w, "FFConnectionTest", "Close");
        assert_eq!(status(&w) == RigStatus::Connected, connected, "{name}");
    }

    w.controller
        .lock()
        .unwrap()
        .select_rig_profile("lost")
        .unwrap();
    w.controller.lock().unwrap().connect_rig();
    settle(&w);
    w.controller.lock().unwrap().test_rig();
    settle(&w);
    press_in(&w, "FFConnectionTest", "Close");
    assert!(matches!(
        status(&w),
        RigStatus::Failed {
            cause: FailureCause::Outcome(Outcome::DeviceNotResponding),
            ..
        }
    ));
    assert!(w.shows("Device not responding"));
    assert_eq!(button_enabled(&w, "Connect"), Some(true));
    assert_eq!(reason(&w), "Rig not connected: device not responding");
    assert!(
        !w.controller.lock().unwrap().rig().busy(),
        "the rig is closed"
    );
}

#[test]
fn capture_rig_connection_failed_test_shows_what_ran() {
    let config = TempDir::new().unwrap();
    save_simulator(config.path(), "stuck", "fault = \"axis-did-not-move\"");
    let w = window(config.path());
    w.controller
        .lock()
        .unwrap()
        .select_rig_profile("stuck")
        .unwrap();
    w.controller.lock().unwrap().test_rig();
    settle(&w);

    let rows = rows(&w);
    let names: Vec<&str> = rows.iter().map(|(_, name)| name.as_str()).collect();
    assert_eq!(
        names,
        [
            "Rail info",
            "Move",
            "Position check",
            "Trigger",
            "Frame",
            "Return"
        ]
    );
    let state = |name: &str| rows.iter().find(|(_, n)| n == name).unwrap().0;
    assert_eq!(state("Rail info"), "passed");
    assert!(rows.iter().any(|(state, _)| *state == "failed"));
    assert_eq!(
        state("Return"),
        "passed",
        "the return ran after the failure"
    );
    assert!(w.shows("Failed at Position check"));
    assert!(!w.shows("axis-did-not-move"));
    assert_eq!(outcome(&w).as_deref(), Some("axis-did-not-move"));
}

#[test]
fn capture_rig_connection_refused_open_shows_the_error_alone() {
    let config = TempDir::new().unwrap();
    let frames = common::workspace_root().join("fixtures/mantis-64/frames");
    let settings = format!("frames = {:?}", frames.display().to_string());
    save_profile(
        config.path(),
        "odd",
        "simulator",
        &settings,
        Some("simulator"),
    );
    let w = window(config.path());
    w.controller
        .lock()
        .unwrap()
        .select_rig_profile("odd")
        .unwrap();
    w.controller.lock().unwrap().test_rig();
    settle(&w);

    let refusal = {
        let c = w.controller.lock().unwrap();
        let test = c.rig().test().expect("the modal stays open");
        assert_eq!(test.outcome, None);
        test.refusal.clone().expect("the open was refused")
    };
    assert!(w.shows(&refusal));
    assert!(!w.shows("Result"));
    assert_eq!(status(&w), RigStatus::NotConnected);
    press_in(&w, "FFConnectionTest", "Close");
    assert!(w.controller.lock().unwrap().rig().test().is_none());
}

#[test]
fn capture_rig_connection_streams_rows_and_holds_close_while_fire_runs() {
    let config = TempDir::new().unwrap();
    save_simulator(config.path(), "slow", "command_latency_ms = 1000");
    let w = window(config.path());
    w.controller
        .lock()
        .unwrap()
        .select_rig_profile("slow")
        .unwrap();
    w.controller.lock().unwrap().test_rig();

    // A device call takes a second, so the rows arrive while the test runs.
    let seen = std::cell::RefCell::new(Vec::<usize>::new());
    wait_for(&w, "the fire step to run", |c| {
        let test = c.rig().test().expect("the modal is open");
        let reported: Vec<&str> = test.steps.iter().map(|s| s.name).collect();
        assert_eq!(
            reported,
            STEP_NAMES[..reported.len()],
            "steps arrive in order"
        );
        let mut seen = seen.borrow_mut();
        if seen.last() != Some(&reported.len()) {
            seen.push(reported.len());
        }
        test.rows()
            .iter()
            .any(|row| row.name == Text::new(TextKey::Trigger) && row.state == "running")
    });
    let seen = seen.into_inner();
    assert!(
        seen.len() >= 3 && seen.first() == Some(&0) && seen.last() == Some(&3),
        "rows arrive as their steps finish, not at the end: {seen:?}"
    );

    assert!(w.app.global::<Shell>().get_rig_test().running);
    assert!(w.shows("Connection test"));
    for close in ["Close dialog", "Close"] {
        press_in(&w, "FFConnectionTest", close);
        assert!(
            w.controller.lock().unwrap().test_close_open(),
            "{close} asks while the test runs"
        );
        w.press("Cancel");
        assert!(
            w.controller.lock().unwrap().rig().test().is_some(),
            "{close} leaves the running test open"
        );
    }
    assert!(
        w.controller.try_lock().is_ok(),
        "the window thread is free while the rig fires"
    );

    settle(&w);
    assert_eq!(outcome(&w).as_deref(), Some("ok"));
    assert!(!w.app.global::<Shell>().get_rig_test().running);
    assert!(rows(&w).iter().all(|(state, _)| *state == "passed"));
    press_in(&w, "FFConnectionTest", "Close");
    assert!(w.controller.lock().unwrap().rig().test().is_none());
}

#[test]
fn capture_rig_stopped_test_reads_stopped() {
    let config = TempDir::new().unwrap();
    save_simulator(config.path(), "slow", "command_latency_ms = 1000");
    let w = window(config.path());
    w.controller
        .lock()
        .unwrap()
        .select_rig_profile("slow")
        .unwrap();
    connect(&w);
    let start_until_move_runs = || {
        w.controller.lock().unwrap().test_rig();
        wait_for(&w, "the move step to run", |c| {
            let test = c.rig().test().expect("the modal is open");
            test.rows()
                .iter()
                .any(|row| row.name == Text::new(TextKey::StepMove) && row.state == "running")
        });
    };

    start_until_move_runs();
    tap(&w, Key::F8, false);
    settle(&w);
    assert_eq!(outcome(&w).as_deref(), Some("stopped"));
    assert!(w.shows("Test stopped"));
    assert_eq!(
        w.app.global::<Shell>().get_rig_test().outcome_tone,
        "warning"
    );
    let rows = rows(&w);
    let after_move = rows.iter().skip_while(|(_, name)| name != "Move").skip(1);
    for (state, name) in after_move {
        assert!(!matches!(*state, "passed" | "failed"), "{name} is {state}");
    }
    assert_eq!(status(&w), RigStatus::Connected);

    start_until_move_runs();
    press_in(&w, "FFConnectionTest", "Close");
    w.press("Stop test");
    settle(&w);
    assert!(w.controller.lock().unwrap().rig().test().is_none());
    assert_eq!(status(&w), RigStatus::Connected);
}

#[cfg(feature = "capture-process")]
mod driver {
    use super::*;

    /// A `process` profile whose driver is a plain, non-executable file.
    fn save_driver_profile(config: &Path) -> PathBuf {
        let driver = config.join("driver.txt");
        std::fs::write(&driver, "not a program\n").unwrap();
        let settings = format!("command = {:?}", driver.display().to_string());
        save_profile(config, "proc", "process", &settings, None);
        driver
    }

    fn drivers_list(config: &Path) -> PathBuf {
        config.join("capture-drivers.toml")
    }

    /// Connects `proc` and returns the window with the confirmation open.
    fn asked(config: &Path) -> Headless {
        let w = window(config);
        w.controller
            .lock()
            .unwrap()
            .select_rig_profile("proc")
            .unwrap();
        w.controller.lock().unwrap().connect_rig();
        settle(&w);
        assert!(matches!(status(&w), RigStatus::DriverUnconfirmed { .. }));
        assert!(w.shows("Run and connect"));
        w
    }

    #[test]
    fn capture_rig_driver_confirmation_confirm_records_the_driver() {
        let config = TempDir::new().unwrap();
        let driver = save_driver_profile(config.path());
        let w = asked(config.path());
        assert!(!drivers_list(config.path()).exists());
        let RigStatus::DriverUnconfirmed { hash, .. } = status(&w) else {
            unreachable!("asserted above");
        };

        w.press("Run and connect");
        settle(&w);
        let list = std::fs::read_to_string(drivers_list(config.path())).unwrap();
        // The list holds the resolved path; a Windows temporary folder may be
        // named by its short form.
        let resolved = driver.canonicalize().unwrap();
        assert!(list.contains(&resolved.display().to_string()), "{list}");
        assert!(list.contains(&hash), "{list}");
        assert!(
            !matches!(status(&w), RigStatus::DriverUnconfirmed { .. }),
            "a confirmed driver is not asked about again"
        );
    }

    #[test]
    fn capture_rig_driver_confirmation_decline_and_close_leave_the_store() {
        let config = TempDir::new().unwrap();
        save_driver_profile(config.path());
        for answer in ["Decline", "Close dialog"] {
            let w = asked(config.path());
            press_in(&w, "FFDriverConfirm", answer);
            assert!(
                matches!(
                    status(&w),
                    RigStatus::Failed {
                        cause: FailureCause::DriverNotConfirmed,
                        ..
                    }
                ),
                "{answer}"
            );
            assert!(w.shows("Driver not confirmed"), "{answer}");
            assert_eq!(button_enabled(&w, "Connect"), Some(true), "{answer}");
            assert!(!w.shows("Run and connect"), "{answer}");
            assert!(!drivers_list(config.path()).exists(), "{answer}");
        }
    }
}

#[test]
fn capture_rig_overlay_opens_from_the_popover_and_cancel_keeps_the_file() {
    let config = TempDir::new().unwrap();
    save_simulator(config.path(), "sim", "");
    let before = profile_file(config.path(), "sim");
    let w = window(config.path());
    w.controller
        .lock()
        .unwrap()
        .select_rig_profile("sim")
        .unwrap();
    for close in ["Cancel", "Close"] {
        w.controller.lock().unwrap().toggle_rig_menu();
        w.pump();
        common::settle_slide();
        assert_eq!(button_enabled(&w, "Rig settings…"), None);
        assert_eq!(button_enabled(&w, "Edit profile…"), Some(true));
        w.press("Edit profile…");
        assert!(w.controller.lock().unwrap().rig_settings_open(), "{close}");
        assert!(!w.controller.lock().unwrap().rig_menu_open(), "{close}");
        // The overlay slides in.
        common::settle_slide();
        assert_eq!(
            w.app.global::<Shell>().get_rig_editor().title,
            "Edit profile"
        );
        assert_eq!(w.app.global::<Shell>().get_rig_editor().name, "sim");
        assert_eq!(reason(&w), "Connect the rig");

        edit(&w, |e| e.edit_field(Column::Rail, "jog_step_um", "40"));
        press_in(&w, "FFRigOverlay", close);
        assert!(!w.controller.lock().unwrap().rig_settings_open(), "{close}");
        assert_eq!(reason(&w), "Connect the rig", "{close}");
        assert_eq!(profile_file(config.path(), "sim"), before, "{close}");
    }
}

#[test]
fn capture_rig_overlay_refused_values_show_under_their_field_and_grey_save() {
    let config = TempDir::new().unwrap();
    let triggers = [
        ("rail-trigger", "simulator"),
        ("missing-trigger", "nonesuch"),
    ];
    for (name, trigger) in triggers {
        save_profile(config.path(), name, "nonesuch", "", Some(trigger));
    }
    save_profile(config.path(), "plain", "nonesuch", "", None);
    for (name, trigger) in triggers {
        let w = overlay(config.path(), name);
        let part = Part {
            backend: trigger.to_string(),
            settings: toml::Table::new(),
        };
        let refusal = check_part("trigger", &part).unwrap_err().to_string();
        assert!(w.shows(&refusal), "{trigger}: {refusal}");
        assert_eq!(button_enabled(&w, "Save"), Some(false), "{trigger}");
        assert!(!w.controller.lock().unwrap().rig().busy(), "{trigger}");
    }

    let w = overlay(config.path(), "plain");
    assert_eq!(button_enabled(&w, "Save"), Some(true));
    edit(&w, |e| e.edit_field(Column::Rail, "jog_step_um", "0.5"));
    assert!(w.shows("value 0.5 is outside the allowed range [1, 10000]"));
    assert_eq!(button_enabled(&w, "Save"), Some(false));
}

#[test]
fn capture_rig_overlay_save_writes_the_profile_and_disconnects_a_connected_rig() {
    let config = TempDir::new().unwrap();
    save_simulator(config.path(), "sim", "");
    let w = window(config.path());
    w.controller
        .lock()
        .unwrap()
        .select_rig_profile("sim")
        .unwrap();
    connect(&w);
    w.controller.lock().unwrap().open_rig_settings();
    edit(&w, |e| e.edit_field(Column::Rail, "jog_step_um", "40"));
    press_in(&w, "FFRigOverlay", "Save");

    assert!(!w.controller.lock().unwrap().rig_settings_open());
    let loaded = profile::load(&profile_dir(config.path()), "sim").unwrap();
    assert_eq!(
        loaded.mechanics.get("jog_step_um"),
        Some(&ParamValue::Float(40.0))
    );
    settle(&w);
    assert_eq!(status(&w), RigStatus::NotConnected, "a jog step changed");
    assert_eq!(
        w.controller.lock().unwrap().rig().view().name,
        Text::plain("sim")
    );
}

#[test]
fn capture_rig_overlay_and_the_step_calculator_are_never_open_together() {
    let config = TempDir::new().unwrap();
    save_simulator(config.path(), "sim", "");
    let w = overlay(config.path(), "sim");
    let mut c = w.controller.lock().unwrap();
    c.toggle_calculator();
    assert!(c.calculator_open() && !c.rig_settings_open());
    c.open_rig_settings();
    assert!(c.rig_settings_open() && !c.calculator_open());
}

#[test]
fn capture_rig_new_profile_offers_the_compiled_backends_and_saves_typed_settings() {
    let config = TempDir::new().unwrap();
    let w = window(config.path());
    w.controller.lock().unwrap().toggle_rig_menu();
    w.pump();
    common::settle_slide();
    w.press("New profile…");
    assert!(w.controller.lock().unwrap().rig_settings_open());
    common::settle_slide();
    let choices: Vec<String> = column(&w, "backend")
        .choice_ids
        .iter()
        .map(|id| id.to_string())
        .collect();
    assert_eq!(choices, compiled_backends());
    assert_eq!(
        w.app.global::<Shell>().get_rig_editor().title,
        "New profile"
    );
    assert_eq!(button_enabled(&w, "Save"), Some(false));

    let frames = common::workspace_root()
        .join("fixtures/mantis-64/frames")
        .display()
        .to_string();
    let typed = [
        ("frames", frames.as_str()),
        ("report_travel", "false"),
        ("defocus_after", "12"),
    ];
    edit(&w, |e| {
        e.edit_name("fresh");
        e.choose_kind(Column::Rail, Some("simulator"));
        e.edit_field(Column::Rail, "frames", &frames);
        for (key, text) in &typed[1..] {
            let index = e.rows(Column::Rail).len();
            e.add_row(Column::Rail);
            e.edit_row(Column::Rail, index, key, text);
        }
    });
    press_in(&w, "FFRigOverlay", "Save");

    let loaded = profile::load(&profile_dir(config.path()), "fresh").unwrap();
    assert_eq!(loaded.backend, "simulator");
    let written: toml::Table = typed
        .iter()
        .map(|(key, text)| (key.to_string(), profile::setting_value(text)))
        .collect();
    assert_eq!(loaded.backend_settings, written);
    assert_eq!(
        loaded.backend_settings["defocus_after"],
        toml::Value::Integer(12)
    );
    assert_eq!(
        loaded.backend_settings["report_travel"],
        toml::Value::Boolean(false)
    );
    assert_eq!(
        loaded.backend_settings["frames"],
        toml::Value::String(frames)
    );

    let c = w.controller.lock().unwrap();
    assert!(!c.rig_settings_open());
    assert!(!c.rig_menu_open(), "a save opens no menu");
    assert_eq!(c.rig().profiles(), ["fresh"]);
    assert!(!c.rig().busy(), "saving opens no rig");
    drop(c);
    assert_eq!(status(&w), RigStatus::NotConnected);
    assert_eq!(button_enabled(&w, "Connect"), Some(true));
}

#[test]
fn capture_rig_new_profile_refused_names_show_under_the_name_and_grey_save() {
    let config = TempDir::new().unwrap();
    save_simulator(config.path(), "sim", "");
    let before = profile_file(config.path(), "sim");
    let w = window(config.path());
    w.controller.lock().unwrap().open_new_rig_profile();
    edit(&w, |e| {
        e.choose_kind(Column::Rail, Some("simulator"));
        e.edit_name("sim");
    });
    assert!(w.shows("Name already used"));
    assert_eq!(button_enabled(&w, "Save"), Some(false));
    w.controller.lock().unwrap().save_rig_settings();
    assert!(w.controller.lock().unwrap().rig_settings_open());
    assert_eq!(profile_file(config.path(), "sim"), before);

    edit(&w, |e| e.edit_name("bad name"));
    assert!(w.shows("\"bad name\" is not a profile name; use letters, digits, '-' and '_'"));
    assert_eq!(button_enabled(&w, "Save"), Some(false));
}

#[test]
fn capture_rig_new_profile_default_and_free_names_show_no_refusal() {
    let config = TempDir::new().unwrap();
    let w = window(config.path());
    w.controller.lock().unwrap().open_new_rig_profile();
    w.pump();
    let refusal = |w: &Headless| w.app.global::<Shell>().get_rig_editor().name_error;
    assert_eq!(refusal(&w), "", "the default name");
    edit(&w, |e| e.edit_name("test"));
    assert_eq!(refusal(&w), "", "a name no saved profile has");
    assert!(!w.shows("Name already used"));
}

#[test]
fn capture_rig_delete_asks_first_and_cancel_keeps_the_profile() {
    let config = TempDir::new().unwrap();
    save_simulator(config.path(), "a", "");
    let w = overlay(config.path(), "a");
    press_in(&w, "FFRigOverlay", "Delete");
    assert!(w.controller.lock().unwrap().rig_delete_asked());
    assert!(w.shows("Delete profile a?"));
    assert!(w.shows("This cannot be undone."));

    press_in(&w, "FFDialog", "Cancel");
    let c = w.controller.lock().unwrap();
    assert!(!c.rig_delete_asked());
    assert!(c.rig_settings_open());
    assert_eq!(stored(config.path()), ["a"]);
}

// tier: synthetic; layer: GUI view
#[test]
fn capture_rig_delete_title_keeps_profile_name_verbatim() {
    let config = TempDir::new().unwrap();
    // "Delete" is also a word of the window's own.
    save_simulator(config.path(), "Delete", "");
    let w = overlay(config.path(), "Delete");
    press_in(&w, "FFRigOverlay", "Delete");

    let titles = |name: &str| -> Vec<String> {
        let mut titles: Vec<String> = of_type(&w, "FFDialog")
            .iter()
            .flat_map(|dialog| dialog.query_descendants().find_all())
            .filter_map(|element| element.accessible_label())
            .map(|label| label.to_string())
            // The confirm button can read the same as a profile's name.
            .filter(|label| label.contains(name) && label != name)
            .collect();
        // One dialog answers the type query more than once.
        titles.dedup();
        titles
    };
    // A saved profile's name cannot hold braces, so the view is handed it.
    for name in ["Delete", "{0} {n}"] {
        let shell = w.app.global::<Shell>();
        let mut editor = shell.get_rig_editor();
        editor.name = name.into();
        shell.set_rig_editor(editor);
        let english = format!("Delete profile {name}?");
        assert_eq!(titles(name), [english.as_str()]);

        focusforge_gui::window_language::apply(Some("qps"));
        let translated = titles(name);
        focusforge_gui::window_language::apply(Some("en"));
        assert_eq!(translated.len(), 1, "{name}: {translated:?}");
        assert_eq!(translated[0].matches(name).count(), 1, "{translated:?}");
        assert_ne!(translated[0], english);
    }
}

#[test]
fn capture_rig_delete_removes_the_profile_and_opens_the_popover_on_the_rest() {
    let config = TempDir::new().unwrap();
    save_simulator(config.path(), "a", "");
    save_simulator(config.path(), "b", "");
    let w = overlay(config.path(), "a");
    press_in(&w, "FFRigOverlay", "Delete");
    press_in(&w, "FFDialog", "Delete");
    assert_eq!(stored(config.path()), ["b"]);
    {
        let c = w.controller.lock().unwrap();
        assert!(!c.rig_settings_open());
        assert!(c.rig_menu_open());
    }
    assert_eq!(status(&w), RigStatus::NoneChosen);
    common::settle_slide();
    assert!(w.shows("b"));

    w.controller
        .lock()
        .unwrap()
        .select_rig_profile("b")
        .unwrap();
    w.controller.lock().unwrap().open_rig_settings();
    w.pump();
    // The overlay fades in again from fully gone.
    common::settle_slide();
    press_in(&w, "FFRigOverlay", "Delete");
    press_in(&w, "FFDialog", "Delete");
    assert!(stored(config.path()).is_empty());
    common::settle_slide();
    assert!(w.shows("No saved profiles yet"));
}

#[test]
fn capture_rig_travel_caption_shows_only_while_the_connected_axis_reports_none() {
    const CAPTION: &str = "Rail travel unknown";
    let config = TempDir::new().unwrap();
    save_simulator(config.path(), "sim", "");
    save_simulator(config.path(), "sim-notravel", "report_travel = false");
    let w = window(config.path());
    // The Settings tab's caption as the controller states it and the window draws it.
    let caption = |w: &Headless| {
        w.pump();
        let view = w.controller.lock().unwrap().live_settings_view();
        let stated = view.expect("the Live stack tab is open").step_caption;
        let stated = stated.map_or_else(String::new, |line| focusforge_gui::texts::english(&line));
        assert_eq!(
            w.app.global::<Shell>().get_live_settings().step_caption,
            stated.as_str()
        );
        stated
    };

    w.controller
        .lock()
        .unwrap()
        .select_rig_profile("sim-notravel")
        .unwrap();
    assert_eq!(caption(&w), "", "not connected");
    connect(&w);
    assert_eq!(caption(&w), CAPTION);
    w.press("Disconnect");
    settle(&w);
    assert_eq!(status(&w), RigStatus::NotConnected);
    assert_eq!(caption(&w), "", "disconnected");

    w.controller
        .lock()
        .unwrap()
        .select_rig_profile("sim")
        .unwrap();
    connect(&w);
    assert_eq!(caption(&w), "", "travel reported");
}

#[test]
fn capture_rig_escape_dismisses_the_delete_confirmation_without_deleting() {
    let config = TempDir::new().unwrap();
    save_simulator(config.path(), "a", "");
    let w = overlay(config.path(), "a");
    press_in(&w, "FFRigOverlay", "Delete");
    assert!(w.controller.lock().unwrap().rig_delete_asked());

    tap(&w, Key::Escape, false);
    {
        let c = w.controller.lock().unwrap();
        assert!(!c.rig_delete_asked());
        assert!(c.rig_settings_open());
    }
    assert_eq!(stored(config.path()), ["a"]);
    tap(&w, Key::Escape, false);
    assert!(!w.controller.lock().unwrap().rig_settings_open());
}

/// A window on a new profile with `rail` chosen, nothing saved or opened.
fn new_profile(config: &Path, name: &str, rail: &str) -> Headless {
    let w = window(config);
    w.controller.lock().unwrap().open_new_rig_profile();
    edit(&w, |e| {
        e.edit_name(name);
        e.choose_kind(Column::Rail, Some(rail));
    });
    common::settle_slide();
    w
}

fn frames_folder() -> String {
    common::workspace_root()
        .join("fixtures/mantis-64/frames")
        .display()
        .to_string()
}

#[test]
fn capture_rig_editor_a_folder_setting_shows_a_chooser_button_beside_its_field() {
    let config = TempDir::new().unwrap();
    let w = window(config.path());
    w.controller.lock().unwrap().open_new_rig_profile();
    w.pump();
    assert_eq!(
        buttons(&w, "Choose folder"),
        0,
        "no kind chosen, no folder row"
    );

    edit(&w, |e| e.choose_kind(Column::Rail, Some("simulator")));
    common::settle_slide();
    assert!(field(&w, "backend", "frames").folder);
    let others = ["backend", "trigger", "frames"].map(|name| {
        column(&w, name)
            .fields
            .iter()
            .filter(|f| f.id != "frames" && f.folder)
            .count()
    });
    assert_eq!(others, [0, 0, 0]);
    assert_eq!(buttons(&w, "Choose folder"), 1);
}

// tier: synthetic; layer: GUI view
#[test]
fn capture_rig_editor_words_follow_the_language() {
    let config = TempDir::new().unwrap();
    let w = window(config.path());
    focusforge_gui::window_language::apply(Some("qps"));
    w.controller.lock().unwrap().open_new_rig_profile();
    w.pump();
    let title = || w.app.global::<Shell>().get_rig_editor().title.to_string();
    let mut shown = vec![
        (title(), "New profile"),
        (footer(&w), "Profile name is missing"),
        (column(&w, "backend").title.to_string(), "Rail"),
        (
            column(&w, "backend").placeholder.to_string(),
            "Choose a rail",
        ),
        (column(&w, "trigger").title.to_string(), "Trigger"),
        (column(&w, "frames").title.to_string(), "Frames"),
        (
            column(&w, "trigger").hint.to_string(),
            "Trigger can be set once the rail is complete.",
        ),
        (
            column(&w, "frames").hint.to_string(),
            "Frames can be set once the trigger is complete.",
        ),
    ];
    edit(&w, |e| e.edit_name("fresh"));
    shown.push((footer(&w), "Rail is missing"));
    edit(&w, |e| e.choose_kind(Column::Rail, Some("simulator")));
    shown.extend([
        (
            field(&w, "backend", "prerun_mm").heading.to_string(),
            "Movement",
        ),
        (
            column(&w, "trigger").kind_label.to_string(),
            "From the rail",
        ),
    ]);
    focusforge_gui::window_language::apply(Some("en"));
    let untranslated: Vec<_> = shown
        .into_iter()
        .filter(|(shown, english)| shown.is_empty() || shown == english)
        .collect();
    assert!(untranslated.is_empty(), "{untranslated:?}");
}

#[test]
fn capture_rig_editor_greys_later_columns_until_the_earlier_one_is_filled() {
    let config = TempDir::new().unwrap();
    let w = window(config.path());
    w.controller.lock().unwrap().open_new_rig_profile();
    w.pump();
    assert_eq!(footer(&w), "Profile name is missing");

    edit(&w, |e| e.edit_name("fresh"));
    edit(&w, |e| e.choose_kind(Column::Rail, Some("simulator")));
    let frames = field(&w, "backend", "frames");
    assert!(frames.required);
    let (backend, trigger, frames_column) = (
        column(&w, "backend"),
        column(&w, "trigger"),
        column(&w, "frames"),
    );
    assert!(backend.enabled && !trigger.enabled && !frames_column.enabled);
    assert_eq!(
        [&backend.badge, &trigger.badge, &frames_column.badge].map(|b| b.as_str()),
        ["missing", "waiting", "waiting"]
    );
    assert_eq!(footer(&w), format!("{} is missing", frames.label));
    assert_eq!(button_enabled(&w, "Save"), Some(false));

    edit(&w, |e| {
        e.edit_field(Column::Rail, "frames", &frames_folder())
    });
    assert_eq!(
        ["backend", "trigger", "frames"].map(|c| column(&w, c).badge.to_string()),
        ["filled"; 3]
    );
    assert!(
        column(&w, "frames").enabled,
        "From the rail counts as filled"
    );
    assert_eq!(footer(&w), "");
    assert_eq!(button_enabled(&w, "Save"), Some(true));
}

type Box4 = (f32, f32, f32, f32);

/// Each column's round badge and flat title, with the column's own box.
fn headers(w: &Headless) -> Vec<(Box4, Box4, Box4)> {
    // The query repeats the three columns; the first three are the set.
    let columns: Vec<_> = of_type(w, "RigColumn").into_iter().take(3).collect();
    assert_eq!(
        columns
            .iter()
            .map(|c| bounds(c).0 as i32)
            .collect::<std::collections::BTreeSet<_>>()
            .len(),
        3,
        "three columns"
    );
    columns
        .iter()
        .map(|column| {
            let badge = bounds(
                &column
                    .query_descendants()
                    .match_predicate(|e| e.type_name().as_deref() == Some("FFBadge"))
                    .find_first()
                    .expect("a column has its badge"),
            );
            let title = column
                .query_descendants()
                .match_predicate(|e| e.type_name().as_deref() == Some("FFSectionHeading"))
                .find_all()
                .iter()
                .map(bounds)
                .find(|title| {
                    (title.1 + title.3) / 2.0 > badge.1 && (title.1 + title.3) / 2.0 < badge.3
                })
                .expect("a column's title sits beside its badge");
            (badge, title, bounds(column))
        })
        .collect()
}

#[test]
fn capture_rig_editor_column_badge_is_round_and_the_title_starts_beside_it() {
    let config = TempDir::new().unwrap();
    let w = window(config.path());
    w.controller.lock().unwrap().open_new_rig_profile();
    w.pump();
    common::settle_slide();
    let states = [
        ("no rail", ["missing", "waiting", "waiting"]),
        ("a filled rail", ["filled"; 3]),
    ];
    for (state, badges) in states {
        if state == "a filled rail" {
            edit(&w, |e| {
                e.choose_kind(Column::Rail, Some("simulator"));
                e.edit_field(Column::Rail, "frames", &frames_folder());
            });
            common::settle_slide();
        }
        assert_eq!(
            ["backend", "trigger", "frames"].map(|c| column(&w, c).badge.to_string()),
            badges,
            "{state}"
        );
        for (badge, title, column_box) in headers(&w) {
            assert_eq!(
                (badge.2 - badge.0, badge.3 - badge.1),
                (18.0, 18.0),
                "{state}: the badge is 18 x 18"
            );
            assert_eq!(
                title.0,
                badge.2 + 8.0,
                "{state}: the title starts 8 px after the badge"
            );
            assert!(
                title.2 <= column_box.2,
                "{state}: the title ends inside its column"
            );
        }
    }
}

#[test]
fn capture_rig_editor_new_profile_shows_a_rail_placeholder_and_no_fields_until_a_rail_is_chosen() {
    let config = TempDir::new().unwrap();
    let w = window(config.path());
    w.controller.lock().unwrap().open_new_rig_profile();
    w.pump();
    let rail = column(&w, "backend");
    assert_eq!(rail.placeholder, "Choose a rail");
    assert_eq!(rail.kind_label, "");
    assert_eq!(rail.fields.row_count(), 0, "no Movement before a rail");

    edit(&w, |e| e.choose_kind(Column::Rail, Some("simulator")));
    assert_eq!(column(&w, "backend").placeholder, "");
    assert_eq!(field(&w, "backend", "prerun_mm").heading, "Movement");
    for name in ["trigger", "frames"] {
        assert_eq!(column(&w, name).placeholder, "", "{name}");
    }
}

#[test]
fn capture_rig_editor_locked_columns_show_a_hint_and_take_no_input() {
    let config = TempDir::new().unwrap();
    let w = window(config.path());
    w.controller.lock().unwrap().open_new_rig_profile();
    w.pump();
    common::settle_slide();
    assert!(
        of_type(&w, "FFDisabledScrim").is_empty(),
        "no scrim over a column"
    );
    assert_eq!(
        column(&w, "trigger").hint,
        "Trigger can be set once the rail is complete."
    );
    assert_eq!(
        column(&w, "frames").hint,
        "Frames can be set once the trigger is complete."
    );
    let menu_of = |index: usize| {
        let menu = of_type(&w, "RigColumn")
            .remove(index)
            .query_descendants()
            .match_predicate(|e| e.type_name().as_deref() == Some("FFMenu"))
            .find_first()
            .expect("a column has its kind menu");
        common::element_center(&menu)
    };
    let open_menu = |w: &Headless| w.app.global::<Shell>().get_rig_editor().open_menu;
    w.click_at(menu_of(1));
    w.pump();
    assert_eq!(open_menu(&w), "", "the locked Trigger menu takes no click");
    w.click_at(menu_of(0));
    w.pump();
    assert_eq!(open_menu(&w), "backend", "the Rail menu, unlocked, opens");

    edit(&w, |e| {
        e.choose_kind(Column::Rail, Some("simulator"));
        e.edit_field(Column::Rail, "frames", &frames_folder());
    });
    for name in ["trigger", "frames"] {
        assert_eq!(column(&w, name).hint, "", "{name} unlocked");
    }
}

#[cfg(feature = "capture-ccapi")]
#[test]
fn capture_rig_editor_a_camera_trigger_without_its_host_greys_frames() {
    let config = TempDir::new().unwrap();
    let w = new_profile(config.path(), "cam", "simulator");
    edit(&w, |e| {
        e.edit_field(Column::Rail, "frames", &frames_folder())
    });
    edit(&w, |e| e.choose_kind(Column::Trigger, Some("ccapi")));

    let host = field(&w, "trigger", "host");
    assert!(host.required && host.text.is_empty());
    assert!(!column(&w, "frames").enabled);
    assert_eq!(column(&w, "frames").badge, "waiting");
    assert_eq!(footer(&w), format!("{} is missing", host.label));
    assert_eq!(button_enabled(&w, "Save"), Some(false));

    // The core rows follow `https`; no connection is made.
    assert_eq!(field(&w, "trigger", "port").text, "443");
    assert_eq!(field(&w, "trigger", "https").control, "toggle");
    w.app.global::<Shell>().invoke_rig_field_edited(
        "trigger".into(),
        "https".into(),
        "false".into(),
    );
    w.pump();
    assert_eq!(field(&w, "trigger", "port").text, "8080");
    assert!(!field(&w, "trigger", "https").on);

    w.app.global::<Shell>().invoke_rig_field_edited(
        "trigger".into(),
        "host".into(),
        "192.168.1.42".into(),
    );
    w.pump();
    assert!(column(&w, "frames").enabled);
    assert_eq!(button_enabled(&w, "Save"), Some(true));
    assert!(!w.controller.lock().unwrap().rig().busy());
}

#[cfg(feature = "capture-grbl")]
#[test]
fn capture_rig_editor_grbl_has_segmented_enums_and_refuses_an_empty_port() {
    let config = TempDir::new().unwrap();
    let w = new_profile(config.path(), "mill", "grbl");

    let port = field(&w, "backend", "port");
    assert!(port.required && !port.error.is_empty(), "{}", port.error);
    assert!(w.shows(&port.error));
    assert_eq!(button_enabled(&w, "Save"), Some(false));
    assert!(!column(&w, "trigger").enabled);

    for (name, id) in [("backend", "axis"), ("trigger", "trigger_output")] {
        let f = field(&w, name, id);
        assert_eq!(f.control, "enum", "{id}");
        assert!(f.segments.row_count() >= 3, "{id}");
        assert!(!f.selected.is_empty(), "{id}: a variant is selected");
    }
    let output = field(&w, "trigger", "trigger_output");
    assert_eq!(output.selected, output.segment_ids.row_data(0).unwrap());
    // A segment id picks its variant.
    let other = field(&w, "backend", "axis")
        .segment_ids
        .row_data(1)
        .unwrap();
    w.app
        .global::<Shell>()
        .invoke_rig_field_edited("backend".into(), "axis".into(), other.clone());
    w.pump();
    assert_eq!(field(&w, "backend", "axis").selected, other);

    // An added key the kind describes is its typed control with a remove button.
    w.app
        .global::<Shell>()
        .invoke_rig_row_added("backend".into());
    w.app.global::<Shell>().invoke_rig_row_edited(
        "backend".into(),
        0,
        "home_on_connect".into(),
        "".into(),
    );
    w.pump();
    let home = field(&w, "backend", "home_on_connect");
    assert_eq!((home.control.as_str(), home.removable), ("toggle", true));
    assert_eq!(column(&w, "backend").rows.row_count(), 0);
    w.press(&format!("Remove {}", home.label));
    assert!(
        column(&w, "backend")
            .fields
            .iter()
            .all(|f| f.id != "home_on_connect")
    );
}

#[test]
fn capture_rig_editor_add_setting_types_a_described_key_and_leaves_others_free() {
    let config = TempDir::new().unwrap();
    let w = new_profile(config.path(), "free", "simulator");
    edit(&w, |e| {
        e.edit_field(Column::Rail, "frames", &frames_folder())
    });
    let add = |index: i32, key: &str, text: &str| {
        w.app
            .global::<Shell>()
            .invoke_rig_row_added("backend".into());
        w.app.global::<Shell>().invoke_rig_row_edited(
            "backend".into(),
            index,
            key.into(),
            text.into(),
        );
        w.pump();
    };

    add(0, "nonesuch", "1");
    let rows = column(&w, "backend").rows;
    let refused = rows.row_data(0).expect("the unknown key stays a free row");
    assert!(
        refused.error.contains("unknown setting; known:"),
        "{}",
        refused.error
    );
    assert!(w.shows(&refused.error));
    assert_eq!(button_enabled(&w, "Save"), Some(false));

    add(1, "frames_span_mm", "[1, 3]");
    let rows = column(&w, "backend").rows;
    let span = rows.row_data(1).expect("the span stays a free row");
    assert_eq!(span.error, "");
    w.app
        .global::<Shell>()
        .invoke_rig_row_removed("backend".into(), 0);
    w.pump();
    assert_eq!(button_enabled(&w, "Save"), Some(true));
    press_in(&w, "FFRigOverlay", "Save");
    let loaded = profile::load(&profile_dir(config.path()), "free").unwrap();
    let array: toml::Value = toml::from_str("v = [1, 3]")
        .map(|t: toml::Table| t["v"].clone())
        .unwrap();
    assert_eq!(loaded.backend_settings["frames_span_mm"], array);
}

#[test]
fn capture_rig_editor_rename_keeps_the_chosen_connected_profile() {
    let config = TempDir::new().unwrap();
    save_simulator(config.path(), "sim", "");
    save_simulator(config.path(), "other", "");
    let w = window(config.path());
    w.controller
        .lock()
        .unwrap()
        .select_rig_profile("sim")
        .unwrap();
    connect(&w);
    w.controller.lock().unwrap().open_rig_settings();
    w.pump();
    common::settle_slide();

    w.app
        .global::<Shell>()
        .invoke_rig_name_edited("other".into());
    w.pump();
    let taken = w
        .app
        .global::<Shell>()
        .get_rig_editor()
        .name_error
        .to_string();
    assert_eq!(taken, "Name already used");
    assert!(w.shows(&taken));
    assert_eq!(button_enabled(&w, "Save"), Some(false));

    w.app
        .global::<Shell>()
        .invoke_rig_name_edited("renamed".into());
    w.pump();
    assert_eq!(w.app.global::<Shell>().get_rig_editor().name_error, "");
    press_in(&w, "FFRigOverlay", "Save");
    assert_eq!(stored(config.path()), ["other", "renamed"]);
    assert_eq!(status(&w), RigStatus::Connected, "a rename keeps the rig");
    assert_eq!(
        w.controller.lock().unwrap().rig().view().name,
        Text::plain("renamed")
    );
}

/// A profile name longer than the profile name field scrolls with the cursor:
/// the cursor at the end stays 4 px inside the field's right edge, and at the
/// start the name shows from its first letter.
#[test]
fn rig_profile_name_field_scrolls_to_keep_the_cursor_visible() {
    let config = TempDir::new().unwrap();
    save_simulator(config.path(), "sim", "");
    let w = overlay(config.path(), "sim");
    common::settle_slide();
    let name_field = || {
        of_type(&w, "FFTextField")
            .into_iter()
            .min_by(|a, b| a.absolute_position().y.total_cmp(&b.absolute_position().y))
            .expect("the overlay shows the profile name field")
    };
    w.click(&name_field());
    common::assert_field_follows_cursor(&w.app, &name_field);
}

#[test]
fn capture_rig_editor_a_connection_change_disconnects_and_a_mechanics_edit_does_not() {
    let config = TempDir::new().unwrap();
    save_simulator(config.path(), "sim", "");
    let w = window(config.path());
    w.controller
        .lock()
        .unwrap()
        .select_rig_profile("sim")
        .unwrap();
    connect(&w);
    let save_after = |change: &dyn Fn(&mut RigEditor)| {
        w.controller.lock().unwrap().open_rig_settings();
        edit(&w, change);
        common::settle_slide();
        press_in(&w, "FFRigOverlay", "Save");
        settle(&w);
    };

    save_after(&|e| e.edit_field(Column::Rail, "jog_step_um", "40"));
    assert_eq!(status(&w), RigStatus::NotConnected, "a MOVEMENT value");
    assert_eq!(button_enabled(&w, "Connect"), Some(true));
    connect(&w);

    save_after(&|e| {
        let index = e.rows(Column::Rail).len();
        e.add_row(Column::Rail);
        e.edit_row(Column::Rail, index, "report_travel", "false");
    });
    assert_eq!(
        status(&w),
        RigStatus::NotConnected,
        "a rail setting changed"
    );
    assert_eq!(
        w.controller.lock().unwrap().rig().view().name,
        Text::plain("sim")
    );
    assert_eq!(button_enabled(&w, "Connect"), Some(true));
    assert_eq!(button_enabled(&w, "Disconnect"), None);
}

#[test]
fn capture_rig_editor_has_no_profile_menu_and_no_connect_button() {
    let config = TempDir::new().unwrap();
    save_simulator(config.path(), "sim", "");
    let w = overlay(config.path(), "sim");
    common::settle_slide();
    let frame = of_type(&w, "FFRigOverlay").remove(0);
    for gone in ["Profile", "Connect", "Disconnect", "Retry connection"] {
        assert!(
            frame
                .query_descendants()
                .match_accessible_label(gone)
                .find_first()
                .is_none(),
            "the overlay has no {gone}"
        );
    }
    // The header button and the popover's profile list stay.
    assert_eq!(buttons(&w, "Connect"), 1);
    assert_eq!(buttons(&w, "Test connection"), 1);
}

/// A device answer: `listed` in order, `automatic` marking one of them.
fn listing(listed: &[&str], automatic: Option<&str>, reason: Option<&str>) -> DeviceList {
    DeviceList {
        devices: listed
            .iter()
            .map(|value| FoundDevice {
                value: value.to_string(),
                detail: "0403:6001 \u{b7} FT232R".to_string(),
                automatic: automatic == Some(*value),
            })
            .collect(),
        reason: reason.map(str::to_string),
    }
}

/// A lister that answers whatever `answer` holds when it is asked.
fn answering(answer: &Arc<Mutex<DeviceList>>) -> DeviceLister {
    let answer = Arc::clone(answer);
    Arc::new(move |_, _, _| Ok(answer.lock().unwrap().clone()))
}

/// A window whose device search answers through `lister`, with the overlay
/// open on profile `name`.
fn device_overlay(config: &Path, name: &str, lister: DeviceLister) -> Headless {
    let w = window(config);
    w.controller.lock().unwrap().set_device_lister(lister);
    open_overlay(&w, name);
    w
}

fn search_ends(w: &Headless) {
    wait_for(w, "the device search", |c| !c.rig().searching());
}

#[cfg(feature = "capture-wemacro")]
#[test]
fn capture_rig_editor_device_auto_switch_and_disabled_field() {
    let config = TempDir::new().unwrap();
    save_profile(config.path(), "usb", "wemacro", "", None);
    save_profile(
        config.path(),
        "usb-set",
        "wemacro",
        "port = \"/dev/ttyUSB9\"",
        None,
    );
    let answer = Arc::new(Mutex::new(listing(
        &["/dev/ttyUSB0"],
        Some("/dev/ttyUSB0"),
        None,
    )));

    // An absent key opens with Auto on: the disabled field reads the device
    // the listing marks, and there is no search button.
    let w = device_overlay(config.path(), "usb", answering(&answer));
    search_ends(&w);
    let port = field(&w, "backend", "port");
    assert!(port.has_auto && port.auto);
    assert_eq!(port.text, "/dev/ttyUSB0 (automatic)");
    assert_eq!((port.note.as_str(), port.search), ("", false));
    assert_eq!(buttons(&w, "Auto Port"), 1);
    assert_eq!(buttons(&w, "Search devices"), 0);

    // Off, the field is the user's and empty: missing, Save greyed.
    w.press("Auto Port");
    let port = field(&w, "backend", "port");
    assert!(port.has_auto && !port.auto && port.search);
    assert_eq!(port.text, "");
    assert_eq!(footer(&w), "Port is missing");
    assert_eq!(button_enabled(&w, "Save"), Some(false));
    assert_eq!(buttons(&w, "Search devices"), 1);

    // On again it lists again; with no device marked the field says
    // Automatic and the listing's reason sits under it.
    let reason = "several controllers found (/dev/ttyUSB0, /dev/ttyUSB1); set `port` to one";
    *answer.lock().unwrap() = listing(&["/dev/ttyUSB0", "/dev/ttyUSB1"], None, Some(reason));
    w.press("Auto Port");
    search_ends(&w);
    let port = field(&w, "backend", "port");
    assert!(port.auto);
    assert_eq!(port.text, "Automatic");
    let line = "Several rails found. Turn Auto off to pick one.";
    assert_eq!((port.note.as_str(), port.note_failed), (line, false));

    // A stored key opens with Auto off; Auto on and Save drop the key.
    let w = device_overlay(config.path(), "usb-set", answering(&answer));
    let port = field(&w, "backend", "port");
    assert!(port.has_auto && !port.auto && port.search);
    assert_eq!(port.text, "/dev/ttyUSB9");
    w.press("Auto Port");
    search_ends(&w);
    w.press("Save");
    let saved = profile::load(&profile_dir(config.path()), "usb-set").unwrap();
    assert!(!saved.backend_settings.contains_key("port"));
}

// tier: synthetic; layer: GUI view
#[cfg(all(feature = "capture-wemacro", feature = "capture-grbl"))]
#[test]
fn capture_rig_field_names_wrap_the_frame_word_only() {
    let config = TempDir::new().unwrap();
    save_profile(config.path(), "usb", "wemacro", "", None);
    let answer = Arc::new(Mutex::new(listing(&[], None, None)));
    let auto = device_overlay(config.path(), "usb", answering(&answer));
    search_ends(&auto);
    let port = field(&auto, "backend", "port").label;

    let removable = new_profile(config.path(), "mill", "grbl");
    let shell = removable.app.global::<Shell>();
    shell.invoke_rig_row_added("backend".into());
    shell.invoke_rig_row_edited("backend".into(), 0, "home_on_connect".into(), "".into());
    removable.pump();
    let home = field(&removable, "backend", "home_on_connect").label;

    assert_eq!(buttons(&auto, &format!("Auto {port}")), 1);
    assert_eq!(buttons(&removable, &format!("Remove {home}")), 1);

    // The pseudo-language accents the frame word and pads the end, around the
    // label as the field shows it.
    focusforge_gui::window_language::apply(Some("qps"));
    auto.pump();
    removable.pump();
    let port = field(&auto, "backend", "port").label;
    let home = field(&removable, "backend", "home_on_connect").label;
    assert_eq!(buttons(&auto, &format!("Áúţó {port} ~~")), 1);
    assert_eq!(buttons(&removable, &format!("Ŕémóvé {home} ~~~")), 1);
    focusforge_gui::window_language::apply(Some("en"));
}

#[cfg(feature = "capture-wemacro")]
#[test]
fn capture_rig_editor_device_search_dialog_chooses_or_cancels() {
    let config = TempDir::new().unwrap();
    save_profile(
        config.path(),
        "usb-set",
        "wemacro",
        "port = \"/dev/ttyUSB9\"",
        None,
    );
    let answer = Arc::new(Mutex::new(listing(
        &["/dev/ttyUSB0", "/dev/ttyUSB1"],
        Some("/dev/ttyUSB0"),
        None,
    )));
    let w = device_overlay(config.path(), "usb-set", answering(&answer));
    let strings = |model: slint::ModelRc<slint::SharedString>| -> Vec<String> {
        model.iter().map(|text| text.to_string()).collect()
    };
    let open_dialog = |w: &Headless| {
        w.press("Search devices");
        wait_for(w, "the dialog", |c| c.rig().device_choice().is_some());
    };
    let click_row = |w: &Headless, value: &str| {
        let row = of_type(w, "FFDeviceChoice")
            .remove(0)
            .query_descendants()
            .match_accessible_label(value)
            .find_first()
            .unwrap_or_else(|| panic!("the dialog lists {value}"));
        w.click(&row);
    };

    // The listing's devices, each with its detail, the automatic one marked
    // and highlighted: the field's own value is not among them.
    assert!(!w.app.global::<Shell>().get_device_choice_open());
    open_dialog(&w);
    assert!(w.app.global::<Shell>().get_device_choice_open());
    assert_eq!(
        strings(w.app.global::<Shell>().get_device_choice_titles()),
        ["/dev/ttyUSB0", "/dev/ttyUSB1"]
    );
    assert_eq!(
        strings(w.app.global::<Shell>().get_device_choice_notes()),
        ["0403:6001 · FT232R · automatic", "0403:6001 · FT232R"]
    );
    assert_eq!(
        w.app.global::<Shell>().get_device_choice_selected(),
        "/dev/ttyUSB0"
    );

    // A click on the dialog's row highlights it, and its Choose, drawn over
    // the overlay, writes it into the field and closes the dialog.
    click_row(&w, "/dev/ttyUSB1");
    assert_eq!(
        w.app.global::<Shell>().get_device_choice_selected(),
        "/dev/ttyUSB1"
    );
    press_in(&w, "FFDeviceChoice", "Choose");
    assert!(!w.app.global::<Shell>().get_device_choice_open());
    assert_eq!(field(&w, "backend", "port").text, "/dev/ttyUSB1");

    // Cancel closes it and writes nothing, whatever was highlighted.
    open_dialog(&w);
    assert_eq!(
        w.app.global::<Shell>().get_device_choice_selected(),
        "/dev/ttyUSB1"
    );
    click_row(&w, "/dev/ttyUSB0");
    press_in(&w, "FFDeviceChoice", "Cancel");
    assert!(!w.app.global::<Shell>().get_device_choice_open());
    assert_eq!(field(&w, "backend", "port").text, "/dev/ttyUSB1");
}

/// The window's height in `tests/common`'s `headless`.
#[cfg(feature = "capture-wemacro")]
const WINDOW_HEIGHT: f32 = 900.0;

#[cfg(feature = "capture-wemacro")]
#[test]
fn capture_rig_editor_device_dialog_with_many_devices_stays_inside_the_window() {
    let config = TempDir::new().unwrap();
    save_profile(
        config.path(),
        "usb-set",
        "wemacro",
        "port = \"/dev/ttyUSB9\"",
        None,
    );
    let values: Vec<String> = (1..=30).map(|n| format!("/dev/ttyUSB{n}")).collect();
    let values: Vec<&str> = values.iter().map(String::as_str).collect();
    let answer = Arc::new(Mutex::new(listing(&values, None, Some("several found"))));
    let w = device_overlay(config.path(), "usb-set", answering(&answer));
    // The dialog's list with `rows` devices: its top and bottom edge.
    let list_edges = |rows: usize| {
        *answer.lock().unwrap() = listing(&values[..rows], None, Some("several found"));
        w.press("Search devices");
        wait_for(&w, "the dialog", |c| c.rig().device_choice().is_some());
        let list = of_type(&w, "FFDeviceChoice")
            .remove(0)
            .query_descendants()
            .match_predicate(|e| e.type_name().as_deref() == Some("FFMenuList"))
            .find_first()
            .expect("the dialog holds its list");
        let (_, top, _, bottom) = bounds(&list);
        press_in(&w, "FFDeviceChoice", "Cancel");
        (top, bottom)
    };

    // A few rows show whole, each taking one row height more.
    let (top2, bottom2) = list_edges(2);
    let (top3, bottom3) = list_edges(3);
    assert_eq!((bottom3 - top3) - (bottom2 - top2), 44.0);

    // Many rows stop at the window and scroll inside it.
    let (top, bottom) = list_edges(30);
    assert!(top >= 0.0 && bottom <= WINDOW_HEIGHT, "{top}..{bottom}");
    assert!(
        bottom - top < 30.0 * 44.0,
        "the list shows a part of its rows"
    );
}

#[cfg(feature = "capture-wemacro")]
#[test]
fn capture_rig_editor_device_the_spinner_button_stops_the_search() {
    let config = TempDir::new().unwrap();
    save_profile(
        config.path(),
        "usb-set",
        "wemacro",
        "port = \"/dev/ttyUSB9\"",
        None,
    );
    let stopped = Arc::new(AtomicBool::new(false));
    let reason = "the search was stopped before a WeMacro controller showed up";
    let lister: DeviceLister = {
        let stopped = Arc::clone(&stopped);
        Arc::new(move |_, _, stop| {
            while !stop.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(2));
            }
            stopped.store(true, Ordering::SeqCst);
            Ok(DeviceList {
                devices: Vec::new(),
                reason: Some(reason.to_string()),
            })
        })
    };
    let w = device_overlay(config.path(), "usb-set", lister);
    assert_eq!(buttons(&w, "Search devices"), 1);
    assert_eq!(buttons(&w, "Stop search"), 0);

    // Running, the search button is a spinner named Stop search.
    w.press("Search devices");
    assert!(field(&w, "backend", "port").searching);
    assert_eq!(buttons(&w, "Stop search"), 1);
    assert_eq!(buttons(&w, "Search devices"), 0);
    assert!(!stopped.load(Ordering::SeqCst));

    // Pressed, it raises the flag the lister watches; what the lister then
    // answers shows under the field and the button is a search button again.
    w.press("Stop search");
    search_ends(&w);
    assert!(stopped.load(Ordering::SeqCst));
    let port = field(&w, "backend", "port");
    assert!(!port.searching);
    assert_eq!(
        (port.note.as_str(), port.note_failed),
        ("Search stopped.", false)
    );
    assert_eq!(buttons(&w, "Search devices"), 1);
    assert_eq!(buttons(&w, "Stop search"), 0);
    assert!(!w.app.global::<Shell>().get_device_choice_open());
}

#[cfg(all(feature = "capture-grbl", feature = "capture-ccapi"))]
#[test]
fn capture_rig_editor_device_rows_by_kind() {
    let config = TempDir::new().unwrap();
    save_profile(
        config.path(),
        "mill",
        "grbl",
        "port = \"/dev/ttyACM0\"",
        None,
    );
    save_profile(
        config.path(),
        "cam",
        "simulator",
        &format!("frames = {:?}", frames_folder()),
        Some("ccapi"),
    );
    let answer = Arc::new(Mutex::new(listing(&[], None, None)));

    // A GRBL port has the search button and no Auto switch, and lists nothing
    // on its own.
    let w = device_overlay(config.path(), "mill", answering(&answer));
    let port = field(&w, "backend", "port");
    assert!(!port.has_auto && !port.auto && port.search);
    assert_eq!(port.text, "/dev/ttyACM0");
    assert_eq!(buttons(&w, "Search devices"), 1);
    assert_eq!(buttons(&w, "Auto Port"), 0);
    assert!(!w.controller.lock().unwrap().rig().searching());

    // A CCAPI host has neither.
    let w = device_overlay(config.path(), "cam", answering(&answer));
    let host = field(&w, "trigger", "host");
    assert!(!host.has_auto && !host.search);
    assert_eq!(buttons(&w, "Search devices"), 0);
    assert_eq!(buttons(&w, "Auto Host"), 0);
}

/// Switches the window to the pseudo-language and pushes the state again.
fn show_pseudo_language(w: &Headless) {
    slint::select_bundled_translation("qps").expect("the window bundles qps");
    w.pump();
}

fn strings(model: slint::ModelRc<slint::SharedString>) -> Vec<String> {
    model.iter().map(String::from).collect()
}

// tier: synthetic; layer: GUI controller
#[cfg(feature = "capture-grbl")]
#[test]
fn choice_selection_reports_the_variant_id_in_a_rig_field() {
    let config = TempDir::new().unwrap();
    let w = new_profile(config.path(), "mill", "grbl");
    edit(&w, |e| {
        e.edit_field(Column::Rail, "port", "/dev/ttyACM0");
    });
    show_pseudo_language(&w);

    w.press("Çóóļáñţ ~~~");

    assert_eq!(field(&w, "trigger", "trigger_output").selected, "coolant");
}

// tier: synthetic; layer: GUI view
#[cfg(all(feature = "capture-grbl", feature = "capture-process"))]
#[test]
fn capture_fields_show_the_looked_up_label() {
    let config = TempDir::new().unwrap();
    let label_and_unit = |w: &Headless, column: &str, id: &str| {
        let f = field(w, column, id);
        (f.label.to_string(), f.unit.to_string())
    };
    let pair = |label: &str, unit: &str| (label.to_string(), unit.to_string());

    // The rig editor: the mechanics, and a kind's own settings.
    let w = new_profile(config.path(), "mill", "grbl");
    show_pseudo_language(&w);
    assert_eq!(
        label_and_unit(&w, "backend", "jog_step_um"),
        pair("Çóáŕšé šţép ~~~~ ~", "µm")
    );
    assert_eq!(label_and_unit(&w, "backend", "port"), pair("Póŕţ ~~", ""));
    assert_eq!(
        strings(field(&w, "backend", "axis").segments),
        ["X ~", "Ý ~", "Ž ~"]
    );
    drop(w);

    // A field a driver's settings file describes has no entry.
    let driver = config.path().join("driver.txt");
    std::fs::write(&driver, "not a program\n").unwrap();
    std::fs::write(
        config.path().join("driver.txt.settings.json"),
        r#"{ "name": "Test rail", "settings": [
            { "id": "gain", "label": "Gain (dB)", "help": "The gain.",
              "kind": { "kind": "float", "min": 0.0, "max": 10.0, "step": 0.1,
                        "logarithmic": false },
              "default": 1.0, "advanced": false } ] }"#,
    )
    .unwrap();
    let settings = format!("command = {:?}", driver.display().to_string());
    save_profile(config.path(), "proc", "process", &settings, None);
    let w = overlay(config.path(), "proc");
    show_pseudo_language(&w);
    assert_eq!(
        label_and_unit(&w, "backend", "command"),
        pair("Ďŕívéŕ pŕóĝŕám ~~~~ ~", "")
    );
    assert_eq!(label_and_unit(&w, "backend", "gain"), pair("Gain", "dB"));
    drop(w);

    // The live settings.
    save_simulator(config.path(), "sim", "turntable_degrees = [0, 360]");
    let w = connected_window(config.path());
    show_pseudo_language(&w);
    let live = w.app.global::<Shell>().get_live_settings();
    let timing: Vec<String> = live.timing.iter().map(|row| row.label.into()).collect();
    assert_eq!(
        timing,
        [
            "Ŵáíţ béfóŕé šĥóţ (š) ~~~~ ~~",
            "Ŵáíţ áfţéŕ šĥóţ (š) ~~~~ ~~",
            "Máx ŵáíţ fóŕ fŕámé (š) ~~~~ ~~~",
        ]
    );
    let turntable = [
        live.turntable.start.label,
        live.turntable.step.label,
        live.turntable.count.label,
    ];
    assert_eq!(turntable, ["Šţáŕţ ~~", "Šţép ~~", "Šţáçķš ~~"]);
    assert_eq!(live.reshoot_label, "Ŕé-šĥóóţ páššéš ~~~~ ~");
}
