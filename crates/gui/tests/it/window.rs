// SPDX-License-Identifier: GPL-3.0-only

//! Windowed tests: they launch the real binary, so they need a compositor
//! and a GPU adapter. Guarded on `DISPLAY`/`WAYLAND_DISPLAY`, printing an
//! explicit skip line and passing rather than reddening
//! `cargo test --workspace` on a headless gate host.

use crate::common;
use focusforge_gui::Shell;
use slint::ComponentHandle as _;
#[cfg(feature = "mcp")]
use std::io::{Read, Write};
#[cfg(feature = "mcp")]
use std::net::{TcpListener, TcpStream};
#[cfg(feature = "mcp")]
use std::process::Stdio;
use std::time::{Duration, Instant};

use common::has_display;

/// Spawns every command before awaiting any, so the windows open together,
/// and returns the outputs in command order.
fn run_together(commands: Vec<std::process::Command>) -> Vec<std::process::Output> {
    let children: Vec<_> = commands
        .into_iter()
        .map(|mut command| {
            command
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .expect("launch focusforge-gui")
        })
        .collect();
    children
        .into_iter()
        .map(|child| child.wait_with_output().expect("await focusforge-gui"))
        .collect()
}

#[test]
fn comparison_window_geometry() {
    use focusforge_gui::ComparisonWindow;
    use i_slint_backend_testing::ElementQuery;
    use slint::ComponentHandle;

    common::init_window_backend();
    let window = ComparisonWindow::new().unwrap();
    window.window().set_size(slint::PhysicalSize::new(820, 600));
    let rect = |id| {
        let element = ElementQuery::from_root(&window)
            .match_id(id)
            .find_first()
            .unwrap_or_else(|| panic!("missing {id}"));
        let position = element.absolute_position();
        let size = element.size();
        (position.x, position.y, size.width, size.height)
    };
    assert_eq!(rect("ComparisonWindow::bar"), (0.0, 0.0, 820.0, 28.0));
    assert_eq!(rect("ComparisonWindow::pane"), (1.0, 29.0, 818.0, 570.0));
}

/// The detached Live pane's placeholder is the docked pane's bare form: the
/// same size for the same words, not the card.
#[test]
fn detached_live_placeholder_is_bare() {
    use focusforge_gui::{AppWindow, ComparisonWindow, Shell};
    use i_slint_backend_testing::ElementQuery;
    use slint::ComponentHandle;

    common::init_window_backend();
    let app = AppWindow::new().unwrap();
    app.window().set_size(slint::PhysicalSize::new(1440, 900));
    app.global::<Shell>().set_show_empty_state(false);
    app.global::<Shell>().set_live_stack_selected(true);
    let docked = ElementQuery::from_root(&app)
        .match_id("FFCanvas::live-frame-placeholder")
        .find_first()
        .expect("the docked placeholder")
        .size();

    let window = ComparisonWindow::new().unwrap();
    window.window().set_size(slint::PhysicalSize::new(820, 600));
    window.set_live_pane("frame".into());
    let detached = ElementQuery::from_root(&window)
        .match_id("ComparisonWindow::live-placeholder")
        .find_first()
        .expect("the detached placeholder")
        .size();
    assert_eq!(detached, docked);
}

/// The tooltips `root` shows.
fn shown_tooltips(
    root: &impl i_slint_backend_testing::ElementRoot,
) -> Vec<i_slint_backend_testing::ElementHandle> {
    i_slint_backend_testing::ElementQuery::from_root(root)
        .match_predicate(|element| element.type_name().as_deref() == Some("FFTooltip"))
        .find_all()
}

/// A tooltip's words, then its shortcut caps.
fn tooltip_texts(tooltip: &i_slint_backend_testing::ElementHandle) -> Vec<String> {
    tooltip
        .query_descendants()
        .match_type_name("Text")
        .find_all()
        .iter()
        .filter_map(|text| text.accessible_label())
        .map(|label| label.to_string())
        .collect()
}

/// Rests the pointer on `control` for the tooltip delay and returns the
/// shown tooltip's text and its `(x, y, width, height)`.
fn hover_tooltip(
    window: &slint::Window,
    root: &impl i_slint_backend_testing::ElementRoot,
    control: &i_slint_backend_testing::ElementHandle,
) -> (String, (f32, f32, f32, f32)) {
    use slint::platform::WindowEvent;

    window.dispatch_event(WindowEvent::PointerMoved {
        position: common::element_center(control),
    });
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(600));
    let shown = shown_tooltips(root);
    let tooltip = shown
        .first()
        .expect("hovering the control shows its tooltip through the control's own touch area");
    let text = tooltip_texts(tooltip)
        .into_iter()
        .next()
        .expect("the tooltip holds its text");
    let position = tooltip.absolute_position();
    let size = tooltip.size();
    (text, (position.x, position.y, size.width, size.height))
}

// tier: synthetic; layer: GUI view
#[test]
fn icon_button_tooltip() {
    use focusforge_gui::AppWindow;
    use i_slint_backend_testing::{ElementQuery, mock_elapsed_time};
    use slint::platform::WindowEvent;

    common::init_window_backend();
    let app = AppWindow::new().unwrap();
    app.window().set_size(slint::PhysicalSize::new(1440, 900));
    let control = |label: &str| {
        ElementQuery::from_root(&app)
            .match_accessible_label(label)
            .find_first()
            .unwrap_or_else(|| panic!("no control {label:?}"))
    };
    let rest_on = |label: &str, millis| {
        app.window().dispatch_event(WindowEvent::PointerMoved {
            position: common::element_center(&control(label)),
        });
        mock_elapsed_time(Duration::from_millis(millis));
    };

    rest_on("Notifications", 300);
    assert!(shown_tooltips(&app).is_empty(), "shown before the delay");
    mock_elapsed_time(Duration::from_millis(300));
    let shown = shown_tooltips(&app);
    assert_eq!(shown.len(), 1, "the bell's tooltip");
    assert_eq!(tooltip_texts(&shown[0]), ["Show notifications"]);
    let (at, size) = (shown[0].absolute_position(), shown[0].size());
    assert!(
        at.x >= 0.0 && at.y >= 0.0 && at.x + size.width <= 1440.0 && at.y + size.height <= 900.0,
        "the tooltip at {at:?} sized {size:?} lies inside the window"
    );
    app.window().dispatch_event(WindowEvent::PointerMoved {
        position: slint::LogicalPosition::new(720.0, 100.0),
    });
    mock_elapsed_time(Duration::from_millis(600));
    assert!(
        shown_tooltips(&app).is_empty(),
        "stays after the pointer left"
    );

    // A control without a tooltip text shows nothing.
    app.global::<Shell>().set_show_empty_state(false);
    app.global::<Shell>().set_project_loaded(true);
    rest_on("Stacking", 600);
    assert!(shown_tooltips(&app).is_empty(), "an empty tooltip shows");
}

// tier: synthetic; layer: GUI view
#[test]
fn an_open_list_hides_the_tooltip_of_its_button() {
    common::init_window_backend();
    let app = focusforge_gui::AppWindow::new().unwrap();
    app.window().set_size(slint::PhysicalSize::new(1440, 900));
    let shell = app.global::<Shell>();
    shell.set_show_empty_state(false);
    shell.set_project_loaded(true);
    shell.set_overlay_available(true);
    let check = |id: &str, dock_tab: &str, set_open: &dyn Fn(bool)| {
        shell.set_dock_tab(dock_tab.into());
        let button = i_slint_backend_testing::ElementQuery::from_root(&app)
            .match_id(id)
            .find_first()
            .unwrap_or_else(|| panic!("{id} is mounted"));
        hover_tooltip(app.window(), &app, &button);
        set_open(true);
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(600));
        assert!(shown_tooltips(&app).is_empty(), "{id}: over its open list");
        set_open(false);
    };
    check("FFImagesPanel::sort-button", "images", &|open| {
        shell.set_images_sort_menu_open(open)
    });
    check("FFBottomBar::overlay-selector", "images", &|open| {
        shell.set_overlay_mode_menu_open(open)
    });
}

// tier: synthetic; layer: GUI view
#[test]
fn jog_tooltips_follow_the_step_size() {
    use focusforge_gui::input_map::Action;
    use focusforge_gui::{AppController, AppWindow, JogBarView};
    use i_slint_backend_testing::ElementQuery;

    common::init_window_backend();
    let app = AppWindow::new().unwrap();
    app.window().set_size(slint::PhysicalSize::new(1440, 900));
    let shell = app.global::<Shell>();
    shell.set_show_empty_state(false);
    shell.set_live_stack_selected(true);
    let controller = AppController::new();
    focusforge_gui::bridge::push_input_map_view(&app, &controller);
    let hover = |label: &str| {
        let button = ElementQuery::from_root(&app)
            .match_type_name("FFJogBar")
            .find_first()
            .expect("the jog bar")
            .query_descendants()
            .match_accessible_label(label)
            .find_first()
            .unwrap_or_else(|| panic!("no jog button {label:?}"));
        hover_tooltip(app.window(), &app, &button);
        tooltip_texts(&shown_tooltips(&app)[0])
    };
    let expected = |words: &str, action| {
        let mut texts = vec![words.to_string()];
        texts.extend(controller.action_key_caps(action));
        texts
    };

    for (fine, back, forward) in [
        (false, Action::JogBack, Action::JogForward),
        (true, Action::JogBackFine, Action::JogForwardFine),
    ] {
        shell.set_jog_bar(JogBarView {
            idle: true,
            moving: true,
            fine,
            ..Default::default()
        });
        assert_eq!(
            hover("Back"),
            expected("Move the focus one step back", back),
            "fine {fine}"
        );
        assert_eq!(
            hover("Forward"),
            expected("Move the focus one step forward", forward),
            "fine {fine}"
        );
    }
    assert_eq!(
        hover("Stop"),
        expected("Stop the motion, capture or search", Action::StopMotion)
    );
}

/// The caption of the `component` row whose label reads `label`.
fn row_caption(
    app: &focusforge_gui::AppWindow,
    component: &str,
    label: &str,
) -> i_slint_backend_testing::ElementHandle {
    use i_slint_backend_testing::ElementQuery;

    ElementQuery::from_root(app)
        .match_type_name(component)
        .find_all()
        .into_iter()
        .find_map(|row| {
            // A caption is the component itself or the text inside it.
            let itself = row.accessible_label().is_some_and(|text| text == label);
            let inside = row
                .query_descendants()
                .match_type_name("Text")
                .match_accessible_label(label)
                .find_first();
            if itself { Some(row) } else { inside }
        })
        .unwrap_or_else(|| panic!("no {component} captioned {label:?}"))
}

// tier: mantis-64; layer: GUI view
#[test]
fn parameter_label_shows_its_help_as_a_tooltip() {
    use focusforge_gui::settings_panel::RowKind;
    use focusforge_gui::{AppController, AppWindow};
    use i_slint_backend_testing::mock_elapsed_time;
    use slint::platform::WindowEvent;

    common::init_window_backend();
    let app = AppWindow::new().unwrap();
    app.window().set_size(slint::PhysicalSize::new(1440, 900));
    app.global::<Shell>().set_project_loaded(true);
    app.global::<Shell>().set_dock_tab("settings".into());
    let mut controller = AppController::new();
    common::open_mantis64_tab(&mut controller, "parameter_help_tooltip", 2);
    focusforge_gui::bridge::push_settings_panel(&app, &controller);

    let rows = controller.settings_panel().rows;
    let first = |kinds: &[RowKind]| {
        rows.iter()
            .find(|row| kinds.contains(&row.kind) && !row.help.is_empty())
            .unwrap_or_else(|| panic!("no {kinds:?} row with a help"))
    };
    let slider = first(&[RowKind::LinearFloat, RowKind::LogFloat, RowKind::Int]);
    let switch = first(&[RowKind::Bool]);
    for (component, row) in [("FFRowLabel", slider), ("FFRowText", switch)] {
        let caption = row_caption(&app, component, &row.label);
        let (shown, _) = hover_tooltip(app.window(), &app, &caption);
        assert_eq!(shown, row.help, "{}", row.id);
        assert_eq!(shown_tooltips(&app).len(), 1, "{}: one tooltip", row.id);
    }

    // A section heading and the method picker's label carry none.
    let window_rows = app.global::<Shell>().get_settings_rows();
    for (kind, component) in [("heading", "FFSectionHeading"), ("picker", "FFRowLabel")] {
        use slint::Model as _;
        let label = (0..window_rows.row_count())
            .filter_map(|at| window_rows.row_data(at))
            .find(|row| row.kind == kind)
            .unwrap_or_else(|| panic!("no {kind} row"))
            .label;
        let caption = row_caption(&app, component, &label);
        app.window().dispatch_event(WindowEvent::PointerMoved {
            position: common::element_center(&caption),
        });
        mock_elapsed_time(Duration::from_millis(600));
        assert!(shown_tooltips(&app).is_empty(), "{label:?} shows a tooltip");
    }
}

// tier: synthetic; layer: GUI view
#[test]
fn undock_control_shows_its_label_as_a_tooltip() {
    use focusforge_gui::{AppWindow, ComparisonWindow};
    use i_slint_backend_testing::ElementQuery;
    use slint::ComponentHandle;

    common::init_window_backend();
    for index in 0..2 {
        let app = AppWindow::new().unwrap();
        app.window().set_size(slint::PhysicalSize::new(1440, 900));
        app.global::<Shell>().set_project_loaded(true);
        let controls = ElementQuery::from_root(&app)
            .match_id("FFPane::pane-undock")
            .find_all();
        assert_eq!(controls.len(), 2, "both docked panes carry the control");
        let (text, (x, y, width, height)) = hover_tooltip(app.window(), &app, &controls[index]);
        assert_eq!(text, "Open in own window", "pane {index}");
        assert!(
            x >= 0.0 && y >= 0.0 && x + width <= 1440.0 && y + height <= 900.0,
            "pane {index}: the tooltip ({x}, {y}, {width}, {height}) lies inside the window"
        );
    }

    let window = ComparisonWindow::new().unwrap();
    window.window().set_size(slint::PhysicalSize::new(820, 600));
    window.set_project_loaded(true);
    let control = ElementQuery::from_root(&window)
        .match_id("FFPane::pane-undock")
        .find_first()
        .expect("the comparison window's pane carries the dock control");
    let (text, _) = hover_tooltip(window.window(), &window, &control);
    assert_eq!(text, "Back to main window");
}

#[test]
fn comparison_current_crop_matches_the_visible_draw() {
    use focusforge_gui::ComparisonWindow;
    use i_slint_backend_testing::ElementQuery;
    use slint::ComponentHandle;

    common::init_window_backend();
    let window = ComparisonWindow::new().unwrap();
    window.window().set_size(slint::PhysicalSize::new(820, 600));
    window.set_crop_x(18.0);
    window.set_crop_y(31.0);
    window.set_crop_w(400.0);
    window.set_crop_h(250.0);
    let pane = ElementQuery::from_root(&window)
        .match_id("ComparisonWindow::pane")
        .find_first()
        .expect("comparison pane exists");
    let crop = ElementQuery::from_root(&window)
        .match_id("FFPane::image-crop")
        .find_first()
        .expect("comparison crop exists");
    let pane_pos = pane.absolute_position();
    let crop_pos = crop.absolute_position();
    let crop_size = crop.size();
    assert_eq!(
        (crop_pos.x, crop_pos.y),
        (pane_pos.x + 18.0, pane_pos.y + 31.0)
    );
    assert_eq!((crop_size.width, crop_size.height), (400.0, 250.0));
    assert!(
        window.get_crop_clips(),
        "the visible crop must clip retained texture coverage outside its current draw"
    );
}

#[test]
fn comparison_backdrop_sits_under_the_exact_image_outside_its_crop() {
    use focusforge_gui::ComparisonWindow;
    use i_slint_backend_testing::ElementQuery;
    use slint::ComponentHandle;

    common::init_window_backend();
    let window = ComparisonWindow::new().unwrap();
    window.window().set_size(slint::PhysicalSize::new(820, 600));
    let images = |window: &ComparisonWindow| {
        ElementQuery::from_root(window)
            .match_type_name("Image")
            .find_all()
            .into_iter()
            .map(|image| {
                let position = image.absolute_position();
                let size = image.size();
                (position.x, position.y, size.width, size.height)
            })
            .collect::<Vec<_>>()
    };
    let backdrop_rect = (-40.0, 12.0, 700.0, 333.0);
    let at = |rect: (f32, f32, f32, f32)| (1.0 + rect.0, 29.0 + rect.1, rect.2, rect.3);
    assert!(
        !images(&window).contains(&at(backdrop_rect)),
        "no backdrop is drawn before one is set"
    );

    window.set_crop_x(18.0);
    window.set_crop_y(31.0);
    window.set_crop_w(400.0);
    window.set_crop_h(250.0);
    window.set_backdrop(slint::Image::from_rgba8(slint::SharedPixelBuffer::<
        slint::Rgba8Pixel,
    >::new(4, 3)));
    window.set_backdrop_x(backdrop_rect.0);
    window.set_backdrop_y(backdrop_rect.1);
    window.set_backdrop_w(backdrop_rect.2);
    window.set_backdrop_h(backdrop_rect.3);
    assert!(
        images(&window).contains(&at(backdrop_rect)),
        "the backdrop keeps its own placement, not the crop's: {:?}",
        images(&window)
    );
}

#[test]
fn comparison_window_forwards_focused_keys_and_focus_loss() {
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    use focusforge_gui::ComparisonWindow;
    use slint::ComponentHandle;
    use slint::platform::WindowEvent;

    common::init_window_backend();
    let window = ComparisonWindow::new().unwrap();
    let events = Rc::new(RefCell::new(Vec::new()));
    let focus_changes = Rc::new(Cell::new(0));
    window.on_pane_key_pressed({
        let events = events.clone();
        move |text, _, _, _| events.borrow_mut().push(format!("down:{text}"))
    });
    window.on_pane_key_released({
        let events = events.clone();
        move |text, _, _, _| events.borrow_mut().push(format!("up:{text}"))
    });
    window.on_pane_focus_changed({
        let focus_changes = focus_changes.clone();
        move || focus_changes.set(focus_changes.get() + 1)
    });
    window
        .window()
        .dispatch_event(WindowEvent::WindowActiveChanged(true));
    window
        .window()
        .dispatch_event(WindowEvent::KeyPressed { text: " ".into() });
    window
        .window()
        .dispatch_event(WindowEvent::KeyReleased { text: " ".into() });
    window
        .window()
        .dispatch_event(WindowEvent::WindowActiveChanged(false));
    assert_eq!(events.borrow().as_slice(), ["down: ", "up: "]);
    assert!(focus_changes.get() > 0);
}

#[test]
fn comparison_hover_ends_outside_its_pane() {
    use focusforge_gui::ComparisonWindow;
    use slint::ComponentHandle;
    use slint::platform::WindowEvent;

    common::init_window_backend();
    let window = ComparisonWindow::new().unwrap();
    window.window().set_size(slint::PhysicalSize::new(820, 600));
    window.window().dispatch_event(WindowEvent::PointerMoved {
        position: slint::LogicalPosition::new(400.0, 300.0),
    });
    assert!(window.get_pane_hovered());
    window.window().dispatch_event(WindowEvent::PointerMoved {
        position: slint::LogicalPosition::new(400.0, 10.0),
    });
    assert!(!window.get_pane_hovered());
    window.window().dispatch_event(WindowEvent::PointerExited);
    assert!(!window.get_pane_hovered());
}

#[test]
fn undock_without_project_is_empty() {
    use focusforge_gui::canvas::PaneSource;
    use focusforge_gui::{AppController, ComparisonWindow};
    use i_slint_backend_testing::ElementQuery;

    common::init_window_backend();
    let mut controller = AppController::new();
    controller.undock_requested(PaneSource::Frame);
    assert_eq!(controller.detached_pane(), Some(PaneSource::Frame));

    let window = ComparisonWindow::new().unwrap();
    assert!(!window.get_project_loaded());
    for id in ["FFPane::pane-label", "FFPane::pane-undock"] {
        assert!(
            ElementQuery::from_root(&window)
                .match_id(id)
                .find_all()
                .is_empty(),
            "{id} appears without a project"
        );
    }
}

#[test]
fn dock_back_restores_two_panes() {
    use focusforge_gui::canvas::PaneSource;
    use focusforge_gui::{AppController, AppWindow};
    use slint::ComponentHandle;

    common::init_window_backend();
    let app = AppWindow::new().unwrap();
    app.window().set_size(slint::PhysicalSize::new(1440, 900));
    let mut controller = AppController::new();
    controller.undock_requested(PaneSource::Frame);
    app.global::<Shell>().set_detached_pane("frame".into());
    assert_eq!(app.get_canvas_pane_left_width(), 0.0);
    assert_eq!(app.get_canvas_pane_right_width(), 1070.0);

    controller.undocked_window_closed(PaneSource::Frame);
    app.global::<Shell>().set_detached_pane("".into());
    assert_eq!(controller.detached_pane(), None);
    assert_eq!(app.get_canvas_pane_left_width(), 530.0);
    assert_eq!(app.get_canvas_pane_right_width(), 530.0);
}

/// A comparison capture needs a detached pane; the ready watchdog names an
/// unfinished undock and captures nothing; `--exit-after` with an undock
/// counts from the undock.
#[test]
fn comparison_capture_requires_detached_pane() {
    if !has_display() {
        println!("SKIP: window tests need DISPLAY or WAYLAND_DISPLAY");
        return;
    }
    let tmp = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"));
    let never_ready = tmp.join("never-ready.png");
    let _ = std::fs::remove_file(&never_ready);
    let mut no_pane = common::gui_bin("comparison_capture_requires_detached_pane");
    no_pane
        .args(["--exit-after", "500", "--screenshot-window", "comparison"])
        .arg("--screenshot")
        .arg(tmp.join("no-detached-pane.png"));
    let mut watchdog = common::gui_bin("comparison_ready_watchdog");
    watchdog
        .arg("--open")
        .arg(common::fixture_frame("mantis-64", 0))
        .args([
            "--undock-pane",
            "frame",
            "--dock-after",
            "100000",
            "--screenshot-when-ready",
            "--exit-after",
            "1",
            "--screenshot-window",
            "comparison",
            "--screenshot",
        ])
        .arg(&never_ready);
    let mut after_undock = common::gui_bin("exit_after_undock");
    after_undock
        .arg("--open")
        .arg(common::fixture_frame("mantis-64", 0))
        .args([
            "--undock-pane",
            "frame",
            "--exit-after",
            "1",
            "--screenshot-window",
            "comparison",
            "--screenshot",
        ])
        .arg(tmp.join("after-undock.png"));
    let [no_pane, watchdog, after_undock] = run_together(vec![no_pane, watchdog, after_undock])
        .try_into()
        .expect("one output per launch");

    let stderr = String::from_utf8_lossy(&no_pane.stderr);
    assert!(!no_pane.status.success(), "no detached pane: {stderr}");
    assert!(
        stderr.contains("--screenshot-window comparison requires a detached pane"),
        "no detached pane: {stderr}"
    );

    let stderr = String::from_utf8_lossy(&watchdog.stderr);
    assert_eq!(watchdog.status.code(), Some(1), "watchdog: {stderr}");
    assert!(
        stderr.contains("undock sequence has not finished"),
        "watchdog: {stderr}"
    );
    assert!(!never_ready.exists(), "watchdog: it must not capture");

    let stderr = String::from_utf8_lossy(&after_undock.stderr);
    assert!(
        !stderr.contains("requires a detached pane"),
        "exit after an undock: the watchdog fired before the project loaded and the pane undocked: {stderr}"
    );
}

#[test]
fn refused_slow_down_values_are_logged_and_the_window_opens() {
    if !has_display() {
        println!("SKIP: window tests need DISPLAY or WAYLAND_DISPLAY");
        return;
    }
    let cases: [(&[&str], &str); 5] = [
        (&["--slow-run", "abc"], "--slow-run expects"),
        (&["--slow-run", "-1"], "--slow-run expects"),
        (&["--slow-run", "0"], "--slow-run expects"),
        (&["--slow-run-seconds", "x"], "--slow-run-seconds expects"),
        (&["--slow-open", "x"], "--slow-open expects"),
    ];
    let commands = cases
        .iter()
        .enumerate()
        .map(|(i, (args, _))| {
            let mut command = common::gui_bin(&format!("refused_slow_down_{i}"));
            command.args(*args).args(["--exit-after", "500"]);
            command
        })
        .collect();
    for ((args, expected), output) in cases.into_iter().zip(run_together(commands)) {
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            output.status.code(),
            Some(0),
            "{args:?} must still open the window: {stderr}"
        );
        assert!(stderr.contains(expected), "{args:?}: stderr was {stderr}");
    }
}

#[test]
fn unusable_save_folder_refuses_the_launch() {
    let dir = common::tree("refused_save_folder");
    let file = dir.join("not-a-folder");
    std::fs::write(&file, b"x").expect("write the regular file");
    // Only the Unix block below adds a third folder.
    #[cfg_attr(not(unix), allow(unused_mut, clippy::useless_vec))]
    let mut refused = vec![dir.join("missing"), file];
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let locked = dir.join("locked");
        std::fs::create_dir(&locked).expect("create the folder");
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555))
            .expect("make the folder read-only");
        // A superuser writes anyway, so the folder would not be refused.
        if std::fs::File::create(locked.join("probe")).is_err() {
            refused.push(locked);
        }
    }
    let commands = refused
        .iter()
        .enumerate()
        .map(|(i, path)| {
            let mut command = common::gui_bin(&format!("refused_save_folder_{i}"));
            command
                .arg("--save-folder")
                .arg(path)
                .args(["--exit-after", "500"]);
            command
        })
        .collect();
    for (path, output) in refused.iter().zip(run_together(commands)) {
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            output.status.code(),
            Some(2),
            "{path:?} must refuse the launch: {stderr}"
        );
        assert!(
            stderr.contains("--save-folder expects"),
            "{path:?}: {stderr}"
        );
        assert!(
            stderr.contains(&path.display().to_string()),
            "{path:?}: {stderr}"
        );
    }
}

#[test]
fn fuse_flag_refuses_bad_launch_arguments() {
    use focusforge_core::params::ParamKind;

    let dir = common::tree("refused_fuse");
    let missing = dir.join("missing");
    let file = dir.join("frame.tif");
    std::fs::write(&file, b"x").expect("write the regular file");
    let out_of_range = focusforge_core::registry::default_stack()
        .expect("a default algorithm is registered")
        .params()
        .iter()
        .find_map(|desc| match desc.kind {
            ParamKind::Int { max, .. } => Some(format!("{}={}", desc.id, max + 1)),
            ParamKind::Float { max, .. } => Some(format!("{}={}", desc.id, max + 1.0)),
            _ => None,
        })
        .expect("the default algorithm has a numeric parameter");

    let dir_arg = dir.display().to_string();
    let (missing, file) = (missing.display().to_string(), file.display().to_string());
    let cases: [(Vec<&str>, [&str; 2]); 6] = [
        (vec!["--fuse", &missing], ["--fuse expects", &missing]),
        (vec!["--fuse", &file], ["--fuse expects", &file]),
        (
            vec!["--fuse", &dir_arg, "--algorithm", "no-such-algorithm"],
            ["--algorithm", "no-such-algorithm"],
        ),
        (
            vec!["--fuse", &dir_arg, "--set", "no-such-key=1"],
            ["--set", "no-such-key"],
        ),
        (
            vec!["--fuse", &dir_arg, "--set", &out_of_range],
            ["--set", out_of_range.split('=').next().unwrap()],
        ),
        (
            vec!["--fuse", &dir_arg, "--set", "no-equals-sign"],
            ["--set", "no-equals-sign"],
        ),
    ];
    let commands = cases
        .iter()
        .enumerate()
        .map(|(i, (args, _))| {
            let mut command = common::gui_bin(&format!("refused_fuse_{i}"));
            command.args(args).args(["--exit-after", "500"]);
            command
        })
        .collect();
    for ((args, expected), output) in cases.iter().zip(run_together(commands)) {
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            output.status.code(),
            Some(2),
            "{args:?} must refuse the launch: {stderr}"
        );
        for text in expected {
            assert!(stderr.contains(text), "{args:?}: {stderr}");
        }
    }
}

/// The argv a program launching the window sends: frames as paths, a folder
/// for the results, one export, a save and a quit.
#[test]
fn save_folder_receives_the_export_and_the_process_exits_cleanly() {
    use focusforge_core::project::export::ExportFormat;
    use focusforge_gui::export_settings::{self, ExportChoice};

    if !has_display() {
        println!("SKIP: window tests need DISPLAY or WAYLAND_DISPLAY");
        return;
    }
    let root = common::tree("save_folder_host_launch");
    let frames_dir = root.join("stack");
    // Three copies of one frame align trivially. Distinct mantis-64 frames
    // park the run at its Keep question, which no argument answers.
    let names = ["a.tif", "b.tif", "c.tif"];
    for name in names {
        common::copy_frame(&frames_dir, name, 0);
    }
    let results = root.join("results");
    std::fs::create_dir(&results).expect("create the result folder");
    // The export format is the remembered one, so PNG is seeded rather than
    // asked for; the update check stays off.
    let config = root.join("config");
    let settings_dir = config.join("focusforge");
    std::fs::create_dir_all(&settings_dir).expect("create the settings folder");
    std::fs::write(
        settings_dir.join("settings.toml"),
        "[updates]\ncheck_on_start = false\n",
    )
    .expect("write the settings file");
    export_settings::save(
        &settings_dir,
        &ExportChoice {
            format: ExportFormat::Png,
            ..ExportChoice::default()
        },
    )
    .expect("seed the export format");

    let output = common::gui_bin("save_folder_host_launch")
        .args(names.map(|name| frames_dir.join(name)))
        .arg("--save-folder")
        .arg(&results)
        .arg("--config-dir")
        .arg(&config)
        // A hang ends the run; the assertions below then report what is missing.
        .args(["--exit-after", "120000"])
        .args(["--fuse-tabs", "0", "--export-active-row"])
        .args(["--save-active-project", "--request-quit"])
        .output()
        .expect("launch focusforge-gui");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{stderr}");

    let mut listed: Vec<String> = std::fs::read_dir(&results)
        .expect("read the result folder")
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    listed.sort();
    let algorithm = focusforge_core::registry::default_stack()
        .expect("a default stacking algorithm is registered")
        .id();
    let export = format!("stack-{algorithm}.png");
    // `-` sorts before `.`, so the export lists ahead of the project.
    assert_eq!(
        listed,
        [export.as_str(), "stack.ffp"],
        "only finished files remain: {stderr}"
    );
    let decoder = png::Decoder::new(std::io::BufReader::new(
        std::fs::File::open(results.join(&export)).expect("open the export"),
    ));
    let reader = decoder.read_info().expect("the export decodes as PNG");
    // The aligner crops the border, so the export is a little smaller than a frame.
    let (width, height) = (reader.info().width, reader.info().height);
    assert!(
        width == height && (32..=64).contains(&width),
        "the export is the frames' square, cropped at most to half: {width}x{height}"
    );
}

#[test]
fn both_sides_open_a_real_comparison_window() {
    if !has_display() {
        println!("SKIP: comparison windows need DISPLAY or WAYLAND_DISPLAY");
        return;
    }
    let dir = common::tree("both_comparison_sides");
    let sides = ["frame", "composite"];
    let commands = sides
        .iter()
        .map(|side| {
            let mut command = common::gui_bin(&format!("comparison_{side}"));
            command
                .arg("--open")
                .arg(common::fixture_frame("mantis-64", 0))
                .args(["--undock-pane", side, "--exit-after", "60000"])
                .arg("--screenshot-when-ready")
                .args(["--screenshot-window", "comparison", "--screenshot"])
                .arg(dir.join(format!("{side}.png")));
            command
        })
        .collect();
    for (side, output) in sides.into_iter().zip(run_together(commands)) {
        let capture = dir.join(format!("{side}.png"));
        assert!(
            output.status.success(),
            "{side} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let bytes = std::fs::read(&capture).expect("detached window capture");
        let info = png::Decoder::new(std::io::Cursor::new(bytes))
            .read_info()
            .expect("valid detached PNG");
        let (width, height) = (info.info().width, info.info().height);
        assert!(
            width >= 820 && height >= 600,
            "{side} capture is {width}x{height}, below the preferred 820x600"
        );
    }
}

#[test]
fn comparison_reopens_after_dock_and_main_close_exits() {
    if !has_display() {
        println!("SKIP: comparison windows need DISPLAY or WAYLAND_DISPLAY");
        return;
    }
    let capture = common::tree("comparison_reopen").join("reopened.png");
    let mut reopen = common::gui_bin("comparison_reopen");
    reopen
        .arg("--open")
        .arg(common::fixture_frame("mantis-64", 0))
        .args([
            "--undock-pane",
            "frame",
            "--dock-after",
            "500",
            "--reopen-after",
            "500",
            "--exit-after",
            "60000",
            "--screenshot-when-ready",
            "--screenshot-window",
            "comparison",
            "--screenshot",
        ])
        .arg(&capture);

    let watchdog_capture = common::tree("comparison_main_close").join("watchdog.png");
    let mut main_close = common::gui_bin("comparison_main_close");
    main_close
        .arg("--open")
        .arg(common::fixture_frame("mantis-64", 0))
        .args([
            "--undock-pane",
            "frame",
            "--close-main-after",
            "500",
            "--exit-after",
            "60000",
            "--screenshot",
        ])
        .arg(&watchdog_capture);

    let mut outputs = run_together(vec![reopen, main_close]).into_iter();
    let (output, main_close_output) = (outputs.next().unwrap(), outputs.next().unwrap());
    assert!(
        output.status.success(),
        "reopen failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(capture.exists(), "reopened comparison was not captured");

    assert!(
        main_close_output.status.success(),
        "main close failed: {}",
        String::from_utf8_lossy(&main_close_output.stderr)
    );
    assert!(
        !watchdog_capture.exists(),
        "main close did not exit before watchdog: {}",
        String::from_utf8_lossy(&main_close_output.stderr)
    );
}

#[test]
fn cancelling_a_guarded_main_quit_keeps_both_real_windows_rendering() {
    if !has_display() {
        println!("SKIP: comparison windows need DISPLAY or WAYLAND_DISPLAY");
        return;
    }
    let capture = common::tree("comparison_cancelled_main_quit").join("comparison.png");
    let started = Instant::now();
    let output = common::gui_bin("comparison_cancelled_main_quit")
        .arg("--open")
        .arg(common::fixture_frame("mantis-64", 0))
        .args([
            "--fuse-tabs",
            "0",
            "--undock-pane",
            "frame",
            "--cancel-quit-after",
            "500",
            "--exit-after",
            "8000",
            "--screenshot-window",
            "comparison",
            "--screenshot",
        ])
        .arg(&capture)
        .output()
        .expect("launch comparison and cancel guarded main quit");
    assert!(
        output.status.success(),
        "cancelled main quit failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        started.elapsed() >= Duration::from_secs(7),
        "the main event loop exited before its scheduled inspection end"
    );
    let bytes = std::fs::read(&capture).expect("comparison survives the cancelled quit");
    png::Decoder::new(std::io::Cursor::new(bytes))
        .read_info()
        .expect("comparison stays renderable after a cancelled main quit");
}

#[test]
fn comparison_chrome_intents_do_not_change_main_chrome() {
    use focusforge_gui::{AppController, ShellEvent, WindowChromeIntent, WindowTarget};
    use std::sync::{Arc, Mutex};

    let mut controller = AppController::new();
    let events = Arc::new(Mutex::new(Vec::new()));
    let sink_events = events.clone();
    controller.set_sink(Arc::new(move |event| {
        sink_events.lock().unwrap().push(event)
    }));

    controller.window_chrome(WindowTarget::Comparison, WindowChromeIntent::Minimize);
    controller.window_chrome(WindowTarget::Comparison, WindowChromeIntent::ToggleMaximize);
    controller.window_chrome(WindowTarget::Comparison, WindowChromeIntent::ToggleMaximize);

    assert!(
        !controller.maximized(),
        "comparison chrome cannot alter main chrome"
    );
    assert_eq!(
        events.lock().unwrap().as_slice(),
        [
            ShellEvent::WindowChrome {
                target: WindowTarget::Comparison,
                intent: WindowChromeIntent::Minimize,
            },
            ShellEvent::WindowChrome {
                target: WindowTarget::Comparison,
                intent: WindowChromeIntent::ToggleMaximize,
            },
            ShellEvent::WindowChrome {
                target: WindowTarget::Comparison,
                intent: WindowChromeIntent::ToggleMaximize,
            },
        ]
    );
}

#[cfg(feature = "gpu-tests")]
#[test]
fn comparison_device_loss_exits_cleanly() {
    if !has_display() {
        println!("SKIP: comparison windows need DISPLAY or WAYLAND_DISPLAY");
        return;
    }
    let output = common::gui_bin("comparison_device_loss")
        .arg("--open")
        .arg(common::fixture_frame("mantis-64", 0))
        .args(["--undock-pane", "frame", "--exit-after", "5000"])
        .env("FF_FORCE_DEVICE_LOST_MS", "1500")
        .output()
        .expect("launch comparison and destroy device");
    assert_eq!(output.status.code(), Some(3));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("graphics device is gone"), "{stderr}");
    assert!(!stderr.contains("panicked at"), "{stderr}");
}

/// No display, an unusable X11 display and an unusable Wayland display each
/// refuse the launch with a display error.
#[cfg(target_os = "linux")]
#[test]
fn unusable_linux_display_fails_clearly() {
    let mut missing = common::gui_bin("missing_linux_display");
    missing.env_remove("DISPLAY").env_remove("WAYLAND_DISPLAY");
    let mut x11 = common::gui_bin("unusable_x11_display");
    x11.env("DISPLAY", ":99999").env_remove("WAYLAND_DISPLAY");
    let mut wayland = common::gui_bin("unusable_wayland_display");
    wayland
        .env_remove("DISPLAY")
        .env("WAYLAND_DISPLAY", "wayland-missing");
    let [missing, x11, wayland] = run_together(vec![missing, x11, wayland])
        .try_into()
        .expect("one output per launch");

    let stderr = String::from_utf8_lossy(&missing.stderr);
    assert!(!missing.status.success(), "no display: {stderr}");
    assert!(
        stderr.contains("no Linux display is available: set DISPLAY or WAYLAND_DISPLAY"),
        "no display: {stderr}"
    );

    for (label, output, backend) in [("X11", x11, "x11"), ("Wayland", wayland, "wayland")] {
        let stderr = String::from_utf8_lossy(&output.stderr).to_lowercase();
        assert!(!output.status.success(), "{label}: {stderr}");
        if stderr.contains("no wgpu adapter") {
            println!("SKIP {label}: no wgpu adapter, so the display is never opened");
            continue;
        }
        assert!(
            stderr.contains("display") || stderr.contains(backend),
            "{label}: no display error: {stderr}"
        );
    }
}

/// A launch with only a Wayland display, and one with only an X11 display,
/// each select and resolve that backend.
#[cfg(target_os = "linux")]
#[test]
fn single_backend_launch_reports_its_backend() {
    let (mut labels, mut commands) = (Vec::new(), Vec::new());
    for (label, var, other, backend) in [
        ("Wayland", "WAYLAND_DISPLAY", "DISPLAY", "winit-wayland"),
        ("X11", "DISPLAY", "WAYLAND_DISPLAY", "winit-x11"),
    ] {
        if std::env::var_os(var).is_none() {
            println!("SKIP: {label} display unavailable");
            continue;
        }
        let mut command = common::gui_bin(&format!("{backend}_only_backend"));
        command.env_remove(other).args(["--exit-after", "1500"]);
        labels.push((label, backend));
        commands.push(command);
    }
    for ((label, backend), output) in labels.into_iter().zip(run_together(commands)) {
        assert!(
            output.status.success(),
            "{label}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            stdout.contains(&format!("selected backend: {backend}")),
            "{label}: {stdout}"
        );
        assert!(
            stdout.contains(&format!("resolved native display: {backend}")),
            "{label}: {stdout}"
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn software_adapter_start() {
    const LAVAPIPE_ICD: &str = "/usr/share/vulkan/icd.d/lvp_icd.json";
    if !has_display() || !std::path::Path::new(LAVAPIPE_ICD).exists() {
        println!("SKIP: needs a display and the lavapipe Vulkan driver");
        return;
    }
    let output = common::gui_bin("software_adapter_start")
        .env("VK_DRIVER_FILES", LAVAPIPE_ICD)
        .env("WGPU_BACKEND", "vulkan")
        .env_remove("SLINT_WGPU_CPU")
        .args(["--exit-after", "1500"])
        .output()
        .expect("launch focusforge-gui on a software adapter");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    let stderr = stderr.to_lowercase();
    assert!(stderr.contains("software adapter"), "{stderr}");
    assert!(stderr.contains("llvmpipe"), "{stderr}");
}

#[cfg(target_os = "linux")]
#[test]
fn no_adapter_start() {
    let output = common::gui_bin("no_adapter_start")
        .env("DISPLAY", ":0")
        .env_remove("WAYLAND_DISPLAY")
        .env("WGPU_BACKEND", "metal")
        .args(["--exit-after", "1500"])
        .output()
        .expect("launch focusforge-gui without an adapter");
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("no wgpu adapter"), "{stderr}");
}

#[test]
fn screenshot_is_not_uniform() {
    if !has_display() {
        println!("SKIP: window tests need DISPLAY or WAYLAND_DISPLAY");
        return;
    }

    let out_path = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("gui-screenshots")
        .join("screenshot_is_not_uniform.png");
    if let Some(parent) = out_path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }

    let status = common::gui_bin("window")
        .arg("--exit-after")
        .arg("3000")
        .arg("--screenshot")
        .arg(&out_path)
        .status()
        .expect("failed to launch focusforge-gui");
    assert!(status.success(), "focusforge-gui exited with {status:?}");

    let bytes = std::fs::read(&out_path).unwrap();
    let decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    let mut reader = decoder.read_info().unwrap();
    let info = reader.info();
    // Physical pixels, not logical: the host's own DPI/scale factor (unset by
    // this test, so whatever winit reports for the display it runs on)
    // multiplies the 1440x900 base the window opens at. Assert the invariant
    // that survives across hosts -- both dimensions scaled by the same
    // factor, and that factor plausible -- rather than a fixed pixel count.
    let scale_x = f64::from(info.width) / 1440.0;
    let scale_y = f64::from(info.height) / 900.0;
    assert!(
        (scale_x - scale_y).abs() < 0.01,
        "screenshot scale factor differs between width and height: {scale_x} vs {scale_y} ({}x{})",
        info.width,
        info.height
    );
    assert!(
        (0.5..=4.0).contains(&scale_x),
        "implausible screenshot scale factor {scale_x} ({}x{})",
        info.width,
        info.height
    );

    let mut buf = vec![0u8; reader.output_buffer_size().expect("PNG has no frames")];
    reader.next_frame(&mut buf).unwrap();

    let mut colours = std::collections::HashSet::new();
    for px in buf.chunks(4) {
        colours.insert((px[0], px[1], px[2]));
        if colours.len() > 1 {
            break;
        }
    }
    assert!(colours.len() > 1, "screenshot is a single uniform colour");
}

/// Closing the window while the background manifest scan is still in
/// flight must exit cleanly: a ~20 MB seeded data directory keeps the scan
/// running well past the 100 ms `--exit-after` deadline (a synchronous scan
/// over the same shape of data measures around 0.7 s of wall time).
#[test]
fn window_closed_during_scan() {
    if !has_display() {
        println!("SKIP: window tests need DISPLAY or WAYLAND_DISPLAY");
        return;
    }

    let mut cmd = common::gui_bin("window_closed_during_scan");
    let ff_data_dir = cmd
        .get_envs()
        .find(|(k, _)| *k == "FOCUSFORGE_DATA_DIR")
        .and_then(|(_, v)| v)
        .map(std::path::PathBuf::from)
        .expect("gui_bin always sets FOCUSFORGE_DATA_DIR");
    common::seed_large_diagnostics_dir(&ff_data_dir, 20 * 1024 * 1024);
    let crashes = ff_data_dir.join("focusforge").join("crashes");
    let before: std::collections::BTreeSet<_> = std::fs::read_dir(&crashes)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();

    let output = cmd
        .args(["--exit-after", "100"])
        .output()
        .expect("failed to launch focusforge-gui");
    assert!(
        output.status.success(),
        "focusforge-gui exited with {:?}, stderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );

    let after: std::collections::BTreeSet<_> = std::fs::read_dir(&crashes)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(
        before, after,
        "closing mid-scan must leave no new crash report"
    );

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("panicked at"),
        "closing mid-scan must print no panic text, got: {stderr}"
    );
}

#[cfg(feature = "mcp")]
fn unused_local_port() -> u16 {
    let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind test port");
    listener.local_addr().expect("read test port").port()
}

#[cfg(feature = "mcp")]
fn read_http_response(stream: &mut TcpStream) -> String {
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("set MCP read timeout");
    let mut response = Vec::new();
    loop {
        let mut chunk = [0u8; 4096];
        let read = stream.read(&mut chunk).expect("read MCP response");
        assert_ne!(read, 0, "MCP server closed before its complete response");
        response.extend_from_slice(&chunk[..read]);

        let Some(header_end) = response.windows(4).position(|w| w == b"\r\n\r\n") else {
            continue;
        };
        let headers = std::str::from_utf8(&response[..header_end]).expect("MCP headers are UTF-8");
        let content_length = headers
            .lines()
            .find_map(|line| line.strip_prefix("Content-Length: "))
            .expect("MCP response has Content-Length")
            .parse::<usize>()
            .expect("MCP Content-Length is a number");
        if response.len() >= header_end + 4 + content_length {
            return String::from_utf8(response).expect("MCP response is UTF-8");
        }
    }
}

#[cfg(feature = "mcp")]
fn initialize_mcp(port: u16) -> String {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Ok(mut stream) = TcpStream::connect(("127.0.0.1", port)) {
            let body = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"focusforge-test","version":"1"}}}"#;
            write!(
                stream,
                "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .expect("send MCP initialize");
            return read_http_response(&mut stream);
        }
        assert!(
            Instant::now() < deadline,
            "MCP server never listened on {port}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
#[cfg(feature = "mcp")]
fn mcp_feature_exposes_the_running_window() {
    if !has_display() {
        println!("SKIP: window tests need DISPLAY or WAYLAND_DISPLAY");
        return;
    }

    let port = unused_local_port();
    let mut child = common::gui_bin("mcp")
        .env("SLINT_MCP_PORT", port.to_string())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("launch focusforge-gui with MCP");
    let response = initialize_mcp(port);
    let _ = child.kill();
    let _ = child.wait();

    assert!(
        response.starts_with("HTTP/1.1 200"),
        "initialize failed: {response}"
    );
    assert!(
        response.contains("list_windows"),
        "tools absent: {response}"
    );
}

/// How many brush-preview images sit below the element `id` of `root`, or in
/// the whole of `root` when `id` is `None`.
fn previews_below(root: &impl i_slint_backend_testing::ElementRoot, id: Option<&str>) -> usize {
    use i_slint_backend_testing::ElementQuery;

    match id {
        Some(id) => ElementQuery::from_root(root)
            .match_id(id)
            .find_first()
            .unwrap_or_else(|| panic!("no element {id}"))
            .query_descendants()
            .match_id("FFBrushCursor::preview")
            .find_all()
            .len(),
        None => ElementQuery::from_root(root)
            .match_id("FFBrushCursor::preview")
            .find_all()
            .len(),
    }
}

#[test]
fn brush_preview_lands_only_on_the_composite_cursor() {
    use focusforge_gui::bridge::show_brush_preview;
    use focusforge_gui::canvas::PaneSource;
    use focusforge_gui::{AppWindow, ComparisonWindow};
    use slint::ComponentHandle;

    common::init_window_backend();
    let app = AppWindow::new().unwrap();
    app.global::<Shell>().set_project_loaded(true);
    app.global::<Shell>().set_mode("editor".into());
    app.global::<Shell>().set_cursor_visible(true);
    app.window().set_size(slint::PhysicalSize::new(1440, 900));
    let side = ComparisonWindow::new().unwrap();
    side.set_editor_mode(true);
    side.set_cursor_visible(true);
    let mut pixels = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(8, 8);
    pixels.make_mut_slice().fill(slint::Rgba8Pixel {
        r: 200,
        g: 120,
        b: 40,
        a: 200,
    });
    let layer = || {
        Some((
            slint::Image::from_rgba8(pixels.clone()),
            (1.0, 2.0, 30.0, 40.0),
        ))
    };
    let seen = |label: &str, main_left: usize, main_right: usize, detached: usize| {
        assert_eq!(
            previews_below(&app, Some("FFCanvas::brush-cursor-left")),
            main_left,
            "{label}: the main frame cursor"
        );
        assert_eq!(
            previews_below(&app, Some("FFCanvas::brush-cursor-right")),
            main_right,
            "{label}: the main composite cursor"
        );
        assert_eq!(
            previews_below(&side, None),
            detached,
            "{label}: the detached window's cursor"
        );
    };

    seen("nothing shown", 0, 0, 0);
    show_brush_preview(&app, Some(&side), None, layer());
    seen("nothing detached", 0, 1, 0);
    show_brush_preview(&app, Some(&side), Some(PaneSource::Composite), layer());
    seen("the composite detached", 0, 0, 1);
    show_brush_preview(&app, Some(&side), Some(PaneSource::Frame), layer());
    seen("the frame pane detached", 0, 1, 0);
    show_brush_preview(&app, Some(&side), Some(PaneSource::Composite), None);
    seen("cleared", 0, 0, 0);
    show_brush_preview(&app, None, None, layer());
    seen("no second window", 0, 1, 0);
}

/// Windows delivers a close from outside the process (`taskkill` without
/// `/F`, a driver's `CloseMainWindow`) as `WM_CLOSE` to top-level windows,
/// and one of them belongs to the windowing library rather than to the app.
#[cfg(windows)]
#[allow(unsafe_code)]
mod native_close {
    use super::*;
    use std::process::{Child, Stdio};
    use windows_sys::Win32::Foundation::{HWND, LPARAM};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetClassNameW, GetWindowThreadProcessId, IsWindowVisible, PostMessageW,
        WM_CLOSE,
    };

    const EVENT_TARGET_CLASS: &str = "Winit Thread Event Target";

    struct TopLevel {
        hwnd: HWND,
        class: String,
        visible: bool,
    }

    struct Collect {
        pid: u32,
        found: Vec<TopLevel>,
    }

    unsafe extern "system" fn collect(hwnd: HWND, lparam: LPARAM) -> i32 {
        // SAFETY: `lparam` is the `Collect` that `top_level_windows` lent for
        // the duration of this `EnumWindows` call.
        let collect = unsafe { &mut *(lparam as *mut Collect) };
        let mut pid = 0u32;
        let mut class = [0u16; 256];
        // SAFETY: `hwnd` is the handle `EnumWindows` passes, and the buffers
        // are as long as the lengths given.
        let (visible, len) = unsafe {
            GetWindowThreadProcessId(hwnd, &mut pid);
            (
                IsWindowVisible(hwnd) != 0,
                GetClassNameW(hwnd, class.as_mut_ptr(), class.len() as i32),
            )
        };
        if pid == collect.pid {
            collect.found.push(TopLevel {
                hwnd,
                class: String::from_utf16_lossy(&class[..len.max(0) as usize]),
                visible,
            });
        }
        1
    }

    fn top_level_windows(pid: u32) -> Vec<TopLevel> {
        let mut collect_into = Collect {
            pid,
            found: Vec::new(),
        };
        // SAFETY: `collect_into` outlives the call, and the callback is the
        // only one using it through the pointer while `EnumWindows` runs.
        unsafe { EnumWindows(Some(collect), &mut collect_into as *mut Collect as LPARAM) };
        collect_into.found
    }

    fn post_close(window: &TopLevel) {
        // SAFETY: a stale or foreign handle makes the call fail, nothing more.
        unsafe { PostMessageW(window.hwnd, WM_CLOSE, 0, 0) };
    }

    /// Launches the app and waits until winit's event target window and a
    /// visible window of the app itself both exist.
    fn launch(test_name: &str) -> Child {
        let mut child = common::gui_bin(test_name)
            .args(["--exit-after", "60000"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("launch focusforge-gui");
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let windows = top_level_windows(child.id());
            let target = windows.iter().any(|w| w.class == EVENT_TARGET_CLASS);
            let main = windows
                .iter()
                .any(|w| w.visible && w.class != EVENT_TARGET_CLASS);
            if target && main {
                return child;
            }
            if let Some(status) = child.try_wait().expect("poll focusforge-gui") {
                panic!("focusforge-gui ended with {status} before its windows came up");
            }
            if Instant::now() > deadline {
                let _ = child.kill();
                let classes: Vec<_> = windows.iter().map(|w| w.class.as_str()).collect();
                panic!(
                    "no `{EVENT_TARGET_CLASS}` window and visible app window in 60 s; \
                     the process has {classes:?}"
                );
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// Whether `child` exits with status 0 within 20 s; it is killed otherwise.
    fn exits_cleanly(mut child: Child) -> bool {
        let deadline = Instant::now() + Duration::from_secs(20);
        while Instant::now() < deadline {
            if let Some(status) = child.try_wait().expect("poll focusforge-gui") {
                return status.success();
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let _ = child.kill();
        let _ = child.wait();
        false
    }

    #[test]
    fn close_sent_to_the_event_target_window_closes_the_app() {
        let child = launch("close_event_target");
        let windows = top_level_windows(child.id());
        let target = windows
            .iter()
            .find(|w| w.class == EVENT_TARGET_CLASS)
            .expect("the event target window exists");
        post_close(target);
        assert!(
            exits_cleanly(child),
            "WM_CLOSE to the event target window must end the app with status 0"
        );

        let child = launch("close_every_window");
        for window in &top_level_windows(child.id()) {
            post_close(window);
        }
        assert!(
            exits_cleanly(child),
            "WM_CLOSE to every top-level window (as taskkill sends it) must end the app with status 0"
        );
    }
}

type SharedController = std::sync::Arc<std::sync::Mutex<focusforge_gui::AppController>>;

/// An installed window, focused, over a controller `prepare` opened tabs on.
fn job_tick_rig(
    name: &str,
    prepare: impl FnOnce(&mut focusforge_gui::AppController),
) -> (
    focusforge_gui::AppWindow,
    SharedController,
    focusforge_gui::bridge::Installed,
) {
    use slint::ComponentHandle;

    common::init_window_backend();
    let app = focusforge_gui::AppWindow::new().unwrap();
    app.window().set_size(slint::PhysicalSize::new(1440, 900));
    app.window()
        .dispatch_event(slint::platform::WindowEvent::WindowActiveChanged(true));
    let mut controller = focusforge_gui::AppController::new();
    controller.set_scratch_root_for_test(common::tree(&format!("{name}_scratch")));
    prepare(&mut controller);
    let controller: SharedController = std::sync::Arc::new(std::sync::Mutex::new(controller));
    let installed = focusforge_gui::bridge::install(
        &app,
        controller.clone(),
        common::empty_canvas(),
        std::rc::Rc::new(std::cell::RefCell::new(None)),
    );
    app.global::<Shell>().set_project_loaded(true);
    (app, controller, installed)
}

/// One tick of the job poll timer on the mocked clock, and what it did.
fn job_tick() -> focusforge_gui::bridge::JobTickCounts {
    focusforge_gui::bridge::take_job_tick_counts();
    i_slint_backend_testing::mock_elapsed_time(focusforge_gui::job::POLL);
    focusforge_gui::bridge::take_job_tick_counts()
}

/// Ticks until no work is pending, returning every tick's counts in order.
fn ticks_until_settled(
    controller: &SharedController,
) -> Vec<focusforge_gui::bridge::JobTickCounts> {
    let start = Instant::now();
    let mut ticks = Vec::new();
    loop {
        ticks.push(job_tick());
        if !controller.lock().unwrap().work_pending() {
            return ticks;
        }
        assert!(
            start.elapsed() < Duration::from_secs(60),
            "the run did not settle"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// The landing pushes over every tick until the queue drains, then five more.
fn landing_pushes_until_landed(controller: &SharedController) -> u64 {
    let settling: u64 = ticks_until_settled(controller)
        .iter()
        .map(|tick| tick.landing_pushes)
        .sum();
    settling + (0..5).map(|_| job_tick().landing_pushes).sum::<u64>()
}

/// An add refused because a run is live, which publishes one failure record.
fn refuse_an_add(controller: &SharedController) {
    controller
        .lock()
        .unwrap()
        .add_frames(&[common::fixture_frame("mantis-64", 0)])
        .expect_err("a live run refuses an add");
}

/// A steady tick takes the controller lock 8 times, for a 2-frame and a
/// 3-frame stack; the tick the run settles on takes it at most 11 times.
#[test]
fn job_tick_takes_eight_locks_on_a_steady_tick() {
    for count in [2, 3] {
        let name = format!("job_tick_locks_{count}");
        let (app, controller, _installed) = job_tick_rig(&name, |c| {
            common::open_mantis64_tab(c, &name, count);
            c.set_slow_run(1, Duration::from_secs(2));
        });
        app.global::<Shell>().invoke_fuse_requested();
        job_tick();
        let steady = job_tick();
        assert!(
            controller.lock().unwrap().work_pending(),
            "{count} frames: the run is still live"
        );
        assert_eq!(steady.locks, 8, "{count} frames: locks on a steady tick");
        let settling = *ticks_until_settled(&controller).last().unwrap();
        assert!(
            settling.locks <= 11,
            "{count} frames: locks on the settling tick: {}",
            settling.locks
        );
    }
}

/// Steady ticks refresh no toast and build no notification row, with 0 and
/// with 50 retained records; a publish during the run refreshes it on the next
/// tick, and opening the center shows every record, newest first.
#[test]
fn job_tick_refreshes_the_toast_only_on_change() {
    for retained in [0usize, 50] {
        let name = format!("job_tick_toast_{retained}");
        let (app, controller, _installed) = job_tick_rig(&name, |c| {
            common::open_mantis64_tab(c, &name, 2);
            c.set_slow_run(1, Duration::from_secs(5));
        });
        app.global::<Shell>().invoke_fuse_requested();
        for _ in 0..retained {
            refuse_an_add(&controller);
        }
        job_tick();
        for _ in 0..3 {
            assert_eq!(
                job_tick().toast_refreshes,
                0,
                "{retained} retained: a steady tick refreshes no toast"
            );
        }
        assert_eq!(
            slint::Model::row_count(&app.global::<Shell>().get_notification_rows()),
            0,
            "{retained} retained: the closed center builds no row"
        );

        refuse_an_add(&controller);
        assert_eq!(
            job_tick().toast_refreshes,
            1,
            "{retained} retained: the publish refreshes the toast"
        );
        assert!(
            app.global::<Shell>().get_toast_open(),
            "{retained} retained: the toast shows"
        );
        assert_eq!(job_tick().toast_refreshes, 0);

        app.global::<Shell>().invoke_bell_activated();
        let rows = app.global::<Shell>().get_notification_rows();
        let ids: Vec<i32> = (0..slint::Model::row_count(&rows))
            .map(|row| slint::Model::row_data(&rows, row).unwrap().id)
            .collect();
        let newest = i32::try_from(retained).unwrap() + 1;
        assert_eq!(
            ids,
            (1..=newest).rev().collect::<Vec<_>>(),
            "{retained} retained: the center's rows"
        );
        assert_eq!(app.global::<Shell>().get_notification_count(), newest);
        controller.lock().unwrap().cancel_fuse();
        ticks_until_settled(&controller);
    }
}

/// A landed run pushes the settings, images and open Storage or Performance
/// views once over all its landing ticks; two runs queued back to back push
/// them once, when the second lands.
#[test]
fn job_tick_pushes_the_landed_panels_once() {
    for section in ["storage", "performance"] {
        let name = format!("job_tick_landing_{section}");
        let (app, controller, _installed) = job_tick_rig(&name, |c| {
            common::open_mantis64_tab(c, &format!("{name}_a"), 2);
            common::open_mantis64_tab(c, &format!("{name}_b"), 2);
            c.select_project(0);
        });
        app.global::<Shell>().set_settings_open(true);
        app.global::<Shell>().set_settings_section(section.into());

        app.global::<Shell>().invoke_fuse_requested();
        assert_eq!(
            landing_pushes_until_landed(&controller),
            1,
            "{section}: one landed run"
        );
        assert!(
            app.global::<Shell>().get_settings_enabled(),
            "{section}: settings enabled"
        );
        if section == "storage" {
            assert!(
                app.global::<Shell>().get_storage().clear_enabled,
                "the clear refusal lifts"
            );
        }

        controller
            .lock()
            .unwrap()
            .set_slow_run(1, Duration::from_secs(1));
        app.global::<Shell>().invoke_fuse_requested();
        controller.lock().unwrap().select_project(1);
        app.global::<Shell>().invoke_fuse_requested();
        assert!(
            matches!(
                controller.lock().unwrap().job_view().state,
                focusforge_gui::job::RunState::Queued { .. }
            ),
            "{section}: the second run queues"
        );
        assert_eq!(
            landing_pushes_until_landed(&controller),
            1,
            "{section}: two queued runs land once"
        );
        assert!(
            app.global::<Shell>().get_settings_enabled(),
            "{section}: settings enabled"
        );
    }
}

/// A failing run opens its toast on the tick it settles, lifts the panels'
/// disable, and stops the timer with no inset to fade; a tab closed and a
/// window dropped mid-run neither panic nor deadlock.
#[test]
fn job_tick_settles_a_failure_and_survives_a_close_or_drop() {
    let (app, controller, _installed) = job_tick_rig("job_tick_fails", |c| {
        common::open_unreadable_frames(c, "job_tick_fails");
    });
    app.global::<Shell>().invoke_fuse_requested();
    ticks_until_settled(&controller);
    assert!(
        app.global::<Shell>().get_toast_open(),
        "the failure toast opens on the settling tick"
    );
    assert!(matches!(
        controller.lock().unwrap().job_view().state,
        focusforge_gui::job::RunState::Failed(_)
    ));
    assert!(
        app.global::<Shell>().get_settings_enabled(),
        "the settings panel re-enables"
    );
    assert_eq!(job_tick(), Default::default(), "the timer has stopped");

    let (app, controller, _installed) = job_tick_rig("job_tick_closed", |c| {
        common::open_mantis64_tab(c, "job_tick_closed_a", 2);
        common::open_mantis64_tab(c, "job_tick_closed_b", 2);
        c.select_project(0);
        c.set_slow_run(1, Duration::from_secs(2));
    });
    app.global::<Shell>().invoke_fuse_requested();
    job_tick();
    controller.lock().unwrap().close_project(0);
    ticks_until_settled(&controller);
    job_tick();

    let (app, controller, installed) = job_tick_rig("job_tick_dropped", |c| {
        common::open_mantis64_tab(c, "job_tick_dropped", 2);
        c.set_slow_run(1, Duration::from_secs(1));
    });
    app.global::<Shell>().invoke_fuse_requested();
    job_tick();
    drop(installed);
    drop(app);
    for _ in 0..3 {
        job_tick();
    }
    common::settle_all(&mut controller.lock().unwrap());
    job_tick();
}
