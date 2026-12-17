// SPDX-License-Identifier: GPL-3.0-only

//! The Analytics overlay: its rows against a direct call of core's sharp-area
//! count, the count's off-thread life cycle driven through `AppController`,
//! and its button and open/close rules driven through a headless window.

use crate::common;
use focusforge_gui::Shell;
use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use focusforge_core::host;
use focusforge_core::io::open_frame_set;
use focusforge_core::params::ParamValues;
use focusforge_core::sharp_areas::{
    SharpAreas, count_sharp_areas, count_sharp_areas_reporting_with_backend,
};
use focusforge_core::tile::plan::DEFAULT_TILE_SIZE;
use focusforge_core::tile::{HostBudget, NoControl};
use focusforge_core::zmap::source_color;
use focusforge_gui::Theme;
use focusforge_gui::analytics::{
    AnalyticsRow, AnalyticsView, CountPriority, OverlapSegment, RowValue,
};
use focusforge_gui::input_map::Modifiers;
use focusforge_gui::texts::{Text, english};
use focusforge_gui::{AppController, AppWindow, ChromeKey, ShellMode};
use i_slint_backend_testing::{AccessibleRole, ElementHandle, ElementQuery, mock_elapsed_time};
use slint::platform::{Key, PointerEventButton, WindowEvent};
use slint::{ComponentHandle, Global, Model};

type SharedController = Arc<Mutex<AppController>>;

/// Long enough that the worker is still asleep when the test acts, short
/// enough that a test which joins it does not wait long.
const HOLD: Duration = Duration::from_millis(1500);

struct Rig {
    app: AppWindow,
    controller: SharedController,
    _installed: focusforge_gui::bridge::Installed,
}

fn rig_with(controller: AppController) -> Rig {
    common::init_window_backend();
    let app = AppWindow::new().unwrap();
    app.window().set_size(slint::PhysicalSize::new(1440, 900));
    app.window()
        .dispatch_event(WindowEvent::WindowActiveChanged(true));
    let controller = Arc::new(Mutex::new(controller));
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

    /// Pushes the controller's overlay state to the window, as the bridge
    /// does on the event loop this headless window does not run.
    fn pump(&self) {
        focusforge_gui::bridge::push_projects(&self.app, &self.controller);
        focusforge_gui::bridge::push_overlays(&self.app, &self.controller);
        common::republish_after_layout(&self.app, &self.controller);
        slint::platform::update_timers_and_animations();
    }

    fn click(&self, handle: &ElementHandle) {
        let (pos, size) = (handle.absolute_position(), handle.size());
        self.click_at(slint::LogicalPosition::new(
            pos.x + size.width / 2.0,
            pos.y + size.height / 2.0,
        ));
    }

    fn click_at(&self, position: slint::LogicalPosition) {
        self.event(WindowEvent::PointerMoved { position });
        self.event(WindowEvent::PointerPressed {
            position,
            button: PointerEventButton::Left,
        });
        self.event(WindowEvent::PointerReleased {
            position,
            button: PointerEventButton::Left,
        });
        self.pump();
    }

    fn button(&self, label: &str) -> ElementHandle {
        let mut found: Vec<_> = ElementQuery::from_root(&self.app)
            .match_accessible_role(AccessibleRole::Button)
            .find_all()
            .into_iter()
            .filter(|b| b.accessible_label().as_deref() == Some(label))
            .collect();
        assert_eq!(found.len(), 1, "exactly one button named {label:?}");
        found.remove(0)
    }

    fn press(&self, key: slint::SharedString) {
        self.event(WindowEvent::KeyPressed { text: key.clone() });
        self.event(WindowEvent::KeyReleased { text: key });
        self.pump();
    }

    fn escape(&self) {
        self.press(Key::Escape.into());
    }

    /// `key` pressed and released while Control is held.
    fn chord(&self, key: &str) {
        let control: slint::SharedString = Key::Control.into();
        self.event(WindowEvent::KeyPressed {
            text: control.clone(),
        });
        self.press(key.into());
        self.event(WindowEvent::KeyReleased { text: control });
        self.pump();
    }

    fn open(&self) -> bool {
        self.controller.lock().unwrap().analytics_open()
    }
}

/// `count_sharp_areas` over `paths` with the command line's defaults.
fn core_areas(paths: &[PathBuf]) -> SharpAreas {
    let set = open_frame_set(paths, HostBudget::host_derived(&host::snapshot()))
        .expect("the fixture frames open");
    let reader = set.reader.as_ref();
    count_sharp_areas(
        reader,
        reader.len(),
        reader.dimensions(),
        reader.frame(0).samples_per_pixel,
        &ParamValues::new(),
        DEFAULT_TILE_SIZE,
        &NoControl,
    )
    .expect("the fixture frames count")
}

fn core_counts(paths: &[PathBuf]) -> Vec<u32> {
    core_areas(paths).counts
}

fn fixture_frames(count: usize) -> Vec<PathBuf> {
    (0..count)
        .map(|i| common::fixture_frame("mantis-512", i))
        .collect()
}

/// Opens the overlay, waits out the worker and applies its result.
fn count_now(controller: &mut AppController) {
    controller
        .toggle_analytics()
        .expect("opening over a stack starts a count")
        .join()
        .expect("the count worker did not panic");
    controller.settle_analytics();
}

fn rows_of(controller: &AppController) -> Vec<AnalyticsRow> {
    match controller.analytics_view() {
        AnalyticsView::Rows(rows, _) => rows.clone(),
        other => panic!("expected rows, got {other:?}"),
    }
}

/// The overlap segments of a finished view.
fn segments_of(controller: &AppController) -> Vec<OverlapSegment> {
    match controller.analytics_view() {
        AnalyticsView::Rows(_, segments) => segments.clone(),
        other => panic!("expected rows, got {other:?}"),
    }
}

/// The rows of a counting view, which holds the stack's rows before the
/// count is done.
fn counting_rows_of(controller: &AppController) -> Vec<AnalyticsRow> {
    match controller.analytics_view() {
        AnalyticsView::Counting(rows) => rows.clone(),
        other => panic!("expected the counting view, got {other:?}"),
    }
}

/// How many `FFSpinner`s the Analytics overlay draws.
fn spinners(rig: &Rig) -> usize {
    ElementHandle::find_by_element_id(&rig.app, "AppWindow::analytics-overlay")
        .next()
        .expect("the window has the Analytics overlay")
        .query_descendants()
        .match_type_name("FFSpinner")
        .find_all()
        .len()
}

/// How many elements of the window carry exactly `text` as their label.
fn labelled(rig: &Rig, text: &str) -> usize {
    ElementHandle::find_by_accessible_label(&rig.app, text).count()
}

/// The value state the window holds for each row.
fn row_states(rig: &Rig) -> Vec<String> {
    rig.app
        .global::<Shell>()
        .get_analytics_rows()
        .iter()
        .map(|row| row.value_state.to_string())
        .collect()
}

/// Asserts `controller` shows `count` rows no count has reported for.
fn assert_pending(controller: &AppController, count: usize) {
    let rows = counting_rows_of(controller);
    assert_eq!(rows.len(), count);
    assert!(
        rows.iter()
            .all(|r| r.value == RowValue::Pending && r.count == 0 && r.fraction == 0.0),
        "{rows:?}"
    );
}

/// A tab over `count` frames named `00.tif`.. that are all copies of
/// `mantis-64` frame 0.
fn controller_with_identical_frames(name: &str, count: usize) -> AppController {
    let root = common::tree(&format!("{name}_frames"));
    for i in 0..count {
        std::fs::copy(
            common::fixture_frame("mantis-64", 0),
            root.join(format!("{i:02}.tif")),
        )
        .expect("fixture frame must copy");
    }
    let mut controller = AppController::new();
    assert!(matches!(
        common::open_and_settle(&mut controller, &[root]),
        focusforge_gui::OpenOutcome::Opened(_)
    ));
    controller.set_scratch_root_for_test(common::tree(&format!("{name}_scratch")));
    controller
}

#[test]
fn rows_match_the_core_counts() {
    for count in [8, 3] {
        let mut controller = common::controller_with_frames_from(
            "mantis-512",
            &format!("analytics_rows_{count}"),
            count,
        );
        count_now(&mut controller);
        let rows = rows_of(&controller);
        let expected = core_counts(&fixture_frames(count));
        let largest = *expected.iter().max().unwrap();
        if count == 8 {
            assert!(largest > 0, "the fixture gives the bars something to show");
        }

        assert_eq!(rows.len(), count);
        for (i, row) in rows.iter().enumerate() {
            let at = format!("row {i} of {count}");
            assert_eq!(row.value, RowValue::Final, "{at}: value");
            assert_eq!(row.count, expected[i], "{at}: count");
            assert_eq!(row.name, format!("{i:02}.tif"), "{at}: name");
            assert_eq!(row.chip, source_color(i as u16, count as u32), "{at}: chip");
            assert_eq!(
                row.fraction,
                expected[i] as f32 / largest as f32,
                "{at}: bar"
            );
        }

        // The window gets the same rows.
        let rig = rig_with(controller);
        rig.pump();
        assert_eq!(rig.app.global::<Shell>().get_analytics_state(), "rows");
        let model = rig.app.global::<Shell>().get_analytics_rows();
        assert_eq!(model.row_count(), count);
        for (i, row) in rows.iter().enumerate() {
            let shown = model.row_data(i).unwrap();
            assert_eq!(shown.name, row.name.as_str());
            assert_eq!(shown.count, row.count as i32);
            assert_eq!(shown.fraction, row.fraction);
            assert_eq!(
                shown.chip,
                slint::Color::from_rgb_u8(row.chip[0], row.chip[1], row.chip[2])
            );
        }
    }
}

#[test]
fn identical_frames_leave_every_bar_empty() {
    let mut controller = controller_with_identical_frames("analytics_identical", 3);
    count_now(&mut controller);
    let rows = rows_of(&controller);
    assert_eq!(rows.len(), 3);
    assert!(
        rows.iter().all(|r| r.count == 0 && r.fraction == 0.0),
        "{rows:?}"
    );
}

#[test]
fn no_position_no_mm_column() {
    let mut controller = common::controller_with_frames("analytics_mm", 3);
    count_now(&mut controller);
    assert!(rows_of(&controller).iter().all(|r| r.mm_text.is_empty()));

    let rig = rig_with(controller);
    rig.pump();
    let model = rig.app.global::<Shell>().get_analytics_rows();
    assert_eq!(model.row_count(), 3);
    assert!(model.iter().all(|row| row.mm_text.is_empty()));
}

#[test]
fn count_runs_off_the_ui_thread() {
    let mut controller = common::controller_with_frames("analytics_off_thread", 3);
    controller.set_analytics_hold(HOLD);
    let worker = controller
        .toggle_analytics()
        .expect("opening over a stack starts a count");

    // The call returned while the worker still sleeps: the rows wait.
    assert!(!worker.is_finished());
    assert!(controller.analytics_open());
    assert_pending(&controller, 3);
    controller.settle_analytics();
    assert_pending(&controller, 3);
    let rig = rig_with(controller);
    rig.pump();
    assert_eq!(rig.app.global::<Shell>().get_analytics_state(), "counting");
    assert_eq!(
        rig.app.global::<Shell>().get_analytics_rows().row_count(),
        3
    );
    assert_eq!(row_states(&rig), ["pending"; 3]);
    assert_eq!(spinners(&rig), 3, "one spinner per pending row");

    worker.join().expect("the count worker did not panic");
    rig.controller.lock().unwrap().settle_analytics();
    rig.pump();
    assert_eq!(rig.app.global::<Shell>().get_analytics_state(), "rows");
    assert_eq!(
        rig.app.global::<Shell>().get_analytics_rows().row_count(),
        3
    );
    assert_eq!(row_states(&rig), ["final"; 3]);
    assert_eq!(
        spinners(&rig),
        0,
        "no spinner is left when the count is done"
    );
}

#[test]
fn rows_show_while_the_count_loads() {
    let mut controller = common::controller_with_frames("analytics_loading_rows", 3);
    controller.set_analytics_hold(HOLD);
    let worker = controller.toggle_analytics().expect("a count started");

    let rows = counting_rows_of(&controller);
    assert_eq!(rows.len(), 3);
    for (i, row) in rows.iter().enumerate() {
        assert_eq!(row.name, format!("{i:02}.tif"), "row {i}");
        assert_eq!(row.chip, source_color(i as u16, 3), "row {i}");
        assert_eq!(row.value, RowValue::Pending, "row {i}");
    }
    assert_pending(&controller, 3);

    controller.close_analytics();
    worker.join().unwrap();
}

#[test]
fn partial_counts_grow_with_the_tiles() {
    const TILE_SIZE: u32 = 96;
    const FRAMES: usize = 4;
    let mut controller =
        common::controller_with_frames_from("mantis-512", "analytics_partial", FRAMES);
    controller.set_analytics_tile_size(TILE_SIZE);

    // The core's own reports, one per tile, are what the window must step through.
    let paths = fixture_frames(FRAMES);
    let set = open_frame_set(&paths, HostBudget::host_derived(&host::snapshot())).unwrap();
    let reader = set.reader.as_ref();
    let mut reports: Vec<Vec<u32>> = Vec::new();
    let done = count_sharp_areas_reporting_with_backend(
        reader,
        reader.len(),
        reader.dimensions(),
        reader.frame(0).samples_per_pixel,
        &ParamValues::new(),
        TILE_SIZE,
        &NoControl,
        &mut |counts| reports.push(counts.to_vec()),
        None,
    )
    .unwrap();
    assert!(reports.len() > 1, "the tile size is below the frame");

    // The worker parks one snapshot per event and waits for the test to
    // settle it before reading on.
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
    let go_rx = Mutex::new(go_rx);
    let rig = rig_with(controller);
    rig.controller
        .lock()
        .unwrap()
        .set_sink(Arc::new(move |event| {
            if matches!(event, focusforge_gui::ShellEvent::AnalyticsReady) {
                ready_tx.send(()).ok();
                go_rx.lock().unwrap().recv().ok();
            }
        }));
    let worker = rig
        .controller
        .lock()
        .unwrap()
        .toggle_analytics()
        .expect("a count started");

    for (i, expected) in reports.iter().enumerate() {
        ready_rx.recv().expect("the worker reports");
        let rows = {
            let mut controller = rig.controller.lock().unwrap();
            controller.settle_analytics();
            counting_rows_of(&controller)
        };
        rig.pump();
        assert_eq!(
            rig.app.global::<Shell>().get_analytics_state(),
            "counting",
            "report {i}"
        );
        assert_eq!(row_states(&rig), ["partial"; FRAMES], "report {i}");
        assert_eq!(spinners(&rig), FRAMES, "report {i}: the spinners stay");
        let largest = expected.iter().copied().max().unwrap();
        assert_eq!(rows.len(), FRAMES);
        for (row, &count) in rows.iter().zip(expected) {
            assert_eq!(row.value, RowValue::Partial, "report {i}");
            assert_eq!(row.count, count, "report {i}");
            let fraction = if largest == 0 {
                0.0
            } else {
                count as f32 / largest as f32
            };
            assert_eq!(row.fraction, fraction, "report {i}");
        }
        go_tx.send(()).unwrap();
    }

    ready_rx.recv().expect("the worker finishes");
    let rows = {
        let mut controller = rig.controller.lock().unwrap();
        controller.settle_analytics();
        rows_of(&controller)
    };
    rig.pump();
    assert_eq!(row_states(&rig), ["final"; FRAMES]);
    assert_eq!(spinners(&rig), 0);
    assert!(rows.iter().all(|r| r.value == RowValue::Final));
    assert_eq!(
        rows.iter().map(|r| r.count).collect::<Vec<_>>(),
        done.counts
    );
    go_tx.send(()).unwrap();
    worker.join().unwrap();
}

#[test]
fn unreadable_frame_shows_the_error() {
    let root = common::tree("analytics_unreadable_frames");
    for i in 0..3 {
        common::copy_frame(&root, &format!("{i:02}.tif"), i);
    }
    let mut controller = AppController::new();
    assert!(matches!(
        common::open_and_settle(&mut controller, std::slice::from_ref(&root)),
        focusforge_gui::OpenOutcome::Opened(_)
    ));
    controller.set_scratch_root_for_test(common::tree("analytics_unreadable_scratch"));
    std::fs::remove_file(root.join("01.tif")).unwrap();

    count_now(&mut controller);
    let AnalyticsView::Failed(message) = controller.analytics_view().clone() else {
        panic!("expected a failure, got {:?}", controller.analytics_view());
    };
    assert!(message.contains("01.tif"), "{message}");

    let rig = rig_with(controller);
    rig.pump();
    assert_eq!(rig.app.global::<Shell>().get_analytics_state(), "failed");
    assert_eq!(
        rig.app.global::<Shell>().get_analytics_error(),
        message.as_str()
    );
    assert_eq!(
        rig.app.global::<Shell>().get_analytics_rows().row_count(),
        0
    );
    assert_eq!(
        rig.app
            .global::<Shell>()
            .get_analytics_segments()
            .row_count(),
        0
    );
    assert!(overlap_bar(&rig).is_none(), "a failure draws no bar");
    assert_eq!(labelled(&rig, "Analysis failed"), 1);
    assert_eq!(
        labelled(&rig, "Sharp areas per image"),
        0,
        "a failure shows the panel without the list heading"
    );
    assert_eq!(
        labelled(&rig, &message),
        1,
        "the core message is the caption"
    );
    assert_eq!(spinners(&rig), 0);

    rig.app.global::<Shell>().invoke_analytics_toggled(); // the close x
    rig.pump();
    assert!(!rig.open(), "close x closes the failure state");
    assert!(!rig.app.global::<Shell>().get_analytics_open());
}

#[test]
fn one_overlay_at_a_time() {
    let mut controller = common::controller_with_frames("analytics_exclusive", 2);
    controller.set_analytics_hold(Duration::from_secs(30));

    controller.toggle_analytics();
    controller.toggle_calculator();
    assert!(!controller.analytics_open() && controller.calculator_open());
    controller.toggle_analytics();
    assert!(controller.analytics_open() && !controller.calculator_open());

    controller.toggle_projects_overlay();
    assert!(!controller.analytics_open() && controller.projects_overlay_open());
    controller.toggle_analytics();
    assert!(controller.analytics_open() && !controller.projects_overlay_open());

    controller.open_center();
    assert!(!controller.analytics_open() && controller.notification_center_open());
    controller.toggle_analytics();
    assert!(controller.analytics_open() && !controller.notification_center_open());

    // The window: the button opens and closes it, the calculator replaces it.
    let rig = rig_with(controller);
    rig.pump();
    let button = rig.button("Analytics");
    rig.click(&button);
    assert!(
        !rig.open() && !rig.app.global::<Shell>().get_analytics_open(),
        "the button closes it"
    );
    rig.click(&button);
    assert!(rig.open() && rig.app.global::<Shell>().get_analytics_open());

    rig.click(&rig.button("Step calculator"));
    assert!(!rig.open() && rig.controller.lock().unwrap().calculator_open());
    assert!(
        !rig.app.global::<Shell>().get_analytics_open(),
        "the button is no longer selected"
    );

    rig.click(&button);
    rig.app.global::<Shell>().invoke_analytics_toggled(); // the close x
    rig.pump();
    assert!(
        !rig.open() && !rig.app.global::<Shell>().get_analytics_open(),
        "close x closes it"
    );

    rig.click(&button);
    rig.escape();
    assert!(!rig.open(), "Esc closes it");
    let mut controller = rig.controller.lock().unwrap();
    controller.toggle_analytics();
    assert_eq!(
        controller.chrome_key("\u{1b}", Modifiers::default()),
        ChromeKey::Consumed
    );
    assert!(!controller.analytics_open());
}

#[test]
fn opening_analytics_replaces_what_the_window_draws() {
    let mut controller = common::controller_with_frames("analytics_window_exclusive", 2);
    controller.set_analytics_hold(Duration::from_secs(30));
    let rig = rig_with(controller);
    let with = |f: &dyn Fn(&mut AppController)| {
        f(&mut rig.controller.lock().unwrap());
        rig.pump();
    };

    // Each other overlay, open, is gone from the window once Analytics opens
    // and Analytics is gone once that overlay opens again.
    with(&|c| c.open_center());
    assert!(rig.app.global::<Shell>().get_notification_center_open());
    with(&|c| {
        c.toggle_analytics();
    });
    assert!(
        rig.app.global::<Shell>().get_analytics_open()
            && !rig.app.global::<Shell>().get_notification_center_open()
    );
    with(&|c| c.open_center());
    assert!(
        rig.app.global::<Shell>().get_notification_center_open()
            && !rig.app.global::<Shell>().get_analytics_open()
    );
    with(&|c| c.close_center());

    with(&|c| c.toggle_projects_overlay());
    assert!(rig.app.global::<Shell>().get_projects_overlay_open());
    with(&|c| {
        c.toggle_analytics();
    });
    assert!(
        rig.app.global::<Shell>().get_analytics_open()
            && !rig.app.global::<Shell>().get_projects_overlay_open()
    );
    with(&|c| c.toggle_projects_overlay());
    assert!(
        rig.app.global::<Shell>().get_projects_overlay_open()
            && !rig.app.global::<Shell>().get_analytics_open()
    );
    with(&|c| c.toggle_projects_overlay());

    with(&|c| c.toggle_calculator());
    assert!(rig.app.global::<Shell>().get_calculator_open());
    with(&|c| {
        c.toggle_analytics();
    });
    assert!(
        rig.app.global::<Shell>().get_analytics_open()
            && !rig.app.global::<Shell>().get_calculator_open()
    );
    with(&|c| c.toggle_calculator());
    assert!(
        rig.app.global::<Shell>().get_calculator_open()
            && !rig.app.global::<Shell>().get_analytics_open()
    );
}

#[test]
fn closing_lowers_the_count_and_keeps_it() {
    let mut controller = common::controller_with_frames("analytics_close_keeps", 3);
    controller.set_analytics_hold(HOLD);
    let worker = controller.toggle_analytics().expect("a count started");
    assert_eq!(
        controller.analytics_count_priority(),
        Some(CountPriority::Normal)
    );
    controller.close_analytics();
    assert!(!controller.analytics_open());
    assert_eq!(
        controller.analytics_count_priority(),
        Some(CountPriority::Low)
    );

    // The count finishes and lands while the overlay is closed.
    worker.join().unwrap();
    controller.settle_analytics();
    assert_eq!(rows_of(&controller).len(), 3);

    // Opening again shows the kept rows and starts nothing.
    assert!(controller.toggle_analytics().is_none());
    assert!(controller.take_analytics_worker().is_none());
    assert_eq!(rows_of(&controller).len(), 3);
}

#[test]
fn analytics_opens_without_a_stack() {
    let rig = rig_with(AppController::new());
    rig.pump();
    let button = rig.button("Analytics");
    rig.click(&button);
    assert!(
        rig.open() && rig.app.global::<Shell>().get_analytics_open(),
        "the button opens it"
    );
    common::settle_slide();
    assert_eq!(
        *rig.controller.lock().unwrap().analytics_view(),
        AnalyticsView::Waiting
    );
    assert_eq!(rig.app.global::<Shell>().get_analytics_state(), "waiting");
    assert_eq!(
        rig.app.global::<Shell>().get_analytics_rows().row_count(),
        0
    );
    assert_eq!(labelled(&rig, "No stack loaded"), 1);
    assert_eq!(spinners(&rig), 0, "the waiting panel has no spinner");
    assert!(
        rig.controller
            .lock()
            .unwrap()
            .take_analytics_worker()
            .is_none()
    );

    rig.click(&button);
    assert!(!rig.open(), "the button closes it again");
    rig.click(&button);
    rig.escape();
    assert!(!rig.open(), "Esc closes the waiting overlay");
}

#[test]
fn closing_the_stack_returns_to_waiting() {
    let mut controller = common::controller_with_frames("analytics_needs_stack", 2);
    controller.set_analytics_hold(HOLD);
    let held = controller.toggle_analytics().expect("a count started");
    assert_pending(&controller, 2);

    controller.close_project(0);
    assert!(controller.analytics_open(), "the overlay stays open");
    assert_eq!(*controller.analytics_view(), AnalyticsView::Waiting);
    held.join().unwrap();
    controller.settle_analytics();
    assert_eq!(
        *controller.analytics_view(),
        AnalyticsView::Waiting,
        "the closed stack's count shows nothing"
    );

    // Opening a stack while it waits starts the count for that stack.
    let root = common::tree("analytics_needs_stack_again");
    common::copy_frame(&root, "a.tif", 0);
    common::copy_frame(&root, "b.tif", 1);
    common::copy_frame(&root, "c.tif", 2);
    assert!(matches!(
        common::open_and_settle(&mut controller, &[root]),
        focusforge_gui::OpenOutcome::Opened(_)
    ));
    assert_pending(&controller, 3);
    let worker = controller
        .take_analytics_worker()
        .expect("opening the stack started a count");
    controller.close_analytics();
    worker.join().unwrap();
}

#[test]
fn excluded_frames_are_listed() {
    let mut controller = common::controller_with_frames_from("mantis-512", "analytics_excluded", 4);
    controller.toggle_frame_excluded(1);
    count_now(&mut controller);
    let rows = rows_of(&controller);
    let expected = core_counts(&fixture_frames(4));
    assert_eq!(rows.len(), 4);
    for (i, row) in rows.iter().enumerate() {
        assert_eq!(row.chip, source_color(i as u16, 4), "row {i}");
        assert_eq!(row.count, expected[i], "row {i}");
    }
}

#[test]
fn tab_switch_follows_the_active_stack() {
    let mut controller = common::controller_with_frames("analytics_tabs", 3);
    let second = common::tree("analytics_tabs_second_frames");
    for i in 0..2 {
        common::copy_frame(&second, &format!("s{i}.tif"), i + 1);
    }
    assert!(matches!(
        common::open_and_settle(&mut controller, std::slice::from_ref(&second)),
        focusforge_gui::OpenOutcome::Opened(_)
    ));
    assert_eq!(controller.active_project(), Some(1));

    // Open over the second tab while a held count of the first is replaced.
    controller.select_project(0);
    controller.set_analytics_hold(Duration::from_millis(400));
    let first = controller.toggle_analytics().expect("a count started");
    controller.select_project(1);
    assert_pending(&controller, 2);
    let second_worker = controller
        .take_analytics_worker()
        .expect("the switch started a count");
    first.join().unwrap();
    second_worker.join().unwrap();
    controller.settle_analytics();
    let names: Vec<_> = rows_of(&controller).into_iter().map(|r| r.name).collect();
    assert_eq!(names, ["s0.tif", "s1.tif"]);

    // Back to the first tab, and the overlay stays open for it.
    controller.set_analytics_hold(Duration::ZERO);
    controller.select_project(0);
    controller
        .take_analytics_worker()
        .expect("the switch started a count")
        .join()
        .unwrap();
    controller.settle_analytics();
    assert!(controller.analytics_open());
    assert_eq!(rows_of(&controller).len(), 3);
}

#[test]
fn analytics_works_in_editor_mode() {
    let root = common::tree("analytics_editor_frames");
    for i in 0..3 {
        std::fs::copy(
            common::fixture_frame("mantis-64", i),
            root.join(format!("{i:02}.tif")),
        )
        .unwrap();
    }
    let mut controller = AppController::new();
    assert!(matches!(
        common::open_and_settle(&mut controller, &[root]),
        focusforge_gui::OpenOutcome::Opened(_)
    ));
    controller.set_scratch_root_for_test(common::tree("analytics_editor_scratch"));
    controller.set_align_algorithm("dummy-align");
    assert!(controller.start_fuse());
    common::wait_for_settle(&mut controller, Duration::from_secs(60));
    common::enter_editor(&mut controller);
    assert_eq!(controller.mode(), ShellMode::Editor);

    count_now(&mut controller);
    assert_eq!(rows_of(&controller).len(), 3);
}

#[test]
fn long_stack_lists_every_row() {
    let mut controller = controller_with_identical_frames("analytics_long", 61);
    count_now(&mut controller);
    assert_eq!(rows_of(&controller).len(), 61);

    let rig = rig_with(controller);
    rig.pump();
    let model = rig.app.global::<Shell>().get_analytics_rows();
    assert_eq!(model.row_count(), 61);
    assert_eq!(model.row_data(60).unwrap().name, "60.tif");
}

#[test]
fn escape_closes_after_a_tab_click() {
    for bell_first in [false, true] {
        for tab in 0..2 {
            let at = format!("tab {tab}, notifications first: {bell_first}");
            let mut controller = common::controller_with_two_stacks("analytics_escape_tab");
            controller.set_analytics_hold(Duration::from_secs(30));
            let rig = rig_with(controller);
            rig.pump();
            if bell_first {
                rig.click(&rig.button("Notifications"));
                assert!(
                    rig.app.global::<Shell>().get_notification_center_open(),
                    "{at}: center opens"
                );
            }
            rig.click(&rig.button("Analytics"));
            assert!(
                rig.open() && rig.app.global::<Shell>().get_analytics_open(),
                "{at}: opens"
            );
            assert!(
                !rig.app.global::<Shell>().get_notification_center_open(),
                "{at}: center closed"
            );

            rig.click(&common::tab(&rig.app, tab));
            assert!(rig.open(), "{at}: a tab click keeps it open");
            rig.escape();
            assert!(!rig.open(), "{at}: Escape closes it");
            assert!(
                !rig.app.global::<Shell>().get_analytics_open(),
                "{at}: button plain"
            );
        }
    }
}

/// Where the count of the active stack stands when the pointer gesture starts.
#[derive(Clone, Copy, Debug)]
enum CountState {
    /// Asleep in its start-up hold.
    Pending,
    /// One partial snapshot settled, the worker parked on the next.
    Counting,
    /// Finished and settled.
    Done,
}

/// A file name no dock row can show whole.
const LONG_NAME: &str = "a_frame_file_name_far_longer_than_the_dock_row_can_show_in_full_0001.tif";

/// Releases the worker of a `Counting` rig one snapshot at a time.
struct SnapshotGate {
    ready: std::sync::mpsc::Receiver<()>,
    go: std::sync::mpsc::Sender<()>,
    /// Whether the count after the test's last click ends in a joinable time;
    /// a held start-up count does not.
    join: bool,
}

impl SnapshotGate {
    /// Lets the parked worker read on and settles the snapshot it parks next.
    fn settle_next(&self, rig: &Rig) {
        self.go.send(()).expect("the worker waits");
        self.ready.recv().expect("the worker reports");
        rig.controller.lock().unwrap().settle_analytics();
        rig.pump();
    }

    /// Lets every parked worker run out and joins the one the last tab
    /// click started.
    fn finish(self, rig: &Rig) {
        drop(self.go);
        let worker = rig.controller.lock().unwrap().take_analytics_worker();
        if let (true, Some(worker)) = (self.join, worker) {
            worker.join().expect("the count worker did not panic");
        }
    }
}

/// A window over a stack of three frames and a second, active stack of two
/// frames named `second`, with Analytics opened by its button and the active
/// stack's count in `state`.
fn rig_counting(tag: &str, second: [&str; 2], state: CountState) -> (Rig, SnapshotGate) {
    // Several snapshots need a frame larger than one tile.
    const TILE_SIZE: u32 = 96;
    let set = match state {
        CountState::Counting => "mantis-512",
        _ => "mantis-64",
    };
    let mut controller = common::controller_with_frames_from(set, tag, 3);
    let tree = common::tree(&format!("{tag}_second_frames"));
    for (i, name) in second.iter().enumerate() {
        common::copy_frame_from(set, &tree, name, i + 1);
    }
    assert!(matches!(
        common::open_and_settle(&mut controller, &[tree]),
        focusforge_gui::OpenOutcome::Opened(_)
    ));
    controller.set_analytics_hold(match state {
        CountState::Pending => Duration::from_secs(30),
        _ => Duration::ZERO,
    });
    if matches!(state, CountState::Counting) {
        controller.set_analytics_tile_size(TILE_SIZE);
    }
    let (ready_tx, ready) = std::sync::mpsc::channel();
    let (go, go_rx) = std::sync::mpsc::channel::<()>();
    if matches!(state, CountState::Done) {
        count_now(&mut controller);
    }
    let rig = rig_with(controller);
    if matches!(state, CountState::Counting) {
        let go_rx = Mutex::new(go_rx);
        rig.controller
            .lock()
            .unwrap()
            .set_sink(Arc::new(move |event| {
                if matches!(event, focusforge_gui::ShellEvent::AnalyticsReady) {
                    ready_tx.send(()).ok();
                    go_rx.lock().unwrap().recv().ok();
                }
            }));
    }
    let gate = SnapshotGate {
        ready,
        go,
        join: !matches!(state, CountState::Pending),
    };
    rig.pump();
    if !matches!(state, CountState::Done) {
        rig.click(&rig.button("Analytics"));
    }
    assert!(
        rig.open() && rig.app.global::<Shell>().get_analytics_open(),
        "{state:?}: opens"
    );
    match state {
        CountState::Pending => assert_pending(&rig.controller.lock().unwrap(), 2),
        CountState::Counting => {
            gate.ready.recv().expect("the worker reports");
            rig.controller.lock().unwrap().settle_analytics();
            rig.pump();
            assert_eq!(rig.app.global::<Shell>().get_analytics_state(), "counting");
            assert_eq!(row_states(&rig), ["partial"; 2], "{state:?}");
        }
        CountState::Done => assert_eq!(row_states(&rig), ["final"; 2], "{state:?}"),
    }
    (rig, gate)
}

#[test]
fn long_names_keep_their_tail_in_analytics_and_dock_rows() {
    use focusforge_gui::appearance_settings::SourcePresentation;
    let (rig, gate) = rig_counting(
        "analytics_long_names",
        ["s0.tif", LONG_NAME],
        CountState::Pending,
    );
    let tail = |chars: usize| {
        let skip = LONG_NAME.chars().count() - chars;
        format!(
            "\u{2026}{}",
            LONG_NAME.chars().skip(skip).collect::<String>()
        )
    };
    // Frames list in name order, so the long name comes first.
    let analytics = rig.app.global::<Shell>().get_analytics_rows();
    assert_eq!(analytics.row_data(0).unwrap().name, tail(15));
    assert_eq!(analytics.row_data(1).unwrap().name, "s0.tif");
    for (presentation, budget) in [
        (SourcePresentation::List, 21),
        (SourcePresentation::Large, 21),
        (SourcePresentation::ImageList, 24),
    ] {
        let mut controller = rig.controller.lock().unwrap();
        controller.set_source_presentation(presentation);
        focusforge_gui::bridge::push_images_panel(&rig.app, &controller);
        drop(controller);
        let rows = rig.app.global::<Shell>().get_images_rows();
        let long = rows.row_data(0).unwrap();
        let at = format!("{presentation:?}");
        assert_eq!(long.name.chars().count(), budget, "{at}: {}", long.name);
        assert!(long.name.starts_with('\u{2026}'), "{at}: {}", long.name);
        assert!(long.name.ends_with("_0001.tif"), "{at}: {}", long.name);
        assert_eq!(long.full_name, LONG_NAME, "{at}");
        let short = rows.row_data(1).unwrap();
        assert_eq!(
            (short.name.as_str(), short.full_name.as_str()),
            ("s0.tif", "s0.tif"),
            "{at}"
        );
    }
    gate.finish(&rig);
}

/// The window's `FFImageRow`s that take space, as the dock draws them.
fn dock_rows(rig: &Rig) -> usize {
    ElementQuery::from_root(&rig.app)
        .match_id("FFImageRow::area")
        .find_all()
        .into_iter()
        .filter(|r| r.size().width > 0.0)
        .count()
}

fn analytics_overlay(rig: &Rig) -> ElementHandle {
    ElementHandle::find_by_element_id(&rig.app, "AppWindow::analytics-overlay")
        .next()
        .expect("the window has the Analytics overlay")
}

/// The `FFOverlapBar` the overlay draws, if any.
fn overlap_bar(rig: &Rig) -> Option<ElementHandle> {
    analytics_overlay(rig)
        .query_descendants()
        .match_type_name("FFOverlapBar")
        .find_all()
        .into_iter()
        .next()
}

/// How many `FFOverlapSegment`s the bar draws.
fn drawn_segments(rig: &Rig) -> usize {
    analytics_overlay(rig)
        .query_descendants()
        .match_type_name("FFOverlapSegment")
        .find_all()
        .len()
}

/// `segments` with each tooltip line as its English words.
fn in_english(mut segments: Vec<OverlapSegment>) -> Vec<OverlapSegment> {
    for segment in &mut segments {
        segment.tooltip = segment
            .tooltip
            .each_ref()
            .map(|line| Text::plain(english(line)));
    }
    segments
}

/// The segment views the window holds, as the view they came from.
fn shown_segments(rig: &Rig) -> Vec<OverlapSegment> {
    rig.app
        .global::<Shell>()
        .get_analytics_segments()
        .iter()
        .map(|view| OverlapSegment {
            scale: view.scale,
            has_data: view.has_data,
            dimmed: view.dimmed,
            percent: view.percent.to_string(),
            tooltip: {
                let (pair, verdict) = view.tooltip.split_once('\n').unwrap_or_default();
                [Text::plain(pair), Text::plain(verdict)]
            },
        })
        .collect()
}

/// The bar's boundary numbers with the x of each, left to right.
fn boundary_numbers(rig: &Rig) -> Vec<(u32, f32)> {
    let bar = overlap_bar(rig).expect("the overlay draws the bar");
    let mut numbers: Vec<(u32, f32)> = bar
        .query_descendants()
        .match_accessible_role(AccessibleRole::Text)
        .find_all()
        .into_iter()
        .filter_map(|text| {
            let number = text.accessible_label()?.parse().ok()?;
            Some((number, text.absolute_position().x))
        })
        .collect();
    numbers.sort_by(|a, b| a.1.total_cmp(&b.1));
    numbers
}

/// The y of the heading over the per-image list.
fn list_heading_y(rig: &Rig) -> f32 {
    ElementHandle::find_by_accessible_label(&rig.app, "Sharp areas per image")
        .next()
        .expect("the overlay has the list heading")
        .absolute_position()
        .y
}

/// The UI driver's hover: a drag with the `Other` button from the centre of
/// the Analytics overlay onto the centre of dock image row `row`.
fn hover_dock_row(rig: &Rig, row: usize) {
    let target = common::image_row(&rig.app, row);
    let (pos, size) = (target.absolute_position(), target.size());
    analytics_overlay(rig).mock_drag(
        slint::LogicalPosition::new(pos.x + size.width / 2.0, pos.y + size.height / 2.0),
        PointerEventButton::Other,
    );
    rig.pump();
}

#[test]
fn a_click_after_a_dock_hover_switches_the_tab() {
    // (count state, second stack's names, dock row hovered, a snapshot
    // settles between hover and click, tab clicked)
    let cases = [
        (CountState::Pending, ["s0.tif", "s1.tif"], 0, false, 0),
        (CountState::Pending, ["s0.tif", LONG_NAME], 1, false, 0),
        (CountState::Pending, ["s0.tif", "s1.tif"], 0, false, 1),
        (CountState::Counting, ["s0.tif", "s1.tif"], 0, true, 0),
        (CountState::Done, ["s0.tif", "s1.tif"], 0, false, 0),
    ];
    for (n, (state, second, row, snapshot, tab)) in cases.into_iter().enumerate() {
        let at = format!("{state:?}, {second:?}, row {row}, snapshot {snapshot}, tab {tab}");
        let (rig, gate) = rig_counting(&format!("analytics_hover_tab_{n}"), second, state);
        hover_dock_row(&rig, row);
        if snapshot {
            gate.settle_next(&rig);
        }
        rig.click(&common::tab(&rig.app, tab));

        let rows = if tab == 0 { 3 } else { 2 };
        assert_eq!(
            rig.controller.lock().unwrap().active_project(),
            Some(tab),
            "{at}: the tab is selected"
        );
        assert_eq!(dock_rows(&rig), rows, "{at}: the dock lists its rows");
        assert_eq!(
            rig.app.global::<Shell>().get_analytics_rows().row_count(),
            rows,
            "{at}: the overlay follows"
        );
        assert!(
            rig.open() && rig.app.global::<Shell>().get_analytics_open(),
            "{at}: stays open"
        );
        gate.finish(&rig);
    }
}

/// A tab press, `pushes` window refreshes, then the tab release.
#[test]
fn a_tab_click_survives_a_tab_refresh_between_press_and_release() {
    for (n, (state, tab, pushes)) in [
        (CountState::Pending, 1, 1),
        (CountState::Pending, 1, 2),
        (CountState::Pending, 0, 1),
        (CountState::Counting, 1, 1),
        (CountState::Done, 1, 1),
        (CountState::Done, 0, 2),
    ]
    .into_iter()
    .enumerate()
    {
        let at = format!("{state:?}, tab {tab}, {pushes} pushes");
        let (rig, gate) = rig_counting(
            &format!("analytics_tab_refresh_{n}"),
            ["s0.tif", "s1.tif"],
            state,
        );
        // The second stack (tab 1) starts active; the clicked tab must differ.
        if tab == 1 {
            rig.click(&common::tab(&rig.app, 0));
        }
        hover_dock_row(&rig, 0);
        let position = common::element_center(&common::tab(&rig.app, tab));
        rig.event(WindowEvent::PointerMoved { position });
        rig.event(WindowEvent::PointerPressed {
            position,
            button: PointerEventButton::Left,
        });
        for _ in 0..pushes {
            rig.pump();
        }
        rig.event(WindowEvent::PointerReleased {
            position,
            button: PointerEventButton::Left,
        });
        rig.pump();

        let rows = if tab == 0 { 3 } else { 2 };
        assert_eq!(
            rig.controller.lock().unwrap().active_project(),
            Some(tab),
            "{at}: the tab is selected"
        );
        assert_eq!(dock_rows(&rig), rows, "{at}: the dock lists its rows");
        assert_eq!(
            rig.app.global::<Shell>().get_analytics_rows().row_count(),
            rows,
            "{at}: the overlay follows"
        );
        gate.finish(&rig);
    }
}

#[test]
fn a_click_after_a_dock_hover_closes_the_overlay() {
    for (n, state) in [CountState::Pending, CountState::Counting, CountState::Done]
        .into_iter()
        .enumerate()
    {
        let (rig, gate) = rig_counting(
            &format!("analytics_hover_close_{n}"),
            ["s0.tif", "s1.tif"],
            state,
        );
        hover_dock_row(&rig, 0);
        let mut close: Vec<_> = analytics_overlay(&rig)
            .query_descendants()
            .match_accessible_role(AccessibleRole::Button)
            .find_all()
            .into_iter()
            .filter(|b| b.accessible_label().as_deref() == Some("Close"))
            .collect();
        assert_eq!(close.len(), 1, "{state:?}: one Close in the overlay");
        rig.click(&close.remove(0));
        assert!(!rig.open(), "{state:?}: Close closes it");
        assert!(
            !rig.app.global::<Shell>().get_analytics_open(),
            "{state:?}: button plain"
        );
        gate.finish(&rig);
    }
}

#[test]
fn escape_closes_after_an_image_row_click() {
    for row in 0..2 {
        let mut controller = common::controller_with_two_stacks("analytics_escape_row");
        controller.set_analytics_hold(Duration::from_secs(30));
        let rig = rig_with(controller);
        rig.pump();
        rig.click(&common::image_row(&rig.app, row));
        rig.click(&rig.button("Analytics"));
        assert!(
            rig.open() && rig.app.global::<Shell>().get_analytics_open(),
            "row {row}: opens"
        );

        rig.escape();
        assert!(!rig.open(), "row {row}: Escape closes it");
        assert!(
            !rig.app.global::<Shell>().get_analytics_open(),
            "row {row}: button plain"
        );
    }
}

#[test]
fn ctrl_chords_reach_after_an_image_row_click() {
    let rig = rig_with(common::controller_with_two_stacks("analytics_chords_row"));
    rig.pump();
    let tabs = || rig.controller.lock().unwrap().project_tabs().len();
    assert_eq!(tabs(), 2);
    rig.click(&common::image_row(&rig.app, 0));
    rig.chord("w");
    assert_eq!(tabs(), 1, "Ctrl+W closes the active project");

    // N, O and an unsaved S open a native picker past the bridge, so
    // recorders stand in for it.
    let pressed = Rc::new(RefCell::new(Vec::new()));
    let released = Rc::new(RefCell::new(Vec::new()));
    rig.app.on_canvas_key_pressed({
        let pressed = pressed.clone();
        move |text, ctrl, _, _| pressed.borrow_mut().push((text.to_string(), ctrl))
    });
    rig.app.on_canvas_key_released({
        let released = released.clone();
        move |text, _, _, _| released.borrow_mut().push(text.to_string())
    });
    rig.click(&common::image_row(&rig.app, 0));
    for key in ["n", "o", "s"] {
        rig.chord(key);
    }
    let pressed = pressed.borrow();
    for key in ["n", "o", "s"] {
        assert!(
            pressed.contains(&(key.to_string(), true)),
            "Ctrl+{key} reaches canvas-key-pressed, saw {pressed:?}"
        );
    }
    assert!(
        released.borrow().iter().any(|k| k == "s"),
        "a release reaches canvas-key-released, saw {:?}",
        released.borrow()
    );
}

#[test]
fn image_row_click_keeps_arrows_and_escape_order() {
    let mut controller = common::controller_with_two_stacks("analytics_row_boundary");
    controller.set_analytics_hold(Duration::from_secs(30));
    let rig = rig_with(controller);
    rig.pump();
    let label = || rig.controller.lock().unwrap().frame_pane_label();

    rig.click(&common::image_row(&rig.app, 0));
    rig.press(Key::DownArrow.into());
    assert_eq!(label(), "s1.tif", "Down moves to the next row");
    rig.press(Key::UpArrow.into());
    assert_eq!(label(), "s0.tif", "Up moves back");

    rig.escape();
    assert!(!rig.open() && !rig.app.global::<Shell>().get_analytics_open());
    assert!(!rig.app.global::<Shell>().get_calculator_open());
    assert_eq!(rig.controller.lock().unwrap().project_tabs().len(), 2);

    rig.click(&rig.button("Analytics"));
    rig.click(&common::image_row(&rig.app, 0));
    // Set after the last pump: a pump resets the flag to the controller's.
    rig.app.global::<Shell>().set_divergence_open(true);
    rig.escape();
    assert!(rig.open(), "the dialog takes the key, Analytics stays");
    rig.app.global::<Shell>().set_divergence_open(false);
    rig.pump();
    rig.escape();
    assert!(!rig.open(), "a second Escape closes Analytics");
}

/// A controller with the background count on and every count held asleep for
/// `hold`, over `count` freshly loaded `mantis-64` frames.
fn background_controller(name: &str, count: usize, hold: Duration) -> AppController {
    let mut controller = AppController::new();
    controller.set_analytics_background(true);
    controller.set_analytics_hold(hold);
    common::open_mantis64_tab(&mut controller, name, count);
    controller.set_scratch_root_for_test(common::tree(&format!("{name}_scratch")));
    controller
}

/// Joins the count worker the last load or edit started, then applies it.
fn finish_count(controller: &mut AppController) {
    controller
        .take_analytics_worker()
        .expect("a count is running")
        .join()
        .expect("the count worker did not panic");
    controller.settle_analytics();
}

fn names_of(controller: &AppController) -> Vec<String> {
    rows_of(controller).into_iter().map(|r| r.name).collect()
}

#[test]
fn background_count_starts_on_load() {
    let mut off = common::controller_with_frames("analytics_bg_off", 3);
    assert!(off.take_analytics_worker().is_none());
    assert_eq!(off.analytics_count_priority(), None);
    assert_eq!(*off.analytics_view(), AnalyticsView::Waiting);

    let mut on = background_controller("analytics_bg_on", 3, HOLD);
    assert!(!on.analytics_open());
    assert_eq!(on.analytics_count_priority(), Some(CountPriority::Low));
    assert_pending(&on, 3);
    let worker = on.take_analytics_worker().expect("loading started a count");
    on.close_project(0);
    worker.join().unwrap();
}

#[test]
fn opening_analytics_boosts_the_running_count() {
    let mut controller = background_controller("analytics_bg_boost", 3, HOLD);
    let worker = controller.take_analytics_worker().expect("a count runs");

    assert!(controller.toggle_analytics().is_none(), "no restart");
    assert!(
        controller.take_analytics_worker().is_none(),
        "no new worker"
    );
    assert!(controller.analytics_open());
    assert_eq!(
        controller.analytics_count_priority(),
        Some(CountPriority::Normal)
    );
    assert_pending(&controller, 3);

    controller.close_analytics();
    assert_eq!(
        controller.analytics_count_priority(),
        Some(CountPriority::Low)
    );

    worker.join().unwrap();
    controller.settle_analytics();
    let rows = rows_of(&controller);
    assert!(rows.iter().all(|r| r.value == RowValue::Final), "{rows:?}");
}

#[test]
fn cached_counts_show_at_once() {
    let mut controller = background_controller("analytics_bg_cache", 3, Duration::ZERO);
    finish_count(&mut controller);
    let counted = rows_of(&controller);
    let counted_segments = segments_of(&controller);
    assert_eq!(counted_segments.len(), 2);

    assert!(controller.toggle_analytics().is_none(), "no new worker");
    assert!(controller.take_analytics_worker().is_none());
    let rig = rig_with(controller);
    rig.pump();
    assert_eq!(rig.app.global::<Shell>().get_analytics_state(), "rows");
    assert_eq!(row_states(&rig), ["final"; 3]);
    assert_eq!(spinners(&rig), 0);
    assert_eq!(
        shown_segments(&rig),
        in_english(counted_segments.clone()),
        "reopened"
    );

    // A second stack counts on its own; the first shows its kept rows again.
    {
        let mut controller = rig.controller.lock().unwrap();
        common::open_frames_from(&mut controller, "mantis-64", "analytics_bg_cache_b", 2);
        assert_eq!(controller.active_project(), Some(1));
        controller.select_project(0);
        assert_eq!(rows_of(&controller), counted);
        assert_eq!(segments_of(&controller), counted_segments);
        if let Some(stale) = controller.take_analytics_worker() {
            stale.join().unwrap();
        }
        controller.settle_analytics();
        assert_eq!(
            rows_of(&controller),
            counted,
            "the cancelled count lands nowhere"
        );
        assert_eq!(segments_of(&controller), counted_segments);
    }
    rig.pump();
    assert_eq!(
        shown_segments(&rig),
        in_english(counted_segments),
        "after a tab round trip"
    );
    assert_eq!(row_states(&rig), ["final"; 3]);
    assert_eq!(spinners(&rig), 0);
}

#[test]
fn frame_list_change_drops_the_cache() {
    let mut controller = background_controller("analytics_bg_edit", 3, Duration::ZERO);
    finish_count(&mut controller);
    assert!(controller.toggle_analytics().is_none());
    assert_eq!(rows_of(&controller).len(), 3);

    controller.remove_frame(0);
    assert!(
        matches!(controller.analytics_view(), AnalyticsView::Counting(_)),
        "the old rows are not shown"
    );
    finish_count(&mut controller);
    assert_eq!(names_of(&controller), ["01.tif", "02.tif"]);

    controller.move_frame(0, 1);
    assert!(matches!(
        controller.analytics_view(),
        AnalyticsView::Counting(_)
    ));
    finish_count(&mut controller);
    assert_eq!(names_of(&controller), ["02.tif", "01.tif"]);
}

#[test]
fn opening_another_stack_restarts_the_count() {
    let mut controller = AppController::new();
    controller.set_analytics_background(true);
    controller.set_analytics_hold(Duration::ZERO);
    // A pending exact read holds each count before its first frame read.
    controller.set_exact_read_pending(true);
    common::open_mantis64_tab(&mut controller, "analytics_bg_other_a", 3);
    controller.set_scratch_root_for_test(common::tree("analytics_bg_other_a_scratch"));
    let first = controller.take_analytics_worker().expect("a count for A");

    common::open_frames_from(&mut controller, "mantis-64", "analytics_bg_other_b", 2);
    let second = controller
        .take_analytics_worker()
        .expect("opening B started a count");
    assert_pending(&controller, 2);

    // A's cancelled worker parks nothing into B's view.
    first.join().unwrap();
    controller.settle_analytics();
    assert_pending(&controller, 2);

    // Nothing of A was cached: going back to it counts again.
    controller.select_project(0);
    assert_pending(&controller, 3);
    let again = controller
        .take_analytics_worker()
        .expect("A has no cached counts");
    controller.set_exact_read_pending(false);
    second.join().unwrap();
    again.join().unwrap();
    controller.settle_analytics();
    assert_eq!(names_of(&controller), ["00.tif", "01.tif", "02.tif"]);
}

#[test]
fn stacking_holds_the_background_count() {
    let mut controller = background_controller("analytics_bg_job", 3, HOLD);
    let worker = controller.take_analytics_worker().expect("a count runs");
    assert_eq!(
        controller.analytics_count_priority(),
        Some(CountPriority::Low)
    );

    controller.set_slow_run(1, Duration::from_secs(3));
    assert!(controller.start_fuse());
    assert_eq!(
        controller.analytics_count_priority(),
        Some(CountPriority::Held)
    );
    assert!(
        controller.take_analytics_worker().is_none(),
        "not restarted"
    );

    assert!(controller.toggle_analytics().is_none());
    assert_eq!(
        controller.analytics_count_priority(),
        Some(CountPriority::Low)
    );
    controller.close_analytics();
    assert_eq!(
        controller.analytics_count_priority(),
        Some(CountPriority::Held)
    );

    common::wait_for_settle(&mut controller, Duration::from_secs(120)).expect("the run settles");
    assert_eq!(
        controller.analytics_count_priority(),
        Some(CountPriority::Low)
    );
    worker.join().unwrap();
    controller.settle_analytics();
    let rows = rows_of(&controller);
    assert!(rows.iter().all(|r| r.value == RowValue::Final), "{rows:?}");
}

/// The share of one pair as the bar words it.
fn percent_of(share: Option<f64>) -> String {
    share.map_or_else(String::new, |s| format!("{} %", (s * 100.0).round()))
}

#[test]
fn overlap_bar_matches_the_core_overlaps() {
    let mut controller =
        common::controller_with_frames_from("mantis-512", "analytics_overlap_core", 8);
    count_now(&mut controller);
    let overlaps = core_areas(&fixture_frames(8)).overlaps;
    let segments = segments_of(&controller);

    assert_eq!(segments.len(), 7, "one segment per neighbour pair");
    let (mut expected_share, mut expected_scale) = (Vec::new(), Vec::new());
    for (k, (segment, pair)) in segments.iter().zip(&overlaps).enumerate() {
        let at = format!("pair {}-{}", k + 1, k + 2);
        let share = pair.share();
        assert_eq!(segment.has_data, share.is_some(), "{at}: has data");
        assert_eq!(segment.dimmed, pair.either < 10, "{at}: dimmed");
        assert_eq!(segment.percent, percent_of(share), "{at}: percent");
        assert!(
            english(&segment.tooltip[0])
                == format!(
                    "Images {} and {} \u{b7} {k:02}.tif, {:02}.tif",
                    k + 1,
                    k + 2,
                    k + 1
                ),
            "{at}: {:?}",
            segment.tooltip
        );
        expected_share.push(share);
        expected_scale.push(segment.scale);
    }
    // The values of the 8 mantis-512 frames: pairs 1-2 to 4-5 and 6-7 share
    // nothing, 5-6 has no sharp area, 7-8 shares all.
    assert_eq!(
        expected_share,
        [
            Some(0.0),
            Some(0.0),
            Some(0.0),
            Some(0.0),
            None,
            Some(0.0),
            Some(1.0)
        ]
    );
    assert_eq!(expected_scale, [0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 2.0]);
    assert_eq!(
        segments.iter().map(|s| s.dimmed).collect::<Vec<_>>(),
        [true, true, false, false, true, true, true],
        "pairs 1-2, 2-3, 5-6 (no data), 6-7 and 7-8 rest on few sharp areas"
    );
}

#[test]
fn overlap_bar_renders_one_segment_per_pair() {
    let mut controller =
        common::controller_with_frames_from("mantis-512", "analytics_overlap_render", 8);
    count_now(&mut controller);
    let expected = segments_of(&controller);
    let rig = rig_with(controller);
    rig.pump();

    assert_eq!(rig.app.global::<Shell>().get_analytics_state(), "rows");
    assert_eq!(drawn_segments(&rig), 7, "one segment per pair");
    assert_eq!(
        shown_segments(&rig),
        in_english(expected),
        "the views, in order"
    );
    let numbers: Vec<u32> = boundary_numbers(&rig).iter().map(|n| n.0).collect();
    assert_eq!(numbers, (1..=8).collect::<Vec<_>>());
}

// tier: synthetic; layer: GUI view
#[test]
fn the_overlap_and_boundary_tooltips_are_worded_in_the_window_language() {
    let mut controller = controller_with_identical_frames("analytics_tooltip_language", 2);
    count_now(&mut controller);
    let rig = rig_with(controller);
    rig.pump();
    focusforge_gui::window_language::apply(Some("qps"));
    focusforge_gui::bridge::push_analytics(&rig.app, &rig.controller.lock().unwrap());

    let shell = rig.app.global::<Shell>();
    let boundary = shell.get_analytics_boundary_tooltips().row_data(1).unwrap();
    assert!(!boundary.contains("Image"), "{boundary}");
    assert!(boundary.contains("01.tif"), "{boundary}");
    let segment = shell.get_analytics_segments().row_data(0).unwrap().tooltip;
    let (pair, verdict) = segment.split_once('\n').expect("two lines");
    assert!(!pair.contains("Images"), "{pair}");
    assert!(pair.contains("00.tif") && pair.contains("01.tif"), "{pair}");
    assert!(!verdict.contains("sharp areas"), "{verdict}");
}

#[test]
fn overlap_bar_thins_boundary_numbers() {
    for frames in [61, 30] {
        let mut controller =
            controller_with_identical_frames(&format!("analytics_overlap_thin_{frames}"), frames);
        count_now(&mut controller);
        let rig = rig_with(controller);
        rig.pump();

        let at = format!("{frames} frames");
        assert_eq!(drawn_segments(&rig), frames - 1, "{at}");
        let numbers = boundary_numbers(&rig);
        let shown: Vec<u32> = numbers.iter().map(|n| n.0).collect();
        assert_eq!(shown[0], 1, "{at}: the first number shows");
        assert_eq!(
            *shown.last().unwrap(),
            frames as u32,
            "{at}: the last shows"
        );
        assert!(shown.len() < frames, "{at}: {shown:?}");
        let inner = &shown[1..shown.len() - 1];
        assert!(
            [1, 2, 5, 10, 20]
                .iter()
                .any(|step| inner.iter().all(|k| k % step == 0)),
            "{at}: one step from 1, 2, 5, 10, 20 in {shown:?}"
        );
        for pair in numbers.windows(2) {
            assert!(
                pair[1].1 - pair[0].1 >= 40.0,
                "{at}: {} and {} are {} px apart",
                pair[0].0,
                pair[1].0,
                pair[1].1 - pair[0].1
            );
        }
        if frames == 61 {
            let expected: Vec<u32> = [1, 5, 10, 15, 20, 25, 30, 35, 40, 45, 50, 55, 61].into();
            assert_eq!(shown, expected, "{at}");
        }
        let ticks = analytics_overlay(&rig)
            .query_descendants()
            .match_type_name("Rectangle")
            .find_all()
            .into_iter()
            .filter(|r| r.size() == slint::LogicalSize::new(1.0, 3.0))
            .count();
        assert_eq!(ticks, shown.len(), "{at}: a tick under each shown number");
    }
}

/// Segments are drawn left to right with a constant `overlap-segment-gap`
/// between neighbours, whatever the stack length, and the last one ends at
/// the bar's right edge.
#[test]
fn overlap_segments_keep_their_gap_on_a_long_stack() {
    let gap = common::geometry_px("overlap-segment-gap");
    for (frames, width, height) in [(61usize, 1200u32, 760u32), (2, 1440, 900)] {
        let at = format!("{frames} frames at {width}x{height}");
        let mut controller =
            controller_with_identical_frames(&format!("analytics_gap_{frames}"), frames);
        count_now(&mut controller);
        let rig = rig_with(controller);
        rig.app
            .window()
            .set_size(slint::PhysicalSize::new(width, height));
        rig.pump();

        let bar = overlap_bar(&rig).expect("the overlay draws the bar");
        let mut segments = analytics_overlay(&rig)
            .query_descendants()
            .match_type_name("FFOverlapSegment")
            .find_all();
        segments.sort_by(|a, b| a.absolute_position().x.total_cmp(&b.absolute_position().x));
        assert_eq!(segments.len(), frames - 1, "{at}: one segment per pair");
        for (i, segment) in segments.iter().enumerate() {
            assert!(segment.size().width > 0.0, "{at}: segment {i} has no width");
        }
        for (i, pair) in segments.windows(2).enumerate() {
            let apart = pair[1].absolute_position().x
                - (pair[0].absolute_position().x + pair[0].size().width);
            assert!(
                (apart - gap).abs() < 1e-3,
                "{at}: segments {i} and {} are {apart} px apart, not {gap}",
                i + 1
            );
        }
        let last = segments.last().expect("segments");
        let end = last.absolute_position().x + last.size().width;
        let bar_end = bar.absolute_position().x + bar.size().width;
        assert!(
            (end - bar_end).abs() < 1e-3,
            "{at}: the last segment ends at {end}, the bar at {bar_end}"
        );
    }
}

#[test]
fn overlap_bar_absent_without_pairs() {
    // No stack: the waiting panel alone, without a bar.
    let mut waiting = AppController::new();
    waiting.toggle_analytics();
    let rig = rig_with(waiting);
    rig.pump();
    assert_eq!(rig.app.global::<Shell>().get_analytics_state(), "waiting");
    assert!(overlap_bar(&rig).is_none());
    assert_eq!(
        rig.app
            .global::<Shell>()
            .get_analytics_segments()
            .row_count(),
        0
    );
    assert_eq!(
        labelled(&rig, "Sharp areas per image"),
        0,
        "the waiting panel stands alone, without the list heading"
    );

    // One frame: no pair, so an info panel stands in for the headings and
    // the list.
    let mut controller = controller_with_identical_frames("analytics_overlap_one", 1);
    count_now(&mut controller);
    let rig = rig_with(controller);
    rig.pump();
    assert_eq!(rig.app.global::<Shell>().get_analytics_state(), "rows");
    assert_eq!(
        rig.app.global::<Shell>().get_analytics_rows().row_count(),
        1
    );
    assert!(overlap_bar(&rig).is_none(), "a lone frame has no pair");
    assert_eq!(
        rig.app
            .global::<Shell>()
            .get_analytics_segments()
            .row_count(),
        0
    );
    assert_eq!(labelled(&rig, "Not enough images"), 1);
    assert_eq!(labelled(&rig, "Sharp areas per image"), 0);

    // Two frames: the bar block sits above the list heading.
    let mut controller = controller_with_identical_frames("analytics_overlap_two", 2);
    count_now(&mut controller);
    let rig = rig_with(controller);
    rig.pump();
    let bar = overlap_bar(&rig).expect("two frames show the bar");
    assert_eq!(labelled(&rig, "Not enough images"), 0);
    assert_eq!(list_heading_y(&rig) - bar.absolute_position().y, 68.0);
}

#[test]
fn overlap_bar_settles_when_the_count_ends() {
    let (rig, gate) = rig_counting(
        "analytics_overlap_settle",
        ["s0.tif", "s1.tif"],
        CountState::Counting,
    );
    common::settle_slide();
    // Two frames: one pair, pending until the last tile.
    assert_eq!(rig.app.global::<Shell>().get_analytics_state(), "counting");
    assert_eq!(drawn_segments(&rig), 1);
    let pending = shown_segments(&rig);
    assert_eq!(pending.len(), 1);
    assert!(
        pending[0].percent.is_empty()
            && pending[0].tooltip == [Text::plain(""), Text::plain("")]
            && !pending[0].has_data,
        "{pending:?}"
    );
    let bar = overlap_bar(&rig).expect("the bar shows while counting");
    assert_eq!(
        bar.query_descendants()
            .match_type_name("FFSpinner")
            .find_all()
            .len(),
        0,
        "no spinner in the bar block"
    );

    for _ in 0..200 {
        if rig.app.global::<Shell>().get_analytics_state() == "rows" {
            break;
        }
        gate.settle_next(&rig);
    }
    assert_eq!(
        rig.app.global::<Shell>().get_analytics_state(),
        "rows",
        "the count ended"
    );
    assert_eq!(drawn_segments(&rig), 1);
    let finished = segments_of(&rig.controller.lock().unwrap());
    assert_eq!(shown_segments(&rig), in_english(finished));
    assert_ne!(shown_segments(&rig), pending, "the final view replaced it");
    gate.finish(&rig);
}

#[test]
fn the_entry_runs_with_and_without_reduced_motion() {
    // The percent text of the last pair shows once the segments have entered.
    let shown = |rig: &Rig| labelled(rig, "100 %");
    for reduced in [false, true] {
        let mut controller = common::controller_with_frames_from(
            "mantis-512",
            &format!("analytics_overlap_entry_{reduced}"),
            8,
        );
        count_now(&mut controller);
        let rig = rig_with(controller);
        Theme::get(&rig.app).set_reduce_motion(reduced);
        let advance = |ms: u64| {
            mock_elapsed_time(Duration::from_millis(ms));
            slint::platform::update_timers_and_animations();
        };
        let entry = |at: &str| {
            if reduced {
                advance(1);
            } else {
                assert_eq!(shown(&rig), 0, "{at}: the entry waits");
                advance(100);
                assert_eq!(shown(&rig), 0, "{at}: still waiting at 100 ms");
                advance(100);
            }
            assert_eq!(shown(&rig), 1, "{at}: the segments entered");
        };
        rig.pump();
        entry(&format!("reduced motion {reduced}"));

        let at = format!("reduced motion {reduced}, closing");
        // A drawn frame reads the overlay's fade; this headless window
        // draws none, so the test reads it where a frame would.
        let overlay = analytics_overlay(&rig);
        overlay.computed_opacity();
        rig.escape();
        overlay.computed_opacity();
        if !reduced {
            advance(50);
            assert_eq!(shown(&rig), 1, "{at}: the segments hold through the exit");
            advance(100);
        }
        assert_eq!(
            shown(&rig),
            0,
            "{at}: the entry is reset once the overlay is gone"
        );

        rig.click(&rig.button("Analytics"));
        assert!(rig.open(), "{at}: the button opens it again");
        entry(&format!("reduced motion {reduced}, reopened"));
    }
}

/// The window position `dy` below the bar's top and `dx` right of the centre
/// of boundary `k`'s tick (1-based) on a bar over `frames` images.
fn boundary_point(
    bar: &ElementHandle,
    frames: usize,
    k: usize,
    dx: f32,
    dy: f32,
) -> slint::LogicalPosition {
    let (pos, width) = (bar.absolute_position(), bar.size().width);
    // The segments sit `pitch` apart with a 3 px gap; ticks are 1 px wide.
    let pitch = (width + 3.0) / (frames - 1) as f32;
    let tick_x = match k {
        1 => 0.0,
        k if k == frames => width - 1.0,
        k => (k - 1) as f32 * pitch - 2.0,
    };
    slint::LogicalPosition::new(pos.x + tick_x + 0.5 + dx, pos.y + dy)
}

/// The window position `dy` below the bar's top in the middle of segment
/// `i` (0-based) on a bar over `frames` images.
fn segment_point(bar: &ElementHandle, frames: usize, i: usize, dy: f32) -> slint::LogicalPosition {
    let (pos, width) = (bar.absolute_position(), bar.size().width);
    let pitch = (width + 3.0) / (frames - 1) as f32;
    slint::LogicalPosition::new(pos.x + i as f32 * pitch + (pitch - 3.0) / 2.0, pos.y + dy)
}

/// The overlay's per-image rows, top to bottom.
fn analytics_rows(rig: &Rig) -> Vec<ElementHandle> {
    let mut rows = analytics_overlay(rig)
        .query_descendants()
        .match_type_name("FFAnalyticsRow")
        .find_all();
    rows.sort_by(|a, b| a.absolute_position().y.total_cmp(&b.absolute_position().y));
    rows
}

/// The rows are 32 px bands on a 34 px pitch, inset 16 px from both edges of
/// the overlay.
fn assert_inset_bands(rig: &Rig, rows: usize, at: &str) {
    let overlay = analytics_overlay(rig);
    let (origin, width) = (overlay.absolute_position(), overlay.size().width);
    let bands = analytics_rows(rig);
    assert_eq!(bands.len(), rows, "{at}: one band per row");
    let top = bands[0].absolute_position().y;
    for (i, band) in bands.iter().enumerate() {
        let (pos, size) = (band.absolute_position(), band.size());
        assert_eq!(pos.x - origin.x, 16.0, "{at}: band {i} x");
        assert_eq!(size.width, width - 32.0, "{at}: band {i} width");
        assert_eq!(size.height, 32.0, "{at}: band {i} height");
        assert_eq!(pos.y - top, 34.0 * i as f32, "{at}: band {i} pitch");
    }
}

#[test]
fn analytics_rows_are_inset_bands() {
    for (width, height) in [(1440u32, 900u32), (1200, 760)] {
        for count in [2usize, 8] {
            let at = format!("stacking, {count} rows at {width}x{height}");
            let mut controller =
                controller_with_identical_frames(&format!("analytics_bands_{count}"), count);
            count_now(&mut controller);
            let rig = rig_with(controller);
            rig.app
                .window()
                .set_size(slint::PhysicalSize::new(width, height));
            rig.pump();
            assert_inset_bands(&rig, count, &at);

            let at = format!("capture, {count} rows at {width}x{height}");
            let rig = rig_with(AppController::new());
            rig.app
                .window()
                .set_size(slint::PhysicalSize::new(width, height));
            let rows: Vec<focusforge_gui::AnalyticsRowView> = (0..count)
                .map(|i| focusforge_gui::AnalyticsRowView {
                    chip: slint::Color::from_rgb_u8(120, 120, 120),
                    name: format!("{i:02}.tif").into(),
                    mm_text: format!("{i}.000 mm").into(),
                    fraction: 0.5,
                    count: 3,
                    value_state: "final".into(),
                    tinted: i % 2 == 0,
                })
                .collect();
            let shell = rig.app.global::<Shell>();
            shell.set_analytics_state("capture".into());
            shell.set_analytics_rows(slint::ModelRc::new(slint::VecModel::from(rows)));
            shell.set_analytics_open(true);
            slint::platform::update_timers_and_animations();
            assert_inset_bands(&rig, count, &at);
        }
    }
}

/// What a frame selection leaves behind: the selected frame, what the frame
/// pane shows, the image list and its scroll offset.
fn selection(
    controller: &AppController,
) -> (
    Option<PathBuf>,
    Option<focusforge_gui::canvas::FrameView>,
    focusforge_gui::images::ImagesModel,
    f32,
) {
    (
        controller.selected_frame_path(),
        controller.selected_frame_view(),
        controller.images_panel(),
        controller.images_scroll_y(),
    )
}

/// The file name of the selected frame.
fn selected_name(controller: &AppController) -> String {
    controller
        .selected_frame_path()
        .expect("a frame is selected")
        .file_name()
        .expect("a frame path names a file")
        .to_string_lossy()
        .into_owned()
}

/// A click on frame `frame`'s row of the image list.
fn dock_click(controller: &mut AppController, frame: usize) {
    let row = controller
        .images_panel()
        .row_of_frame(frame)
        .expect("the frame has a row");
    controller.select_image_row(row);
}

/// Asserts the selection an Analytics click on `frame` left equals the one a
/// dock click on the same frame's row leaves, coming from frame `other`.
fn assert_dock_equivalent(controller: &mut AppController, frame: usize, other: usize, at: &str) {
    let after = selection(controller);
    dock_click(controller, other);
    dock_click(controller, frame);
    assert_eq!(selection(controller), after, "{at}: as a dock click");
}

#[test]
fn overlap_bar_ticks_every_boundary() {
    // (frames, numbered boundaries)
    for (frames, numbered) in [(8, 8), (61, 13)] {
        let mut controller =
            controller_with_identical_frames(&format!("analytics_ticks_{frames}"), frames);
        count_now(&mut controller);
        let rig = rig_with(controller);
        rig.pump();

        let at = format!("{frames} frames");
        let ticks = |w: f32, h: f32| -> Vec<f32> {
            overlap_bar(&rig)
                .expect("the overlay draws the bar")
                .query_descendants()
                .match_type_name("Rectangle")
                .find_all()
                .into_iter()
                .filter(|r| r.size() == slint::LogicalSize::new(w, h))
                .map(|r| r.absolute_position().x)
                .collect()
        };
        let (marked, plain) = (ticks(1.0, 3.0), ticks(1.0, 2.0));
        assert_eq!(boundary_numbers(&rig).len(), numbered, "{at}");
        assert_eq!(marked.len(), numbered, "{at}: a 1 x 3 tick per number");
        assert_eq!(
            plain.len(),
            frames - numbered,
            "{at}: a 1 x 2 tick on the rest"
        );
        let mut xs: Vec<f32> = marked.into_iter().chain(plain).collect();
        xs.sort_by(f32::total_cmp);
        xs.dedup();
        assert_eq!(xs.len(), frames, "{at}: one tick per boundary");
    }
}

#[test]
fn boundary_click_selects_its_frame() {
    // Per bar: (boundary, x from its tick's centre, y below the bar's top,
    // what the click lands on). The bar is 20 px high, its ticks start at
    // y 20 and its numbers fill y 22 to 36.
    type Click = (usize, f32, f32, &'static str);
    let cases: [(usize, &[Click]); 2] = [
        (
            8,
            &[
                (8, 0.0, 10.0, "the last boundary at the bar's right end"),
                (1, 0.0, 10.0, "boundary 1 at the bar's left end"),
                (5, 8.0, 29.0, "the number 5 beside its tick"),
                (3, 0.0, 10.0, "the gap between segments 2-3 and 3-4"),
            ],
        ),
        (61, &[(12, 0.0, 21.0, "the plain tick of boundary 12")]),
    ];
    for (frames, clicks) in cases {
        let mut controller =
            controller_with_identical_frames(&format!("analytics_boundary_click_{frames}"), frames);
        count_now(&mut controller);
        let rig = rig_with(controller);
        rig.pump();
        common::settle_slide();
        let bar = overlap_bar(&rig).expect("the overlay draws the bar");

        for &(k, dx, dy, what) in clicks {
            let at = format!("{frames} frames, {what}");
            let expected = format!("{:02}.tif", k - 1);
            assert_ne!(
                selected_name(&rig.controller.lock().unwrap()),
                expected,
                "{at}: not selected before"
            );
            rig.click_at(boundary_point(&bar, frames, k, dx, dy));
            assert!(rig.open(), "{at}: the overlay stays open");
            let mut controller = rig.controller.lock().unwrap();
            assert_eq!(selected_name(&controller), expected, "{at}");
            assert_dock_equivalent(&mut controller, k - 1, k % frames, &at);
        }
    }
}

#[test]
fn row_click_selects_its_frame() {
    let mut controller = controller_with_identical_frames("analytics_row_click", 8);
    count_now(&mut controller);
    let rig = rig_with(controller);
    rig.pump();
    common::settle_slide();
    let rows = analytics_rows(&rig);
    assert_eq!(rows.len(), 8);
    rig.click(&rows[5]);
    assert!(rig.open(), "finished rows: the overlay stays open");
    let mut controller = rig.controller.lock().unwrap();
    assert_eq!(selected_name(&controller), "05.tif", "finished rows");
    assert_dock_equivalent(&mut controller, 5, 0, "finished rows");
    drop(controller);

    let (rig, gate) = rig_counting(
        "analytics_row_click_counting",
        ["s0.tif", "s1.tif"],
        CountState::Pending,
    );
    common::settle_slide();
    assert_eq!(rig.app.global::<Shell>().get_analytics_state(), "counting");
    assert_eq!(selected_name(&rig.controller.lock().unwrap()), "s0.tif");
    rig.click(&analytics_rows(&rig)[1]);
    assert!(rig.open(), "counting rows: the overlay stays open");
    assert_eq!(
        selected_name(&rig.controller.lock().unwrap()),
        "s1.tif",
        "counting rows"
    );
    gate.finish(&rig);
}

#[test]
fn analytics_click_scrolls_the_image_list_to_the_frame() {
    let mut controller = controller_with_identical_frames("analytics_click_scroll", 20);
    count_now(&mut controller);
    let panel = controller.images_panel();
    let span = |frame: usize| {
        let row = &panel.rows[panel.row_of_frame(frame).expect("every frame has a row")];
        (row.top, row.top + row.height)
    };
    let viewport = 4.5 * (span(0).1 - span(0).0);
    controller.set_images_viewport_height(viewport);
    assert_eq!(controller.images_scroll_y(), 0.0);

    controller.select_analytics_frame(15);
    assert_eq!(selected_name(&controller), "15.tif");
    assert_eq!(
        controller.images_scroll_y(),
        span(15).1 - viewport,
        "down: the row's bottom meets the viewport's"
    );
    let shown = controller.images_scroll_y();
    controller.select_analytics_frame(13);
    assert_eq!(selected_name(&controller), "13.tif");
    assert_eq!(
        controller.images_scroll_y(),
        shown,
        "a row in view: no move"
    );
    controller.select_analytics_frame(3);
    assert_eq!(
        controller.images_scroll_y(),
        span(3).0,
        "up: the row's top meets the viewport's"
    );
    assert!(controller.analytics_open());

    // A folded Frames group unfolds, then scrolls to the row.
    let mut controller = common::fused_tab("analytics_click_unfold", 1);
    count_now(&mut controller);
    let names: Vec<String> = common::frame_rows(&controller)
        .into_iter()
        .map(|row| row.name)
        .collect();
    let heading = controller
        .images_panel()
        .rows
        .iter()
        .position(|row| row.kind == focusforge_gui::images::RowKind::FramesHeading)
        .expect("a fused tab lists its frames under a heading");
    controller.select_image_row(heading);
    assert_eq!(controller.images_panel().row_of_frame(2), None, "folded");
    let viewport = controller.images_panel().rows[heading].height;
    controller.set_images_viewport_height(viewport);

    controller.select_analytics_frame(2);
    assert_eq!(selected_name(&controller), names[2]);
    let panel = controller.images_panel();
    let row = &panel.rows[panel.row_of_frame(2).expect("the click unfolds Frames")];
    assert_eq!(
        controller.images_scroll_y(),
        row.top + row.height - viewport,
        "unfolded: the row scrolls into view"
    );
}

#[test]
fn analytics_clicks_outside_a_boundary_or_row_are_ignored() {
    // A segment body: its tooltip on hover, no selection on a click.
    let mut controller = controller_with_identical_frames("analytics_ignored_body", 8);
    count_now(&mut controller);
    let rig = rig_with(controller);
    rig.pump();
    common::settle_slide();
    let bar = overlap_bar(&rig).expect("the overlay draws the bar");
    let tooltip = rig
        .app
        .global::<Shell>()
        .get_analytics_segments()
        .row_data(2)
        .unwrap()
        .tooltip;
    assert!(!tooltip.is_empty());
    let before = selection(&rig.controller.lock().unwrap());
    let body = segment_point(&bar, 8, 2, 10.0);
    rig.event(WindowEvent::PointerMoved { position: body });
    assert_eq!(
        labelled(&rig, &tooltip),
        1,
        "the pair's tooltip shows on hover"
    );
    rig.click_at(body);
    assert_eq!(
        selection(&rig.controller.lock().unwrap()),
        before,
        "a segment body"
    );
    assert_eq!(labelled(&rig, &tooltip), 1, "the tooltip stays");
    rig.app.global::<Shell>().invoke_analytics_frame_chosen(-1);
    rig.pump();
    assert_eq!(
        selection(&rig.controller.lock().unwrap()),
        before,
        "no image"
    );

    // A pending bar: a click on its last boundary changes nothing.
    let (rig, gate) = rig_counting(
        "analytics_ignored_pending",
        ["s0.tif", "s1.tif"],
        CountState::Pending,
    );
    common::settle_slide();
    let bar = overlap_bar(&rig).expect("the pending bar shows");
    let before = selection(&rig.controller.lock().unwrap());
    rig.click_at(boundary_point(&bar, 2, 2, 0.0, 10.0));
    assert!(rig.open());
    assert_eq!(
        selection(&rig.controller.lock().unwrap()),
        before,
        "a pending bar"
    );
    gate.finish(&rig);

    // Past the frame count, and a view counted for another tab.
    let mut controller = common::controller_with_two_stacks("analytics_ignored_stale");
    count_now(&mut controller);
    let before = selection(&controller);
    controller.select_analytics_frame(2);
    controller.select_analytics_frame(usize::MAX);
    assert_eq!(selection(&controller), before, "past the last frame");
    assert!(
        controller.toggle_analytics().is_none(),
        "closing starts nothing"
    );
    controller.select_project(0);
    assert_eq!(
        rows_of(&controller).len(),
        2,
        "the view still counts the second tab"
    );
    let before = selection(&controller);
    controller.select_analytics_frame(1);
    assert_eq!(selection(&controller), before, "another tab's view");

    // One frame: no bar, and an info panel in place of the list.
    let mut controller = controller_with_identical_frames("analytics_ignored_one", 1);
    count_now(&mut controller);
    let rig = rig_with(controller);
    rig.pump();
    assert!(overlap_bar(&rig).is_none());
    assert_eq!(labelled(&rig, "Not enough images"), 1);
}

/// The overlap bar's selection marker as drawn now: the x of its 2 x 28 line
/// from the bar's left edge, `None` without a bar or a marker. The read is a
/// drawn frame's, so a slide a change started runs from here.
fn marker_x(rig: &Rig) -> Option<f32> {
    let bar = overlap_bar(rig)?;
    let origin = bar.absolute_position();
    let lines: Vec<ElementHandle> = bar
        .query_descendants()
        .match_type_name("Rectangle")
        .find_all()
        .into_iter()
        .filter(|r| r.size() == slint::LogicalSize::new(2.0, 28.0))
        .collect();
    let triangles = bar.query_descendants().match_type_name("Path").find_all();
    assert!(
        lines.len() <= 1 && triangles.len() == lines.len(),
        "one marker at most, a line and a triangle: {} lines, {} triangles",
        lines.len(),
        triangles.len()
    );
    let (line, triangle) = (lines.first()?, &triangles[0]);
    let (line_at, triangle_at) = (line.absolute_position(), triangle.absolute_position());
    assert_eq!(triangle.size(), slint::LogicalSize::new(10.0, 7.0));
    assert!(
        (line_at.y + 3.0 - origin.y).abs() < 0.01,
        "the line starts 3 px above the bar"
    );
    assert!(
        (triangle_at.y + 7.0 - line_at.y).abs() < 0.01,
        "the triangle's apex sits on the line's top"
    );
    assert!(
        (triangle_at.x + 5.0 - (line_at.x + 1.0)).abs() < 0.01,
        "the triangle is centred on the line"
    );
    Some(line_at.x - origin.x)
}

/// Where the marker's line sits on boundary `k` (1-based) of `bar` over
/// `frames` images: centred on the tick, kept inside the bar.
fn marker_line_x(bar: &ElementHandle, frames: usize, k: usize) -> f32 {
    let tick_centre = boundary_point(bar, frames, k, 0.0, 0.0).x - bar.absolute_position().x;
    (tick_centre - 1.0).clamp(0.0, bar.size().width - 2.0)
}

/// The boundary (1-based) the marker rests on once its slide has settled.
fn marker(rig: &Rig) -> Option<usize> {
    marker_x(rig);
    common::settle_slide();
    let x = marker_x(rig)?;
    let bar = overlap_bar(rig)?;
    let frames = rig.app.global::<Shell>().get_analytics_rows().row_count();
    let k = (1..=frames).find(|&k| (marker_line_x(&bar, frames, k) - x).abs() < 0.01);
    Some(k.unwrap_or_else(|| panic!("the marker at x {x} sits on no boundary of {frames}")))
}

/// The overlay's rows, top to bottom, that draw the selected look's tint.
fn highlighted_rows(rig: &Rig) -> Vec<usize> {
    analytics_rows(rig)
        .iter()
        .enumerate()
        .filter(|(_, row)| {
            row.query_descendants()
                .match_id("FFAnalyticsRow::tint")
                .find_first()
                .is_some()
        })
        .map(|(i, _)| i)
        .collect()
}

/// Asserts frame `frame` is the marked one: the controller's read, the
/// marker on boundary `frame + 1` with its number shown, the row highlight.
fn assert_marked(rig: &Rig, frame: usize, at: &str) {
    assert_eq!(
        rig.controller.lock().unwrap().analytics_selected_frame(),
        Some(frame),
        "{at}"
    );
    assert_eq!(marker(rig), Some(frame + 1), "{at}: the marker");
    assert_eq!(highlighted_rows(rig), [frame], "{at}: the highlighted row");
    assert!(
        boundary_numbers(rig)
            .iter()
            .any(|&(n, _)| n as usize == frame + 1),
        "{at}: the marked boundary's number shows"
    );
}

/// Asserts no frame is marked, in the controller and in the window.
fn assert_unmarked(rig: &Rig, at: &str) {
    assert_eq!(
        rig.controller.lock().unwrap().analytics_selected_frame(),
        None,
        "{at}"
    );
    assert_eq!(marker(rig), None, "{at}: no marker");
    assert!(highlighted_rows(rig).is_empty(), "{at}: no highlighted row");
}

/// Runs `f` on the rig's controller and pushes the result to the window.
fn with(rig: &Rig, f: impl FnOnce(&mut AppController)) {
    f(&mut rig.controller.lock().unwrap());
    rig.pump();
}

/// A click on the first Results row of the image list.
fn results_click(controller: &mut AppController) {
    let row = controller
        .images_panel()
        .rows
        .iter()
        .position(|row| row.kind == focusforge_gui::images::RowKind::Checkpoint)
        .expect("the image list shows a Results row");
    controller.select_image_row(row);
}

/// Joins the count the last frame list or tab change started, if any, and
/// shows its result.
fn settle_recount(rig: &Rig) {
    let worker = rig.controller.lock().unwrap().take_analytics_worker();
    if let Some(worker) = worker {
        worker.join().expect("the count worker did not panic");
    }
    with(rig, |c| c.settle_analytics());
}

#[test]
fn selected_frame_marks_its_boundary_and_row() {
    // Stacking, eight counted frames: each way to select a frame.
    let mut controller = controller_with_identical_frames("analytics_marks_8", 8);
    count_now(&mut controller);
    let rig = rig_with(controller);
    rig.pump();
    common::settle_slide();
    assert_marked(&rig, 0, "the first frame, selected on load");
    with(&rig, |c| dock_click(c, 7));
    assert_marked(&rig, 7, "a dock click on the last frame");
    with(&rig, |c| c.select_frame(3));
    assert_marked(&rig, 3, "select_frame on an inner frame");
    with(&rig, |c| c.select_adjacent_image_row(1));
    assert_marked(&rig, 4, "an arrow step down");
    rig.click(&analytics_rows(&rig)[2]);
    assert_marked(&rig, 2, "an Analytics row click");
    let bar = overlap_bar(&rig).expect("the overlay draws the bar");
    rig.click_at(boundary_point(&bar, 8, 1, 0.0, 10.0));
    assert_marked(&rig, 0, "an Analytics click on boundary 1");

    // 61 frames: a selected plain boundary shows its number, the shown
    // numbers within 40 px of it hide, every tick stays.
    let mut controller = controller_with_identical_frames("analytics_marks_61", 61);
    count_now(&mut controller);
    let rig = rig_with(controller);
    rig.pump();
    common::settle_slide();
    let numbers = |rig: &Rig| -> Vec<u32> {
        let mut numbers: Vec<u32> = boundary_numbers(rig).into_iter().map(|(n, _)| n).collect();
        numbers.sort_unstable();
        numbers
    };
    let unselected = numbers(&rig);
    assert!(!unselected.contains(&12), "boundary 12 is a plain tick");
    with(&rig, |c| c.select_frame(11));
    assert_marked(&rig, 11, "61 frames, plain boundary 12");
    let bar = overlap_bar(&rig).expect("the overlay draws the bar");
    let tick = |k: u32| boundary_point(&bar, 61, k as usize, 0.0, 0.0).x;
    let mut expected: Vec<u32> = unselected
        .iter()
        .copied()
        .filter(|&k| (tick(k) - tick(12)).abs() >= 40.0)
        .chain([12])
        .collect();
    expected.sort_unstable();
    assert!(
        expected.len() <= unselected.len(),
        "a number near boundary 12 hides: {expected:?}"
    );
    assert_eq!(numbers(&rig), expected, "61 frames, boundary 12 selected");
    let mut ticks: Vec<f32> = bar
        .query_descendants()
        .match_type_name("Rectangle")
        .find_all()
        .into_iter()
        .filter(|r| r.size().width == 1.0 && [2.0, 3.0].contains(&r.size().height))
        .map(|r| r.absolute_position().x)
        .collect();
    ticks.sort_by(f32::total_cmp);
    ticks.dedup();
    assert_eq!(ticks.len(), 61, "61 frames: every tick stays");

    // The counting state: the marker sits on the pending bar.
    let mut controller = controller_with_identical_frames("analytics_marks_counting", 8);
    controller.set_analytics_hold(Duration::from_secs(30));
    controller
        .toggle_analytics()
        .expect("opening over a stack starts a count");
    let rig = rig_with(controller);
    rig.pump();
    common::settle_slide();
    assert_eq!(rig.app.global::<Shell>().get_analytics_state(), "counting");
    for frame in [7, 0, 5] {
        with(&rig, |c| c.select_frame(frame));
        assert_marked(&rig, frame, &format!("counting, frame {frame}"));
    }

    // Editor mode, three frames.
    let mut controller = common::editor_controller("analytics_marks_editor");
    count_now(&mut controller);
    let rig = rig_with(controller);
    rig.pump();
    common::settle_slide();
    for frame in [2, 0] {
        with(&rig, |c| dock_click(c, frame));
        assert_marked(
            &rig,
            frame,
            &format!("editor, a dock click on frame {frame}"),
        );
    }
    rig.click(&analytics_rows(&rig)[1]);
    assert_marked(&rig, 1, "editor, an Analytics row click");
}

#[test]
fn selection_change_keeps_the_rows() {
    let mut controller = controller_with_identical_frames("analytics_selection_keeps_rows", 8);
    controller.select_frame(3);
    count_now(&mut controller);
    let rig = rig_with(controller);
    rig.pump();
    common::settle_slide();
    assert_marked(&rig, 3, "the start");
    let models = || {
        (
            rig.app.global::<Shell>().get_analytics_rows(),
            rig.app.global::<Shell>().get_analytics_segments(),
            rig.app.global::<Shell>().get_analytics_boundary_tooltips(),
        )
    };
    let data = || {
        let (rows, segments, tooltips) = models();
        (
            rows.iter().collect::<Vec<_>>(),
            segments.iter().collect::<Vec<_>>(),
            tooltips.iter().collect::<Vec<_>>(),
        )
    };
    let (before, before_data, handles) = (models(), data(), analytics_rows(&rig));

    type Step = (&'static str, fn(&mut AppController), usize);
    let steps: [Step; 2] = [
        ("a dock click", |c| dock_click(c, 6), 6),
        ("an arrow step up", |c| c.select_adjacent_image_row(-1), 5),
    ];
    for (at, step, frame) in steps {
        with(&rig, step);
        assert_marked(&rig, frame, at);
        let after = models();
        assert!(
            after.0 == before.0 && after.1 == before.1 && after.2 == before.2,
            "{at}: the same row, segment and tooltip models"
        );
        assert_eq!(data(), before_data, "{at}: the same row data");
        assert!(
            handles.iter().all(ElementHandle::is_valid),
            "{at}: the row elements stay"
        );
        assert_eq!(
            rig.app.global::<Shell>().get_analytics_state(),
            "rows",
            "{at}: no entry restart"
        );
    }
}

#[test]
fn marker_follows_tab_switch_and_reorder() {
    // The second tab (two frames, active) selects frame 1, the first tab
    // (three frames) frame 2.
    let mut controller = common::controller_with_two_stacks("analytics_marker_tabs");
    controller.select_frame(1);
    controller.select_project(0);
    controller.select_frame(2);
    count_now(&mut controller);
    let rig = rig_with(controller);
    rig.pump();
    common::settle_slide();
    assert_marked(&rig, 2, "the first tab");
    with(&rig, |c| c.select_project(1));
    assert_marked(&rig, 1, "switched to the second tab");
    settle_recount(&rig);
    assert_marked(&rig, 1, "the second tab, counted");
    with(&rig, |c| c.select_project(0));
    settle_recount(&rig);
    assert_marked(&rig, 2, "back on the first tab");

    // A reorder: the marker follows the selected file through the recount.
    let name = selected_name(&rig.controller.lock().unwrap());
    let position = |rig: &Rig| {
        let controller = rig.controller.lock().unwrap();
        assert_eq!(
            selected_name(&controller),
            name,
            "the same file stays selected"
        );
        controller
            .frame_paths()
            .expect("a tab is open")
            .iter()
            .position(|path| {
                path.file_name()
                    .is_some_and(|n| n.to_string_lossy() == name)
            })
            .expect("the file is in the list")
    };
    type Reorder = (&'static str, fn(&mut AppController), usize);
    let reorders: [Reorder; 2] = [
        ("moved to the top", |c| c.move_frame(2, 0), 0),
        (
            "sorted by name",
            |c| c.set_frame_sort(focusforge_gui::images::FrameSort::Name),
            2,
        ),
    ];
    for (at, reorder, frame) in reorders {
        with(&rig, reorder);
        assert_eq!(position(&rig), frame, "{at}");
        assert_eq!(
            rig.app.global::<Shell>().get_analytics_state(),
            "counting",
            "{at}: recounting"
        );
        assert_marked(&rig, frame, &format!("{at}, counting"));
        settle_recount(&rig);
        assert_marked(&rig, frame, &format!("{at}, counted"));
    }
}

#[test]
fn no_marker_without_a_selected_frame() {
    // No tab: the waiting panel.
    let mut controller = AppController::new();
    controller.toggle_analytics();
    let rig = rig_with(controller);
    rig.pump();
    common::settle_slide();
    assert_eq!(rig.app.global::<Shell>().get_analytics_state(), "waiting");
    assert_unmarked(&rig, "waiting");

    // A failed count.
    let root = common::tree("analytics_no_marker_failed_frames");
    for i in 0..3 {
        common::copy_frame(&root, &format!("{i:02}.tif"), i);
    }
    let mut controller = AppController::new();
    assert!(matches!(
        common::open_and_settle(&mut controller, std::slice::from_ref(&root)),
        focusforge_gui::OpenOutcome::Opened(_)
    ));
    controller.set_scratch_root_for_test(common::tree("analytics_no_marker_failed_scratch"));
    std::fs::remove_file(root.join("01.tif")).unwrap();
    count_now(&mut controller);
    let rig = rig_with(controller);
    rig.pump();
    assert_eq!(rig.app.global::<Shell>().get_analytics_state(), "failed");
    assert_unmarked(&rig, "failed");

    // One frame: the info panel.
    let mut controller = controller_with_identical_frames("analytics_no_marker_one", 1);
    count_now(&mut controller);
    let rig = rig_with(controller);
    rig.pump();
    assert_eq!(labelled(&rig, "Not enough images"), 1);
    assert_unmarked(&rig, "one frame");

    // The editor's brush source is a checkpoint; a frame click brings the
    // marker back.
    let mut controller = common::editor_controller("analytics_no_marker_editor");
    count_now(&mut controller);
    let rig = rig_with(controller);
    rig.pump();
    common::settle_slide();
    with(&rig, results_click);
    assert!(rig.controller.lock().unwrap().source_checkpoint().is_some());
    assert_unmarked(&rig, "editor, a checkpoint as the source");
    with(&rig, |c| dock_click(c, 1));
    assert_marked(&rig, 1, "editor, a frame click after the checkpoint");

    // A Results choice is shared by both modes: it survives a mode switch in
    // both directions without a marker; a frame click brings the marker back.
    let mut controller = common::fused_tab("analytics_no_marker_view", 1);
    common::stop_editing(&mut controller);
    count_now(&mut controller);
    let rig = rig_with(controller);
    rig.pump();
    common::settle_slide();
    with(&rig, results_click);
    assert_unmarked(&rig, "stacking, a chosen result");
    with(&rig, |c| assert!(c.set_mode(ShellMode::Editor)));
    assert_unmarked(&rig, "editor, after the stacking choice");
    assert!(rig.controller.lock().unwrap().source_checkpoint().is_some());
    with(&rig, common::stop_editing);
    assert_unmarked(&rig, "stacking, after the editor");
    with(&rig, results_click);
    assert_unmarked(&rig, "stacking, a second choice");
    with(&rig, |c| dock_click(c, 2));
    assert_marked(&rig, 2, "stacking, a frame click after the choice");
}

#[test]
fn marker_across_exclusion() {
    let mut controller = controller_with_identical_frames("analytics_marker_exclusion", 8);
    controller.select_frame(5);
    count_now(&mut controller);
    let rig = rig_with(controller);
    rig.pump();
    common::settle_slide();
    assert_marked(&rig, 5, "before");
    with(&rig, |c| c.toggle_frame_excluded(5));
    assert!(common::frame_rows(&rig.controller.lock().unwrap())[5].excluded);
    assert_marked(&rig, 5, "excluded");
    with(&rig, |c| c.toggle_frame_excluded(5));
    assert!(!common::frame_rows(&rig.controller.lock().unwrap())[5].excluded);
    assert_marked(&rig, 5, "included again");
}

#[test]
fn the_marker_slides_between_boundaries() {
    let advance = |ms: u64| {
        mock_elapsed_time(Duration::from_millis(ms));
        slint::platform::update_timers_and_animations();
    };
    let near = |x: Option<f32>, expected: f32| x.is_some_and(|x| (x - expected).abs() < 0.01);
    for reduced in [false, true] {
        let at = format!("reduced motion {reduced}");
        let mut controller = common::fused_tab(&format!("analytics_marker_slide_{reduced}"), 1);
        count_now(&mut controller);
        let rig = rig_with(controller);
        Theme::get(&rig.app).set_reduce_motion(reduced);
        rig.pump();
        common::settle_slide();
        let bar = overlap_bar(&rig).expect("the overlay draws the bar");
        let line = |k: usize| marker_line_x(&bar, 3, k);
        assert!(near(marker_x(&rig), line(1)), "{at}: at rest on boundary 1");

        with(&rig, |c| c.select_frame(2));
        let start = marker_x(&rig);
        if reduced {
            assert!(near(start, line(3)), "{at}: jumps, at {start:?}");
        } else {
            assert!(
                near(start, line(1)),
                "{at}: starts on boundary 1, at {start:?}"
            );
            advance(50);
            let mid = marker_x(&rig).expect("the marker stays while it slides");
            assert!(
                mid > line(1) && mid < line(3),
                "{at}: mid-slide at {mid}, from {} to {}",
                line(1),
                line(3)
            );
            advance(100);
            let end = marker_x(&rig);
            assert!(
                near(end, line(3)),
                "{at}: on boundary 3 after 150 ms: {end:?}"
            );
        }

        // From no marker the marker appears in place.
        with(&rig, results_click);
        assert_eq!(marker_x(&rig), None, "{at}: a checkpoint as the source");
        with(&rig, |c| dock_click(c, 1));
        let shown = marker_x(&rig);
        assert!(
            near(shown, line(2)),
            "{at}: appears on boundary 2, at {shown:?}"
        );
    }
}

/// A refresh that changes no tab notifies no row and keeps the tab model.
#[test]
fn project_tab_refresh_notifies_no_unchanged_row() {
    if common::ran_in_child("analytics_overlay::project_tab_refresh_notifies_no_unchanged_row") {
        return;
    }
    focusforge_core::timing::enable_trace_accounting();
    let notified = || {
        focusforge_core::timing::timing_snapshot()
            .expect("trace accounting is enabled")
            .row_updates
    };
    for tabs in [3usize, 1] {
        let mut controller = AppController::new();
        for tab in 0..tabs {
            let root = common::tree(&format!("tab_refresh_{tabs}_{tab}"));
            for i in 0..2 {
                std::fs::copy(
                    common::fixture_frame("mantis-64", i),
                    root.join(format!("{i:02}.tif")),
                )
                .expect("fixture frame must copy");
            }
            common::open_and_settle(&mut controller, &[root]);
        }
        let rig = rig_with(controller);
        rig.pump();
        let model = rig.app.global::<Shell>().get_project_tabs();
        assert_eq!(model.row_count(), tabs, "{tabs} tabs");
        let start = notified();
        focusforge_gui::bridge::push_projects(&rig.app, &rig.controller);
        assert_eq!(notified() - start, 0, "{tabs} tabs: no row notified");
        assert!(
            rig.app.global::<Shell>().get_project_tabs() == model,
            "{tabs} tabs: the tab model is kept"
        );
    }
}
