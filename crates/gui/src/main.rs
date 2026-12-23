// SPDX-License-Identifier: GPL-3.0-only

//! `focusforge-gui`'s entry point. Every flag below exists so the window
//! can be observed without a person in front of it.

#![cfg_attr(windows, windows_subsystem = "windows")]

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use clap::Parser;
#[cfg(feature = "theme-sheet")]
use focusforge_gui::ThemeSheet;
use focusforge_gui::bridge::Canvas;
use focusforge_gui::live_stack::RangeField;
use focusforge_gui::settings_panel::{self, LaunchSettings};
use focusforge_gui::{AppController, AppWindow, Shell, Theme, bridge, job, picker, screenshot};
use slint::ComponentHandle;
use slint::wgpu_30::wgpu;
#[cfg(target_os = "linux")]
use slint::winit_030::winit::platform::startup_notify::WindowAttributesExtStartupNotify;
#[cfg(target_os = "linux")]
use slint::winit_030::winit::platform::wayland::{EventLoopBuilderExtWayland, WindowExtWayland};
#[cfg(target_os = "linux")]
use slint::winit_030::winit::platform::x11::EventLoopBuilderExtX11;
#[cfg(target_os = "linux")]
use slint::winit_030::{SlintEvent, WinitWindowAccessor, winit};

#[derive(Parser)]
#[command(name = "focusforge-gui", version)]
struct Args {
    /// Frames, a folder or a `*.ffp` to open together, as dropping them on the
    /// window would. A file manager's "Open with" passes its selection here.
    #[arg(value_name = "PATH")]
    paths: Vec<PathBuf>,
    /// Exit this many milliseconds after startup. With `--undock-pane` the
    /// count starts when the pane is undocked, and loading the project may take
    /// up to 60 seconds before that.
    #[arg(long)]
    exit_after: Option<u64>,
    /// Write a screenshot of the window to this path, taken when
    /// `--exit-after` fires.
    #[arg(long)]
    screenshot: Option<PathBuf>,
    /// Choose the main or detached window for `--screenshot`.
    #[arg(long, value_enum, default_value = "main", requires = "screenshot")]
    screenshot_window: ScreenshotWindow,
    /// Take the comparison screenshot and exit once the undock sequence has
    /// finished and the detached window has rendered at its preferred size.
    /// `--exit-after` then fails the run if that never happens.
    #[arg(long, requires_all = ["undock_pane", "screenshot", "exit_after"])]
    screenshot_when_ready: bool,
    /// Undock a pane once the `--open` project loads, for window inspection.
    #[arg(long, value_enum, requires = "open")]
    undock_pane: Option<UndockPane>,
    /// Dock the inspected pane this many milliseconds after undocking.
    #[arg(long, requires = "undock_pane")]
    dock_after: Option<u64>,
    /// Reopen the inspected pane this many milliseconds after docking it.
    #[arg(long, requires = "dock_after")]
    reopen_after: Option<u64>,
    /// Request main-window close this many milliseconds after undocking.
    #[arg(long, requires = "undock_pane")]
    close_main_after: Option<u64>,
    /// Resize the window to `WxH` shortly after it is shown.
    #[arg(long)]
    size: Option<String>,
    /// Renders the design-token specimen sheet instead of the shell.
    #[arg(long)]
    theme_sheet: bool,
    /// Opens a path the same way the picker or a drop would: a folder
    /// proposes a grouping, a `*.ffp` reopens a saved project
    /// (`AppController::open_paths`). Repeatable; each path is opened in
    /// order, one `open_paths` call per path.
    #[arg(long, action = clap::ArgAction::Append)]
    open: Vec<PathBuf>,
    /// Opens FOLDER as one unsaved project and fuses it at once, as pressing
    /// `Fuse stack` would. Saves no project file unless you save it. A folder
    /// holding several stacks asks first and fuses only when opened as one
    /// project.
    #[arg(long, value_name = "FOLDER", conflicts_with_all = ["paths", "open", "fuse_tabs"])]
    fuse: Option<PathBuf>,
    /// The fusion algorithm of the `--fuse` run.
    #[arg(long, value_name = "ID", requires = "fuse")]
    algorithm: Option<String>,
    /// Sets a parameter of the `--fuse` run, repeatable. A repeated key is
    /// last-wins.
    #[arg(long, value_name = "KEY=VALUE", requires = "fuse")]
    set: Vec<String>,
    /// Read and write `<DIR>/focusforge/settings.toml` -- recent projects,
    /// appearance, input map, export choice and performance -- instead of
    /// the one in the platform config directory.
    #[arg(long)]
    config_dir: Option<PathBuf>,
    /// Shows the notice for a newer release of this version without asking
    /// the release server; nothing with the start-up check switched off.
    #[arg(long, hide = true, value_name = "VERSION")]
    update_notice_preview: Option<String>,
    /// Shows one state of the About tab's update controls without asking the
    /// release server; use with `--settings-section about`.
    #[arg(
        long,
        hide = true,
        value_name = "STATE",
        value_parser = ["idle", "checking", "up-to-date", "newer", "skipped", "failed", "save-error"]
    )]
    about_preview: Option<String>,
    /// Shows the window in this language instead of the system language:
    /// `en`, `de`, `fr`, `es`, `it` or the pseudo-language `qps`.
    #[arg(long, hide = true, value_name = "CODE")]
    language: Option<String>,
    /// Opens the settings modal on the named section at startup:
    /// `performance`, `appearance`, `storage`, `input-map`, `diagnostics` or `about`.
    #[arg(long)]
    settings_section: Option<String>,
    /// Displays one Appearance design state at startup. This does not load,
    /// apply or persist a source-presentation preference.
    #[arg(long, value_enum)]
    appearance_preview: Option<AppearancePreview>,
    /// Selects the dock's tab row at startup: `images` or `settings`.
    #[arg(long)]
    dock_tab: Option<String>,
    /// Sets the toolbar's transport to a named run state at startup, for
    /// inspecting a state no click sequence currently reaches: `idle`,
    /// `running`, `paused`, `cancelling` or `failed`.
    #[arg(long)]
    toolbar_state: Option<String>,
    /// Opens the export modal at startup with literal preview text, for
    /// inspecting a state no click sequence quickly reaches: `ready`,
    /// `ready-png`, `ready-jpeg`, `ready-dng`, `ready-menu`, `writing`,
    /// `refused` or `refused-format`.
    #[arg(long)]
    export_dialog_preview: Option<String>,
    /// Opens the `Images` panel's sort menu at startup, for inspecting it
    /// with no click sequence.
    #[arg(long)]
    images_sort_menu_open: bool,
    /// Opens the projects overlay at startup, for inspecting every state of
    /// this surface with no click sequence. With `--fuse-tabs`, it opens once
    /// the last run settles instead. With `--open`, it stays open once the
    /// load lands.
    #[arg(long)]
    projects_overlay: bool,
    /// Opens the Live stack tab at startup, as "Take live stack" does. With
    /// `--open`, the loaded project's tab is selected once it lands.
    #[arg(long)]
    live_stack: bool,
    /// Reads capture profiles and confirmed drivers under DIR instead of the
    /// configuration folder.
    #[arg(long, value_name = "DIR")]
    capture_config_dir: Option<PathBuf>,
    /// With `--live-stack`, chooses the saved capture profile NAME.
    #[arg(long, requires = "live_stack", value_name = "NAME")]
    rig_profile: Option<String>,
    /// With `--rig-profile`, connects the chosen rig at startup.
    #[arg(long, requires = "rig_profile")]
    rig_connect: bool,
    /// With `--rig-profile`, runs the connection test at startup.
    #[arg(long, requires = "rig_profile")]
    rig_test: bool,
    /// With `--rig-profile`, opens the Rig settings overlay at startup.
    #[arg(long, requires = "rig_profile")]
    rig_settings: bool,
    /// With `--rig-settings`, types TEXT into the overlay's MOTION field
    /// ID (prerun_mm, jog_step_um, fine_jog_step_um).
    #[arg(long, requires = "rig_settings", value_name = "ID=TEXT")]
    rig_type: Vec<String>,
    /// With `--rig-settings`, presses the search button of the rail's device
    /// field ID (port, device).
    #[arg(long, requires = "rig_settings", value_name = "ID")]
    rig_search: Option<String>,
    /// Lists the overlay's devices from a canned scenario instead of this
    /// machine's: `one`, `several`, `many`, `none`, `error` or `slow`.
    #[cfg(feature = "capture-simulator")]
    #[arg(
        long,
        value_name = "SCENARIO",
        value_parser = ["one", "several", "many", "none", "error", "slow"]
    )]
    simulated_devices: Option<String>,
    /// With `--rig-settings`, presses the overlay's Delete, which asks first.
    #[arg(long, requires = "rig_settings")]
    rig_delete: bool,
    /// With `--live-stack`, opens the Rig settings overlay on a new profile.
    #[arg(long, requires = "live_stack", conflicts_with = "rig_settings")]
    rig_new_profile: bool,
    /// With `--rig-new-profile`, types NAME into the profile name field.
    #[arg(long, requires = "rig_new_profile", value_name = "NAME")]
    rig_name: Option<String>,
    /// With `--live-stack`, opens the rig popover at startup.
    #[arg(long, requires = "live_stack")]
    rig_menu: bool,
    /// With `--live-stack`, chooses Fine on the jog bar.
    #[arg(long, requires = "live_stack")]
    jog_fine: bool,
    /// With `--live-stack`, opens the jog bar's Set | Go to list.
    #[arg(long, requires = "live_stack")]
    jog_mode_menu: bool,
    /// With `--rig-connect` and `--capture-config-dir`, presses the jog bar's
    /// Back, Forward, Start or End, or chooses its Go to mode, once the rig is
    /// connected and idle; `start=TEXT` and `end=TEXT` type into that RANGE
    /// field at their turn. Repeatable; each press waits for the last.
    #[arg(long, requires_all = ["rig_connect", "capture_config_dir"], value_name = "back|forward|goto|start|end|FIELD=TEXT")]
    jog_press: Vec<String>,
    /// With `--live-stack`, types TEXT into the Settings field FIELD
    /// (start, end, step, settle_s, post_shot_s, frame_timeout_s).
    /// Repeatable.
    #[arg(long, requires = "live_stack", value_name = "FIELD=TEXT")]
    live_type: Vec<String>,
    /// Opens the step calculator overlay at startup.
    #[arg(long)]
    calculator: bool,
    /// Opens the Analytics overlay once the `--open` load, if any, has landed.
    #[arg(long)]
    analytics: bool,
    /// With `--analytics`, holds the count's worker for MS milliseconds.
    #[arg(long, requires = "analytics", value_name = "MS")]
    analytics_hold_ms: Option<u64>,
    /// With `--analytics`, counts in tiles of PX pixels.
    #[arg(long, requires = "analytics", value_name = "PX")]
    analytics_tile_size: Option<u32>,
    /// With `--analytics`, pauses the count MS milliseconds after each tile.
    #[arg(long, requires = "analytics", value_name = "MS")]
    analytics_tile_pause_ms: Option<u64>,
    /// With `--calculator` and `--live-stack`, presses "Apply values" after
    /// the typed entries.
    #[arg(long, requires_all = ["calculator", "live_stack"])]
    calculator_apply: bool,
    /// Presses `Save project` once the last `--fuse-tabs` run settles,
    /// accepting the proposed path without a dialog -- for inspecting the
    /// saved state with no click sequence.
    #[arg(long, requires = "fuse_tabs")]
    save_active_project: bool,
    /// Asks to close the active tab once the last `--fuse-tabs` run settles,
    /// as `Ctrl+W` does -- for inspecting the close question with no key
    /// press.
    #[arg(long, requires = "fuse_tabs")]
    request_close: bool,
    /// Asks to quit the window once the last `--fuse-tabs` run settles, as
    /// the app-drawn window-close control does -- for inspecting the quit
    /// question with no click.
    #[arg(long, requires = "fuse_tabs")]
    request_quit: bool,
    /// Cancels the genuine unsaved-work quit question after the last
    /// `--fuse-tabs` run settles, for observing guarded two-window lifetime.
    #[arg(long, requires = "fuse_tabs")]
    cancel_quit_after: Option<u64>,
    /// Selects editor mode once the last `--fuse-tabs` run settles, as
    /// clicking the mode switch's `Editor` segment does -- for inspecting
    /// the editor surface with no click sequence.
    #[arg(long, requires = "fuse_tabs")]
    enter_editor: bool,
    /// Presses the remove control of the frame at this index once the opened
    /// project has loaded, for inspecting the frame-set warning it raises on
    /// a checkpointed project with no click sequence.
    #[arg(long)]
    frame_remove_warning: Option<usize>,
    /// Presses `Export image` on the active tab's current row once the opened
    /// frames or project (`--fuse`, positional paths or `--open`) have settled
    /// and every `--fuse` or `--fuse-tabs` run has settled, confirming with the proposed destination
    /// -- a real export through `AppController`/`job::export_position`, not
    /// `--export-dialog-preview`'s literal text, for inspecting an actual
    /// refusal (or a real success) with no click sequence. `--save-active-project`
    /// and `--request-quit` wait for the export.
    #[arg(long)]
    export_active_row: bool,
    /// Selects these tab indices in turn and presses `Fuse stack` on each,
    /// right after `--open`, leaving the last one selected -- for
    /// inspecting a live run and the tabs queued behind it with no click
    /// sequence. Comma-separated. An index repeated waits until every earlier
    /// run has settled and any Keep/Discard question has been answered in
    /// the window, so `0,0` fuses tab 0 twice.
    #[arg(long, value_delimiter = ',')]
    fuse_tabs: Vec<usize>,
    /// Holds the Nth fuse run started in this launch (counted from 1, a whole
    /// number) in its fuse stage for `--slow-run-seconds`. Other runs keep
    /// their speed.
    #[arg(long, allow_hyphen_values = true)]
    slow_run: Option<String>,
    /// Minimum fuse running time, in whole seconds, of the run `--slow-run`
    /// selects. Defaults to 150.
    #[arg(long, allow_hyphen_values = true)]
    slow_run_seconds: Option<String>,
    /// Holds every folder or project load for this many whole seconds before
    /// it reads anything.
    #[arg(long, allow_hyphen_values = true)]
    slow_open: Option<String>,
    /// Writes every project save and image export into this existing folder
    /// under its proposed file name, with no save dialog. A file appears under
    /// its final name only once it is complete; a write cut short leaves a
    /// `.partial` file. Closing the window waits for an export that is still
    /// writing. A folder that is missing or not writable refuses the launch
    /// (exit 2).
    #[arg(long, value_name = "DIR", allow_hyphen_values = true)]
    save_folder: Option<String>,
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum ScreenshotWindow {
    Main,
    Comparison,
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum AppearancePreview {
    Default,
    Focus,
    Open,
    Disabled,
    SaveError,
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum UndockPane {
    Frame,
    Composite,
}

const TOOLBAR_STATES: [&str; 5] = ["idle", "running", "paused", "cancelling", "failed"];

/// Sets the export modal's own state directly, with no controller or
/// worker behind it, for inspecting the writing/refused states no click
/// sequence quickly reaches.
fn apply_export_dialog_preview(app: &AppWindow, spec: &str) {
    use focusforge_gui::entry::ProjectError;
    use focusforge_gui::job::ExportFormat;
    // `ready`, `ready-png`, `ready-jpeg`, `ready-dng`, `ready-menu` (TIFF
    // compression list open), `writing`, `refused` or `refused-format` (a
    // format cause, no `Find frames…`).
    let (stage, variant) = spec.split_once('-').unwrap_or((spec, ""));
    let choice = focusforge_gui::export_settings::ExportChoice {
        format: match variant {
            "png" => ExportFormat::Png,
            "jpeg" => ExportFormat::Jpeg,
            "dng" => ExportFormat::Dng,
            _ => ExportFormat::Tiff,
        },
        ..Default::default()
    };
    let open = (variant == "menu").then_some("tiff-compression");
    focusforge_gui::bridge::push_export_view(app, &choice.view(open));
    app.global::<Shell>().set_export_open(true);
    app.global::<Shell>()
        .set_export_context("Details · 2026-09-28 14:32".into());
    app.global::<Shell>().set_export_stage(stage.into());
    app.global::<Shell>()
        .set_export_can_locate(!(stage == "refused" && variant == "format"));
    let refusal = (stage == "refused").then(|| {
        job::ExportError::Project(if variant == "format" {
            ProjectError::ExportTooLarge {
                path: PathBuf::from("mantis_stacked.jpg"),
                format: "jpeg".into(),
                width: 70_000,
                height: 40_000,
                limit: 65_535,
            }
        } else {
            ProjectError::ExportSourcesUnavailable {
                path: PathBuf::from("mantis_stacked.tif"),
                detail: "missing: mantis_014.tif\nchanged: mantis_037.tif".into(),
            }
        })
    });
    let lines: Vec<slint::SharedString> = refusal
        .iter()
        .flat_map(job::export_refusal_lines)
        .map(|line| focusforge_gui::texts::render(app, &line).into())
        .collect();
    app.global::<Shell>()
        .set_export_refusal_lines(slint::ModelRc::new(slint::VecModel::from(lines)));
}

/// The post-fuse actions `start_fuse_tabs_timer` may run once every pressed
/// tab settles, bundled to keep the function's argument count down.
struct FuseTabsFollowUp {
    save: bool,
    close: bool,
    quit: bool,
    overlay: bool,
    enter_editor: bool,
    cancel_quit_after: Option<u64>,
}

/// Presses `Fuse stack` on each of `indices` in turn, once every `--open`
/// load has settled (`open_timer` is the load timer starting them): an
/// earlier press for a tab not yet open lands on the tab before it and is
/// ignored. An index already pressed waits until no run is pending and no
/// tab holds a Keep/Discard question; a press on a parked tab would
/// discard its result.
/// Once every press is made and every run settled, `save` presses `Save
/// project` on the proposed path, `overlay` opens the projects overlay, and
/// `enter_editor` selects editor mode.
fn start_fuse_tabs_timer(
    app_weak: slint::Weak<AppWindow>,
    controller: Arc<Mutex<AppController>>,
    slot: &Rc<RefCell<Option<slint::Timer>>>,
    indices: Vec<usize>,
    follow_up: FuseTabsFollowUp,
    open_timer: &Rc<RefCell<Option<slint::Timer>>>,
    export_gate: &ExportGate,
) {
    let FuseTabsFollowUp {
        save,
        close,
        quit,
        overlay,
        enter_editor,
        cancel_quit_after,
    } = follow_up;
    let timer_slot = slot.clone();
    let open_timer = open_timer.clone();
    let ExportGate {
        timer: export_timer,
        fuse_presses_left: presses_left,
    } = export_gate.clone();
    presses_left.set(!indices.is_empty());
    let mut pending: std::collections::VecDeque<usize> = indices.into();
    let mut pressed: Vec<usize> = Vec::new();
    let timer = slint::Timer::default();
    timer.start(slint::TimerMode::Repeated, job::POLL, move || {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        if controller.lock().unwrap().load_in_flight()
            || open_timer
                .borrow()
                .as_ref()
                .is_some_and(slint::Timer::running)
        {
            return;
        }
        while let Some(&index) = pending.front() {
            if pressed.contains(&index) && {
                let controller = controller.lock().unwrap();
                controller.work_pending() || controller.parked_run_waiting()
            } {
                return;
            }
            pending.pop_front();
            pressed.push(index);
            // The window's own callbacks, so a press here arms the poll
            // timer exactly as a click on the button does.
            app.global::<Shell>().invoke_tab_selected(index as i32);
            app.global::<Shell>().invoke_fuse_requested();
        }
        presses_left.set(false);
        if (save || close || quit || overlay || enter_editor || cancel_quit_after.is_some()) && {
            let controller = controller.lock().unwrap();
            controller.work_pending() || controller.pending_divergence().is_some()
        } || export_timer
            .borrow()
            .as_ref()
            .is_some_and(slint::Timer::running)
        {
            return;
        }
        if enter_editor {
            app.global::<Shell>().invoke_mode_selected("editor".into());
        }
        if save {
            controller
                .lock()
                .unwrap()
                .save_active_project(|proposed| Some(save_destination(proposed)));
        }
        if close {
            let mut controller = controller.lock().unwrap();
            if let Some(i) = controller.active_project() {
                controller.request_close(i);
            }
        }
        if quit {
            controller.lock().unwrap().window_close();
        }
        if let Some(ms) = cancel_quit_after {
            controller.lock().unwrap().window_close();
            let app_weak = app.as_weak();
            slint::Timer::single_shot(Duration::from_millis(ms), move || {
                if let Some(app) = app_weak.upgrade() {
                    app.global::<Shell>().invoke_close_guard_cancelled();
                }
            });
        }
        if overlay && !controller.lock().unwrap().projects_overlay_open() {
            controller.lock().unwrap().toggle_projects_overlay();
        }
        if let Some(t) = timer_slot.borrow().as_ref() {
            t.stop();
        }
    });
    *slot.borrow_mut() = Some(timer);
}

/// What `--fuse` starts, `None` without the flag. The error is the message
/// that refuses the launch.
fn fuse_launch(args: &Args) -> Result<Option<LaunchSettings>, String> {
    let Some(folder) = &args.fuse else {
        return Ok(None);
    };
    if !folder.is_dir() {
        return Err(format!("--fuse expects a folder, got {}", folder.display()));
    }
    settings_panel::launch_settings(args.algorithm.as_deref(), &args.set).map(Some)
}

/// Presses `Fuse stack` for `--fuse` once its folder, and the answer to any
/// grouping question, have loaded (`open_timer` is the load timer). The press
/// is made only when exactly one tab was added: a refused open adds none and
/// an `N projects` answer adds several.
fn start_fuse_folder_timer(
    app_weak: slint::Weak<AppWindow>,
    controller: Arc<Mutex<AppController>>,
    slot: &Rc<RefCell<Option<slint::Timer>>>,
    launch: LaunchSettings,
    open_timer: &Rc<RefCell<Option<slint::Timer>>>,
    export_gate: &ExportGate,
) {
    let timer_slot = slot.clone();
    let open_timer = open_timer.clone();
    let presses_left = export_gate.fuse_presses_left.clone();
    presses_left.set(true);
    let tabs_before = controller.lock().unwrap().project_tabs().len();
    let timer = slint::Timer::default();
    timer.start(slint::TimerMode::Repeated, job::POLL, move || {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        let press = {
            let mut controller = controller.lock().unwrap();
            if controller.load_in_flight()
                || controller.pending_question().is_some()
                || open_timer
                    .borrow()
                    .as_ref()
                    .is_some_and(slint::Timer::running)
            {
                return;
            }
            let one_new_tab = controller.project_tabs().len() == tabs_before + 1;
            if one_new_tab {
                controller.choose_launch_settings(&launch.algorithm, &launch.settings);
            }
            // A disabled button takes no press.
            one_new_tab && controller.fuse_enabled()
        };
        if press {
            // The button's own callback, so the run is armed as a click arms it.
            app.global::<Shell>().invoke_fuse_requested();
        }
        presses_left.set(false);
        if let Some(t) = timer_slot.borrow().as_ref() {
            t.stop();
        }
    });
    *slot.borrow_mut() = Some(timer);
}

/// Presses the remove control of frame `index` once every `--open` load has
/// settled (`open_timer` is the load timer starting them), so the press acts
/// on the last-opened project and raises its frame-set warning. With nothing
/// to open it fires on the first tick.
fn start_frame_remove_timer(
    app_weak: slint::Weak<AppWindow>,
    controller: Arc<Mutex<AppController>>,
    slot: &Rc<RefCell<Option<slint::Timer>>>,
    index: usize,
    open_timer: &Rc<RefCell<Option<slint::Timer>>>,
) {
    let timer_slot = slot.clone();
    let open_timer = open_timer.clone();
    let timer = slint::Timer::default();
    timer.start(slint::TimerMode::Repeated, job::POLL, move || {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        if controller.lock().unwrap().load_in_flight()
            || open_timer
                .borrow()
                .as_ref()
                .is_some_and(slint::Timer::running)
        {
            return;
        }
        app.global::<Shell>()
            .invoke_images_frame_remove_requested(index as i32);
        if let Some(t) = timer_slot.borrow().as_ref() {
            t.stop();
        }
    });
    *slot.borrow_mut() = Some(timer);
}

/// Presses the jog bar's control named by each of `presses` in turn, each
/// once the rig is connected and no move runs. The timer holds itself and stops
/// after the last press.
fn start_jog_press_timer(
    app_weak: slint::Weak<AppWindow>,
    controller: Arc<Mutex<AppController>>,
    presses: Vec<String>,
) {
    let slot: Rc<RefCell<Option<slint::Timer>>> = Rc::default();
    let timer_slot = slot.clone();
    let mut presses = presses.into_iter();
    let timer = slint::Timer::default();
    timer.start(slint::TimerMode::Repeated, job::POLL, move || {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        if !controller.lock().unwrap().jog_bar_view().idle {
            return;
        }
        match presses.next().as_deref() {
            Some("back") => app.global::<Shell>().invoke_jog_back_pressed(),
            Some("forward") => app.global::<Shell>().invoke_jog_forward_pressed(),
            Some("goto") => app.global::<Shell>().invoke_jog_mode_chosen("goto".into()),
            Some("start") => app.global::<Shell>().invoke_jog_start_pressed(),
            Some("end") => app.global::<Shell>().invoke_jog_end_pressed(),
            Some(other) => match other.split_once('=') {
                Some((field @ ("start" | "end"), text)) => {
                    app.global::<Shell>().invoke_live_range_edited(field.into(), text.into());
                }
                _ => tracing::warn!(
                    "--jog-press expects back, forward, goto, start, end, start=TEXT or end=TEXT, got {other:?}"
                ),
            },
            None => {
                if let Some(timer) = timer_slot.borrow().as_ref() {
                    timer.stop();
                }
            }
        }
    });
    *slot.borrow_mut() = Some(timer);
}

/// The first load a launch starts and the `--open` paths queued behind it:
/// the `--fuse` folder, else the positional paths together, else the first
/// `--open` path alone.
fn startup_loads(args: &Args) -> Option<(Vec<PathBuf>, Vec<PathBuf>)> {
    if let Some(folder) = &args.fuse {
        return Some((vec![folder.clone()], Vec::new()));
    }
    if !args.paths.is_empty() {
        return Some((args.paths.clone(), args.open.clone()));
    }
    let (first, rest) = args.open.split_first()?;
    Some((vec![first.clone()], rest.to_vec()))
}

/// Whether `--export-active-row` has a load to wait for: `--fuse`, positional
/// paths or `--open`.
fn export_active_row_runs(args: &Args) -> bool {
    args.export_active_row && startup_loads(args).is_some()
}

/// What `--export-active-row` and `--fuse-tabs` wait on in each other: the
/// export timer's slot, and whether a `--fuse-tabs` press is still to come.
#[derive(Clone, Default)]
struct ExportGate {
    timer: Rc<RefCell<Option<slint::Timer>>>,
    fuse_presses_left: Rc<Cell<bool>>,
}

/// Presses `Export image` and confirms with the proposed destination once
/// the opened frames or project and every `--fuse-tabs` run have settled,
/// then polls the real worker
/// (`AppController::settle_export`) to completion and repaints --
/// `--export-active-row`'s own timer, `start_fuse_tabs_timer`'s pattern for
/// one press instead of several.
fn start_export_active_row_timer(
    app_weak: slint::Weak<AppWindow>,
    controller: Arc<Mutex<AppController>>,
    slot: &Rc<RefCell<Option<slint::Timer>>>,
    fuse_presses_left: &Rc<Cell<bool>>,
) {
    let timer_slot = slot.clone();
    let fuse_presses_left = fuse_presses_left.clone();
    let mut pressed = false;
    let mut started = false;
    let timer = slint::Timer::default();
    timer.start(slint::TimerMode::Repeated, job::POLL, move || {
        let Some(app) = app_weak.upgrade() else {
            return;
        };
        if !pressed {
            let mut controller = controller.lock().unwrap();
            if controller.load_in_flight()
                || fuse_presses_left.get()
                || controller.work_pending()
                || controller.pending_divergence().is_some()
            {
                return;
            }
            controller.checkpoint_export_requested();
            controller.export_confirmed(|proposed| Some(save_destination(proposed)));
            started = controller.take_export_started();
            pressed = true;
            bridge::push_export_dialog(&app, &controller);
            if !started && let Some(t) = timer_slot.borrow().as_ref() {
                t.stop();
            }
            return;
        }
        if started {
            let done = controller.lock().unwrap().settle_export();
            bridge::push_export_dialog(&app, &controller.lock().unwrap());
            if !done {
                return;
            }
        }
        if let Some(t) = timer_slot.borrow().as_ref() {
            t.stop();
        }
    });
    *slot.borrow_mut() = Some(timer);
}

/// Parses `"WxH"`; `None` on anything else, including a missing or
/// non-numeric dimension.
fn parse_size(spec: &str) -> Option<(u32, u32)> {
    let (w, h) = spec.split_once('x')?;
    Some((w.parse().ok()?, h.parse().ok()?))
}

fn block_on<F: std::future::Future>(future: F) -> F::Output {
    let waker = std::task::Waker::noop();
    let mut context = std::task::Context::from_waker(waker);
    let mut future = std::pin::pin!(future);
    loop {
        match future.as_mut().poll(&mut context) {
            std::task::Poll::Ready(result) => return result,
            std::task::Poll::Pending => std::thread::yield_now(),
        }
    }
}

/// Indices of `types` ordered GPU-backed first, software (`Cpu`) last; the
/// enumeration order is kept inside a type.
fn adapter_order(types: &[wgpu::DeviceType]) -> Vec<usize> {
    use wgpu::DeviceType::{Cpu, DiscreteGpu, IntegratedGpu, Other, VirtualGpu};
    let rank = |device_type: wgpu::DeviceType| match device_type {
        DiscreteGpu => 0,
        IntegratedGpu => 1,
        VirtualGpu => 2,
        Other => 3,
        Cpu => 4,
    };
    let mut order: Vec<usize> = (0..types.len()).collect();
    order.sort_by_key(|&index| rank(types[index]));
    order
}

/// Returns the first candidate whose `request` succeeds, trying them in
/// order. When none does, the error names every candidate and its failure.
fn first_working_adapter<A, D>(
    candidates: Vec<(String, A)>,
    mut request: impl FnMut(&A) -> Result<D, String>,
) -> Result<(A, D), String> {
    if candidates.is_empty() {
        return Err("no wgpu adapter for the selected backends".to_string());
    }
    let mut failures = Vec::new();
    for (name, adapter) in candidates {
        match request(&adapter) {
            Ok(device) => return Ok((adapter, device)),
            Err(error) => failures.push(format!("{name}: {error}")),
        }
    }
    Err(failures.join("; "))
}

/// Builds the one device used by Slint and every imported canvas texture.
fn manual_wgpu_configuration(
    #[cfg(target_os = "linux")] display_backend: LinuxDisplayBackend,
) -> Result<slint::wgpu_30::WGPUConfiguration, String> {
    let flags = wgpu::InstanceFlags::from_build_config().with_env();
    #[cfg(target_os = "linux")]
    let flags = adjust_manual_wgpu_flags(
        flags,
        display_backend,
        std::env::var_os("WGPU_VALIDATION").is_some(),
    );
    let backends = wgpu::Backends::from_env().unwrap_or_default();
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
        backends,
        flags,
        backend_options: wgpu::BackendOptions::from_env_or_default(),
        memory_budget_thresholds: wgpu::MemoryBudgetThresholds::default(),
        display: None,
    });
    let adapters = block_on(instance.enumerate_adapters(backends));
    let types: Vec<_> = adapters
        .iter()
        .map(|adapter| adapter.get_info().device_type)
        .collect();
    let mut adapters: Vec<_> = adapters.into_iter().map(Some).collect();
    let candidates = adapter_order(&types)
        .into_iter()
        .filter_map(|index| adapters[index].take())
        .map(|adapter| (adapter.get_info().name, adapter))
        .collect();
    let (adapter, (device, queue)) = first_working_adapter(candidates, |adapter| {
        let limits = focusforge_gpu::limits::device_limits(&adapter.limits());
        block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("focusforge-gui-device"),
            required_features: focusforge_gpu::limits::REQUIRED_FEATURES,
            required_limits: limits,
            experimental_features: wgpu::ExperimentalFeatures::disabled(),
            memory_hints: wgpu::MemoryHints::default(),
            trace: wgpu::Trace::default(),
        }))
        .map_err(|error| error.to_string())
    })
    .map_err(|error| format!("could not create FocusForge's shared wgpu device: {error}"))?;
    let info = adapter.get_info();
    tracing::info!("graphics adapter {} on {:?}", info.name, info.backend);
    if info.device_type == wgpu::DeviceType::Cpu {
        tracing::warn!(
            "no GPU-backed adapter works; rendering on the software adapter {}",
            info.name
        );
    }

    // Slint drops its Manual queue from thread-local backend state at process
    // shutdown, after wgpu's queue lock trace has already been destroyed.
    let _queue_until_process_exit = Box::leak(Box::new(queue.clone()));

    Ok(slint::wgpu_30::WGPUConfiguration::Manual {
        instance,
        adapter,
        device,
        queue,
    })
}

#[cfg(target_os = "linux")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LinuxDisplayBackend {
    X11,
    Wayland,
}

#[cfg(target_os = "linux")]
impl LinuxDisplayBackend {
    fn from_environment() -> Result<Self, ExitCode> {
        Self::from_availability(
            std::env::var_os("DISPLAY").is_some(),
            std::env::var_os("WAYLAND_DISPLAY").is_some(),
        )
        .ok_or_else(|| {
            tracing::error!("no Linux display is available: set DISPLAY or WAYLAND_DISPLAY");
            ExitCode::from(1)
        })
    }

    fn from_availability(display: bool, wayland: bool) -> Option<Self> {
        match (display, wayland) {
            (true, _) => Some(Self::X11),
            (false, true) => Some(Self::Wayland),
            (false, false) => None,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::X11 => "winit-x11",
            Self::Wayland => "winit-wayland",
        }
    }
}

/// The launcher's startup tokens, `DESKTOP_STARTUP_ID` then
/// `XDG_ACTIVATION_TOKEN`; nothing off Linux.
#[cfg(target_os = "linux")]
type LaunchTokens = (Option<String>, Option<String>);
#[cfg(not(target_os = "linux"))]
struct LaunchTokens;

/// Reads the launcher's startup tokens and removes them from the process
/// environment, so no thread or child process started later inherits them.
fn take_launch_tokens() -> LaunchTokens {
    #[cfg(target_os = "linux")]
    {
        let tokens = (
            std::env::var("DESKTOP_STARTUP_ID").ok(),
            std::env::var("XDG_ACTIVATION_TOKEN").ok(),
        );
        winit::platform::startup_notify::reset_activation_token_env();
        tokens
    }
    #[cfg(not(target_os = "linux"))]
    LaunchTokens
}

/// The token that ends the launcher's startup notification: the variable of
/// the session `backend` opens (X11 reads `DESKTOP_STARTUP_ID`, Wayland
/// `XDG_ACTIVATION_TOKEN`), the other one when that is unset or empty.
#[cfg(target_os = "linux")]
fn startup_token(
    backend: LinuxDisplayBackend,
    x11: Option<String>,
    wayland: Option<String>,
) -> Option<String> {
    let (first, second) = match backend {
        LinuxDisplayBackend::X11 => (x11, wayland),
        LinuxDisplayBackend::Wayland => (wayland, x11),
    };
    [first, second]
        .into_iter()
        .flatten()
        .find(|token| !token.is_empty())
}

#[cfg(target_os = "linux")]
fn adjust_manual_wgpu_flags(
    mut flags: wgpu::InstanceFlags,
    display_backend: LinuxDisplayBackend,
    validation_explicit: bool,
) -> wgpu::InstanceFlags {
    if display_backend == LinuxDisplayBackend::Wayland && !validation_explicit {
        // WGPU validation registers an EGL callback that can outlive tracing's
        // thread-local state during native Wayland debug teardown.
        flags.remove(wgpu::InstanceFlags::VALIDATION);
    }
    flags
}

#[cfg(target_os = "linux")]
fn linux_event_loop_builder(backend: LinuxDisplayBackend) -> slint::winit_030::EventLoopBuilder {
    let mut builder = winit::event_loop::EventLoop::<SlintEvent>::with_user_event();
    match backend {
        LinuxDisplayBackend::X11 => {
            builder.with_x11();
        }
        LinuxDisplayBackend::Wayland => {
            builder.with_wayland();
        }
    }
    builder
}

fn begin_lifecycle(generation: &std::cell::Cell<u64>) -> u64 {
    let next = generation.get().wrapping_add(1);
    generation.set(next);
    next
}

fn teardown_is_current(generation: &std::cell::Cell<u64>, teardown: u64) -> bool {
    generation.get() == teardown
}

/// Logs why the window could not start and returns the exit code. A Windows
/// process started without any stderr (Explorer, the Start menu) also shows
/// the message, since nothing else would; a captured stderr gets no dialog.
fn startup_failed(message: &str) -> ExitCode {
    tracing::error!("{message}");
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        if std::io::stderr().as_raw_handle().is_null() {
            rfd::MessageDialog::new()
                .set_level(rfd::MessageLevel::Error)
                .set_title("FocusForge")
                .set_description(message)
                .set_buttons(rfd::MessageButtons::Ok)
                .show();
        }
    }
    ExitCode::from(1)
}

/// Selects Slint's pinned wgpu 30 backend before any window is created.
/// Returns whether the session is native Wayland, where dropping files onto
/// the window does not work.
fn select_backend(
    controller: Arc<Mutex<AppController>>,
    canvas: Rc<RefCell<Canvas>>,
    app_handle: Rc<RefCell<Option<slint::Weak<AppWindow>>>>,
    toast_timer: Rc<RefCell<Option<slint::Timer>>>,
    launch_tokens: LaunchTokens,
) -> Result<bool, ExitCode> {
    #[cfg(target_os = "linux")]
    let display_backend = LinuxDisplayBackend::from_environment()?;
    let config = match manual_wgpu_configuration(
        #[cfg(target_os = "linux")]
        display_backend,
    ) {
        Ok(config) => config,
        Err(error) => return Err(startup_failed(&error)),
    };
    // The compute device's Vulkan instance is created and enumerated here, on
    // the thread that renders and before any job thread exists: the Vulkan
    // loader frees the drivers a new instance finds no device on while
    // debug-utils object naming on the window's instance walks the same
    // lists under another lock. A failure is stored and fuse runs fall back
    // to the CPU.
    let _ = focusforge_gpu::device::shared_device();
    #[cfg(not(target_os = "linux"))]
    let LaunchTokens = launch_tokens;
    // The drop route is installed on this *existing* `BackendSelector`
    // chain, before any window exists, which is why `controller` and
    // `canvas` are both built before `select_backend` runs rather than
    // inside `bridge::install`.
    let selector = slint::BackendSelector::new().backend_name("winit".into());
    #[cfg(target_os = "linux")]
    let selector =
        selector.with_winit_event_loop_builder(linux_event_loop_builder(display_backend));
    // The hook runs for every window; only the first takes the token.
    #[cfg(target_os = "linux")]
    let selector = match startup_token(display_backend, launch_tokens.0, launch_tokens.1) {
        Some(token) => {
            let token = std::cell::Cell::new(Some(winit::window::ActivationToken::from_raw(token)));
            selector.with_winit_window_attributes_hook(move |attributes| match token.take() {
                Some(token) => attributes.with_activation_token(token),
                None => attributes,
            })
        }
        None => selector,
    };
    let selector = selector
        .require_wgpu_30(config)
        .with_winit_custom_application_handler(bridge::DropHandler::new(
            controller,
            canvas,
            app_handle,
            toast_timer,
        ));
    if let Err(e) = selector.select() {
        #[cfg(target_os = "linux")]
        let message = format!(
            "cannot open the {} display (check DISPLAY and WAYLAND_DISPLAY): {e}",
            display_backend.label()
        );
        #[cfg(not(target_os = "linux"))]
        let message = e.to_string();
        return Err(startup_failed(&message));
    }
    #[cfg(target_os = "linux")]
    println!(
        "selected backend: {}, renderer: renderer-femtovg-wgpu (wgpu 30.0.2, Manual)",
        display_backend.label()
    );
    #[cfg(not(target_os = "linux"))]
    println!("selected backend: winit, renderer: renderer-femtovg-wgpu (wgpu 30.0.2, Manual)");
    #[cfg(target_os = "linux")]
    return Ok(display_backend == LinuxDisplayBackend::Wayland);
    #[cfg(not(target_os = "linux"))]
    Ok(false)
}

#[cfg(target_os = "linux")]
fn log_native_display<T: ComponentHandle + 'static>(app: &T) {
    let app = app.as_weak();
    slint::Timer::single_shot(Duration::from_millis(150), move || {
        let resolved = app
            .upgrade()
            .and_then(|app| {
                app.window()
                    .with_winit_window(|native| native.xdg_toplevel().is_some())
            })
            .map(|wayland| {
                if wayland {
                    "winit-wayland"
                } else {
                    "winit-x11"
                }
            })
            .unwrap_or("unavailable");
        println!("resolved native display: {resolved}");
    });
}

/// Timing state shared by the undock sequence in `run` and the timers of
/// `run_window`.
#[derive(Clone, Default)]
struct Inspection {
    /// Fires `--exit-after`; re-armed when the pane is undocked.
    watchdog: Rc<slint::Timer>,
    /// Set once the last `--undock-pane`, `--dock-after` and `--reopen-after`
    /// step has run.
    settled: Rc<std::cell::Cell<bool>>,
}

/// Longest `--undock-pane` waits for its project to load before `--exit-after`
/// ends the run.
const UNDOCK_STARTUP_LIMIT: Duration = Duration::from_secs(60);

/// Size the detached comparison window asks for, in logical pixels.
const COMPARISON_PREFERRED: (u32, u32) = (820, 600);

/// The first thing keeping `--screenshot-when-ready` from capturing: the
/// undock sequence, the detached window, or its size, in that order.
fn comparison_missing(settled: bool, window: Option<(slint::PhysicalSize, f32)>) -> Option<String> {
    if !settled {
        return Some("the undock sequence has not finished".into());
    }
    let Some((size, scale)) = window else {
        return Some("no detached comparison window is open".into());
    };
    let (width, height) = COMPARISON_PREFERRED;
    if size.width as f32 >= width as f32 * scale && size.height as f32 >= height as f32 * scale {
        return None;
    }
    Some(format!(
        "the detached window is {}x{}, below the preferred {width}x{height} at scale {scale}",
        size.width, size.height
    ))
}

/// Installs the exit-after and resize timers, then runs the event loop.
/// Returns the process exit code.
///
/// The size timer fires at 50 ms, not a literal 0 ms: measured on this
/// Wayland session, a 0 ms delay still raced `show()`'s own initial layout
/// commit and lost -- the written PNG's width silently reverted to
/// `preferred-width` while height applied correctly, the same asymmetry
/// slint-ui/slint#13245 describes. 50 ms clears the race; the exit-after
/// timer's own screenshot is what proves it.
fn run_window<T: ComponentHandle + 'static>(
    app: T,
    args: &Args,
    controller: Option<Arc<Mutex<AppController>>>,
    canvas: Option<Rc<RefCell<Canvas>>>,
    app_handle: Option<slint::Weak<AppWindow>>,
    inspection: &Inspection,
) -> i32 {
    let exit_code = std::rc::Rc::new(std::cell::Cell::new(0i32));
    let device: Rc<RefCell<Option<wgpu::Device>>> = Rc::new(RefCell::new(None));
    let closing = Rc::new(std::cell::Cell::new(false));
    let forced_loss = Rc::new(std::cell::Cell::new(false));
    let loss_reported = Rc::new(std::cell::Cell::new(false));
    let lifecycle = Rc::new(std::cell::Cell::new(0));

    {
        let device = device.clone();
        let closing = closing.clone();
        let lifecycle = lifecycle.clone();
        let controller = controller.clone();
        let canvas = canvas.clone();
        let app_handle = app_handle.clone();
        let last_scale = std::cell::Cell::new(app.window().scale_factor());
        if let Err(e) = app
            .window()
            .set_rendering_notifier(move |state, api| match state {
                slint::RenderingState::RenderingSetup => {
                    begin_lifecycle(&lifecycle);
                    let slint::GraphicsAPI::WGPU30 {
                        device: next,
                        queue,
                        ..
                    } = api
                    else {
                        return;
                    };
                    focusforge_gpu::errors::install_handlers(next);
                    *device.borrow_mut() = Some(next.clone());
                    if let (Some(controller), Some(canvas), Some(app)) = (
                        controller.as_ref(),
                        canvas.as_ref(),
                        app_handle.as_ref().and_then(|app| app.upgrade()),
                    ) {
                        canvas
                            .borrow_mut()
                            .attach_device(next.clone(), queue.clone());
                        controller
                            .lock()
                            .unwrap()
                            .attach_blender(focusforge_gpu::blend::Blender::new(next, queue));
                        let controller = controller.clone();
                        let canvas = canvas.clone();
                        slint::Timer::single_shot(Duration::ZERO, move || {
                            bridge::repaint(&app, &controller, &canvas);
                        });
                    }
                }
                slint::RenderingState::RenderingTeardown => {
                    if closing.get() {
                        return;
                    }
                    let teardown = lifecycle.get();
                    let device = device.clone();
                    let canvas = canvas.clone();
                    let controller = controller.clone();
                    let app_handle = app_handle.clone();
                    let lifecycle = lifecycle.clone();
                    slint::Timer::single_shot(Duration::ZERO, move || {
                        if !teardown_is_current(&lifecycle, teardown) {
                            return;
                        }
                        if let Some(app) = app_handle.and_then(|app| app.upgrade()) {
                            app.global::<Shell>()
                                .set_frame_source(slint::Image::default());
                            app.global::<Shell>()
                                .set_composite_source(slint::Image::default());
                        }
                        if let Some(canvas) = canvas {
                            canvas.borrow_mut().detach_device();
                        }
                        if let Some(controller) = controller {
                            controller.lock().unwrap().detach_blender();
                        }
                        *device.borrow_mut() = None;
                    });
                }
                // Slint reports no scale-factor change on its own, and one
                // without a resize leaves the pane geometry stale.
                slint::RenderingState::BeforeRendering => {
                    bridge::record_frame_begin();
                    if let Some(app) = app_handle.as_ref().and_then(|app| app.upgrade())
                        && last_scale.replace(app.window().scale_factor())
                            != app.window().scale_factor()
                    {
                        slint::Timer::single_shot(Duration::ZERO, move || {
                            app.global::<Shell>().invoke_canvas_resized();
                        });
                    }
                }
                slint::RenderingState::AfterRendering => bridge::record_frame_rendered(),
                _ => {}
            })
        {
            tracing::error!("could not register graphics notifier: {e}");
            return 1;
        }
    }

    if let Some(spec) = args.size.clone() {
        let app_weak = app.as_weak();
        slint::Timer::single_shot(Duration::from_millis(50), move || {
            let Some(app) = app_weak.upgrade() else {
                return;
            };
            if let Some((w, h)) = parse_size(&spec) {
                app.window().set_size(slint::PhysicalSize::new(w, h));
            } else {
                tracing::warn!("--size expects WxH, got {spec:?}");
            }
        });
    }

    #[cfg(feature = "gpu-tests")]
    if let Some(ms) = std::env::var("FF_FORCE_DEVICE_LOST_MS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
    {
        let device = device.clone();
        let forced_loss = forced_loss.clone();
        slint::Timer::single_shot(Duration::from_millis(ms), move || {
            if let Some(device) = device.borrow().as_ref() {
                forced_loss.set(true);
                device.destroy();
                let _ = device.poll(wgpu::PollType::Poll);
            }
        });
    }

    if let Some(ms) = args.exit_after {
        let app_weak = app.as_weak();
        let screenshot_path = args.screenshot.clone();
        let screenshot_window = args.screenshot_window;
        let when_ready = args.screenshot_when_ready;
        let settled = inspection.settled.clone();
        let exit_code = exit_code.clone();
        let closing = closing.clone();
        let startup_limit = if args.undock_pane.is_some() {
            Duration::from_millis(ms).max(UNDOCK_STARTUP_LIMIT)
        } else {
            Duration::from_millis(ms)
        };
        inspection
            .watchdog
            .start(slint::TimerMode::SingleShot, startup_limit, move || {
                if when_ready {
                    let missing =
                        comparison_missing(settled.get(), bridge::comparison_window_size())
                            .unwrap_or_else(|| "the detached window is not rendering".into());
                    tracing::error!("--screenshot-when-ready never became ready: {missing}");
                    exit_code.set(1);
                } else if let Some(app) = app_weak.upgrade()
                    && let Some(path) = &screenshot_path
                {
                    if focusforge_gpu::errors::device_lost() {
                        tracing::error!(
                            "--screenshot skipped: the graphics device is already lost"
                        );
                    } else {
                        let snapshot = match screenshot_window {
                            ScreenshotWindow::Main => app.window().take_snapshot().map(Some),
                            ScreenshotWindow::Comparison => bridge::comparison_snapshot(),
                        };
                        match snapshot {
                            Ok(None) => {
                                tracing::error!(
                                    "--screenshot-window comparison requires a detached pane"
                                );
                                exit_code.set(1);
                            }
                            Ok(Some(buffer)) => {
                                if let Err(e) = screenshot::write_png(&buffer, path) {
                                    tracing::error!("--screenshot failed: {e}");
                                    exit_code.set(1);
                                }
                            }
                            Err(e) => {
                                tracing::error!("take_snapshot failed: {e}");
                                exit_code.set(1);
                            }
                        }
                    }
                }

                closing.set(true);
                let _ = slint::quit_event_loop();
            });
    }

    // Captures the detached window once the undock sequence has finished and
    // the window can be rendered at its preferred size.
    let ready_timer = slint::Timer::default();
    if args.screenshot_when_ready
        && let Some(path) = args.screenshot.clone()
    {
        let settled = inspection.settled.clone();
        let exit_code = exit_code.clone();
        let closing = closing.clone();
        ready_timer.start(
            slint::TimerMode::Repeated,
            Duration::from_millis(50),
            move || {
                if closing.get()
                    || comparison_missing(settled.get(), bridge::comparison_window_size()).is_some()
                {
                    return;
                }
                // A window that has not drawn its first frame refuses the
                // snapshot; the next tick asks again.
                let Ok(Some(buffer)) = bridge::comparison_snapshot() else {
                    return;
                };
                if let Err(e) = screenshot::write_png(&buffer, &path) {
                    tracing::error!("--screenshot failed: {e}");
                    exit_code.set(1);
                }
                closing.set(true);
                let _ = slint::quit_event_loop();
            },
        );
    }

    // Polls for a lost device every 250 ms, off the render path entirely --
    // the flag other code reads is only ever this fresh. Bound to a local so
    // dropping it at function exit stops it. Latched: the loss flag is never
    // cleared, so a second tick before the loop unwinds must not repeat it.
    let loss_timer = slint::Timer::default();
    {
        let exit_code = exit_code.clone();
        let device = device.clone();
        let closing = closing.clone();
        let loss_reported = loss_reported.clone();
        let latched = std::cell::Cell::new(false);
        loss_timer.start(
            slint::TimerMode::Repeated,
            Duration::from_millis(250),
            move || {
                if latched.get() {
                    return;
                }
                if let Some(device) = device.borrow().as_ref().cloned() {
                    let _ = device.poll(wgpu::PollType::Poll);
                }
                if focusforge_gpu::errors::device_lost() {
                    latched.set(true);
                    loss_reported.set(true);
                    tracing::error!("ending the session: the graphics device is gone");
                    exit_code.set(3);
                    closing.set(true);
                    let _ = slint::quit_event_loop();
                }
            },
        );
    }

    #[cfg(target_os = "linux")]
    log_native_display(&app);

    let run_result = app.run();
    bridge::shutdown_windows();
    // Quitting never interrupts a write in progress.
    if let Some(controller) = &controller {
        let mut controller = controller.lock().unwrap();
        controller.stop_background_work();
        controller.finish_saves();
        controller.finish_compactions();
        controller.detach_blender();
        controller.remove_own_stores();
    }
    if let Some(app) = app_handle.and_then(|app| app.upgrade()) {
        app.global::<Shell>()
            .set_frame_source(slint::Image::default());
        app.global::<Shell>()
            .set_composite_source(slint::Image::default());
    }
    if let Some(canvas) = canvas {
        canvas.borrow_mut().detach_device();
    }
    if let Err(e) = run_result {
        tracing::error!("event loop exited with an error: {e}");
        if let Some(device) = device.borrow().as_ref().cloned() {
            let _ = device.poll(wgpu::PollType::Poll);
        }
        if focusforge_gpu::errors::device_lost() || forced_loss.get() {
            if !loss_reported.replace(true) {
                tracing::error!("ending the session: the graphics device is gone");
            }
            exit_code.set(3);
        } else if exit_code.get() == 0 {
            exit_code.set(1);
        }
    }
    *device.borrow_mut() = None;
    exit_code.get()
}

/// The folders a start uses. `--config-dir` names the settings folder as
/// `<DIR>/focusforge`; without it the default location's pointer is followed.
fn resolve_start(args: &Args) -> focusforge_gui::storage_start::StartFolders {
    let explicit = args.config_dir.as_ref().map(|dir| dir.join("focusforge"));
    let default = focusforge_gui::input_config::default_config_dir();
    focusforge_gui::storage_start::start_folders(&focusforge_gui::storage_start::StartInputs {
        explicit_config: explicit.as_deref(),
        default_config: default.as_deref(),
        data_dir: focusforge_diagnostics::data_dir_from_env().as_deref(),
        data_dir_pinned: std::env::var_os("FOCUSFORGE_DATA_DIR").is_some(),
        read_back: focusforge_gui::storage_start::read_file,
    })
}

/// Loads the input table, prints every refusal once on stderr, writes the
/// defaults on first run, and installs it on `controller` and `app`. A
/// refused or unwritable config file is never a reason the window fails to
/// open.
fn install_input_table(
    controller: &std::sync::Arc<std::sync::Mutex<focusforge_gui::AppController>>,
    app: &AppWindow,
    args: &Args,
    config_dir: Option<PathBuf>,
) {
    use focusforge_gui::input_config;

    let Some(config_dir) = config_dir else {
        tracing::warn!(
            "could not resolve a config directory -- starting on the input map defaults"
        );
        return;
    };

    let mut loaded = input_config::load(&config_dir);
    for problem in &loaded.problems {
        tracing::warn!("{problem}");
    }
    if matches!(loaded.provenance, input_config::Provenance::Defaults)
        && loaded.problems.is_empty()
        && let Err(e) = input_config::write_defaults(&config_dir)
    {
        tracing::warn!("{e}");
        loaded.problems.push(e);
    }

    let mut controller = controller.lock().unwrap();
    controller.install_input_table(loaded.table);
    controller.install_input_source(&loaded.provenance, &loaded.problems);
    focusforge_gui::bridge::push_input_map_view(app, &controller);

    if let Some(section) = &args.settings_section {
        controller.open_settings();
        app.global::<Shell>().set_settings_open(true);
        let parsed = focusforge_gui::SettingsSection::from_slug(section)
            .expect("`--settings-section` was validated against the section list in `run`");
        controller.select_settings_section(parsed);
        app.global::<Shell>()
            .set_settings_section(parsed.slug().into());
    }
}

fn apply_appearance_preview(
    app: &AppWindow,
    controller: &mut AppController,
    preview: Option<AppearancePreview>,
) {
    let (presentation, menu_open, menu_focused, menu_disabled) = match preview {
        Some(AppearancePreview::Focus) => ("list", false, true, false),
        Some(AppearancePreview::Open) => ("image-list", true, false, false),
        Some(AppearancePreview::Disabled) => ("image-list", false, false, true),
        Some(AppearancePreview::SaveError | AppearancePreview::Default) | None => {
            ("image-list", false, false, false)
        }
    };
    let save_error = matches!(preview, Some(AppearancePreview::SaveError)).then(|| {
        let error = focusforge_gui::settings::WriteError::Write {
            path: focusforge_gui::settings::FILE_NAME.into(),
            source: std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "Permission denied (os error 13)",
            ),
        };
        focusforge_gui::texts::render(app, &error.text())
    });
    app.global::<Shell>()
        .set_appearance_presentation(presentation.into());
    if menu_open {
        controller.toggle_appearance_menu();
    }
    app.global::<Shell>().set_appearance_menu_open(menu_open);
    app.global::<Shell>()
        .set_appearance_menu_focused(menu_focused);
    app.global::<Shell>()
        .set_appearance_menu_disabled(menu_disabled);
    app.global::<Shell>()
        .set_appearance_save_error(save_error.unwrap_or_default().into());
}

#[cfg(feature = "theme-sheet")]
fn run_sheet(args: &Args, inspection: &Inspection) -> i32 {
    let sheet = ThemeSheet::new().expect("failed to instantiate ThemeSheet");
    fill_stage_sheet(&sheet);
    fill_gap_sheet(&sheet);
    match focusforge_gui::sheet_specimens::preview_specimens() {
        Ok(specimens) => {
            sheet.set_preview_specimens(slint::ModelRc::new(slint::VecModel::from(specimens)));
        }
        Err(e) => eprintln!("brush preview specimens: {e}"),
    }
    run_window(sheet, args, None, None, None, inspection)
}

#[cfg(not(feature = "theme-sheet"))]
fn run_sheet(_args: &Args, _inspection: &Inspection) -> i32 {
    unreachable!("`--theme-sheet` is refused before a window is created")
}

/// The gap colours of the sheet's gap samples: the palette the live run view
/// draws, for 2, 5 and 12 gaps, and the grey of a row with no source.
#[cfg(feature = "theme-sheet")]
fn fill_gap_sheet(sheet: &ThemeSheet) {
    use focusforge_gui::live_stack::gap_color;
    use focusforge_gui::theme_sheet::GapSamples;
    let color = |[r, g, b]: [u8; 3]| slint::Color::from_rgb_u8(r, g, b);
    let palette = |gaps: usize| {
        slint::ModelRc::new(slint::VecModel::from_iter(
            (0..gaps).map(|gap| color(gap_color(gap, gaps))),
        ))
    };
    let samples = sheet.global::<GapSamples>();
    samples.set_of_2(palette(2));
    samples.set_of_5(palette(5));
    samples.set_of_12(palette(12));
    samples.set_no_source(color(focusforge_gui::job::source_color(
        focusforge_gui::job::NO_SOURCE,
        0,
    )));
}

/// Samples for the sheet's stage view: a 5 x 4 tile grid over a synthetic
/// picture, the first eight tiles fused, the next two the front.
#[cfg(feature = "theme-sheet")]
fn fill_stage_sheet(sheet: &ThemeSheet) {
    use focusforge_gui::theme_sheet::{StageTile, Theme};
    const COLS: usize = 5;
    const ROWS: usize = 4;
    const TILE: (usize, usize) = (40, 35);
    const FUSED: usize = 5;
    const FRONT: usize = 7;
    let ramp = {
        let theme = sheet.global::<Theme>();
        bridge::heat_ramp([
            theme.get_surface_canvas(),
            theme.get_accent_subtle(),
            theme.get_accent_pressed(),
            theme.get_accent_default(),
            theme.get_text_primary(),
        ])
    };
    let (w, h) = (COLS * TILE.0, ROWS * TILE.1);
    let heat_at = |x: usize, y: usize| {
        let ripple = (x as f32 * 0.17).sin() * (y as f32 * 0.23).cos();
        (128.0 + 127.0 * ripple).clamp(0.0, 255.0) as u8
    };
    let picture = |x: usize, y: usize| {
        let stripe = if (x / 6 + y / 6).is_multiple_of(2) {
            14
        } else {
            0
        };
        [
            (60 + 120 * x / w + stripe) as u8,
            (90 + 80 * y / h + stripe) as u8,
            (150 - 70 * x / w + stripe) as u8,
        ]
    };
    // `keep` says per tile whether it is opaque; `heated` whether it shows
    // its heat instead of the picture.
    let build = |keep: &dyn Fn(usize) -> bool, heated: &dyn Fn(usize) -> bool| {
        let mut pixels = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(w as u32, h as u32);
        for (i, px) in pixels.make_mut_slice().iter_mut().enumerate() {
            let (x, y) = (i % w, i / w);
            let tile = (y / TILE.1) * COLS + x / TILE.0;
            let [r, g, b] = if heated(tile) {
                ramp.colour(heat_at(x, y))
            } else {
                picture(x, y)
            };
            let a = if keep(tile) { 255 } else { 0 };
            *px = slint::Rgba8Pixel { r, g, b, a };
        }
        slint::Image::from_rgba8(pixels)
    };
    let tiles: Vec<StageTile> = (FUSED..COLS * ROWS)
        .map(|i| StageTile {
            x: (i % COLS) as f32 * 80.0,
            y: (i / COLS) as f32 * 70.0,
            width: 80.0,
            height: 70.0,
            front: i < FRONT,
        })
        .collect();
    sheet.set_stage_fusing(build(&|t| t < FRONT, &|t| t >= FUSED));
    sheet.set_stage_fusing_bare(build(&|t| t < FUSED, &|_| false));
    sheet.set_stage_complete(build(&|_| true, &|_| false));
    sheet.set_stage_tiles(slint::ModelRc::new(slint::VecModel::from(tiles)));
    let chip = |c| {
        let [r, g, b] = job::checkpoint_color(c, 61);
        slint::Color::from_rgb_u8(r, g, b)
    };
    sheet.set_checkpoint_c0(chip(0));
    sheet.set_checkpoint_c1(chip(1));
    sheet.set_checkpoint_c2(chip(2));
    sheet.set_checkpoint_c3(chip(3));
}

/// Sets the diagnostics directories, starts a scan for them on a background
/// thread, and pushes the panel's first view -- which carries no rows yet,
/// since nothing on this path reads either directory itself.
fn install_diagnostics(
    controller: &std::sync::Arc<std::sync::Mutex<focusforge_gui::AppController>>,
    app: &AppWindow,
    start: &focusforge_gui::storage_start::StartFolders,
) {
    controller.lock().unwrap().set_diagnostics_folders(
        focusforge_diagnostics::data_dir_from_env(),
        start.diagnostics.log_dir.clone(),
        start.diagnostics.crash_dir.clone(),
    );
    let _ = controller.lock().unwrap().start_manifest_scan();
    focusforge_gui::bridge::push_diagnostics_view(app, controller);
}

/// Loads the `Recent` list, the export choice, the performance settings and
/// the pinned functions from the same config directory `install_input_table`
/// resolves and installs them on `controller`. A directory that fails to
/// resolve leaves the list empty and the performance settings at their
/// defaults (GPU processing on) for the session, never a reason the window
/// fails to open.
fn install_recent(
    controller: &std::sync::Arc<std::sync::Mutex<focusforge_gui::AppController>>,
    app: &AppWindow,
    config_dir: Option<PathBuf>,
) {
    let Some(config_dir) = config_dir else {
        let mut controller = controller.lock().unwrap();
        controller.install_performance(
            focusforge_gui::performance_settings::PerformanceSettings::default(),
        );
        controller.install_updates(focusforge_gui::update_settings::UpdateSettings::default());
        controller.install_editor(focusforge_gui::editor_settings::EditorSettings::default());
        return;
    };
    let entries = focusforge_gui::recent::load(&config_dir);
    let choice = focusforge_gui::export_settings::load(&config_dir);
    let performance = focusforge_gui::performance_settings::load(&config_dir);
    let appearance = focusforge_gui::appearance_settings::load(&config_dir);
    let updates = focusforge_gui::update_settings::load(&config_dir);
    let editor = focusforge_gui::editor_settings::load(&config_dir);
    let pinned = focusforge_gui::function_bar_settings::load(&config_dir);
    let mut controller = controller.lock().unwrap();
    controller.install_export_choice(choice);
    controller.install_performance(performance);
    controller.install_appearance(appearance);
    controller.install_updates(updates);
    controller.install_editor(editor);
    controller.set_pinned_functions(&pinned);
    app.global::<Shell>()
        .set_appearance_presentation(controller.source_presentation().slug().into());
    app.global::<Shell>()
        .set_appearance_reduce_motion(controller.reduce_motion());
    app.global::<Shell>()
        .set_trackpad_gestures(controller.trackpad_gestures());
    app.global::<Theme>()
        .set_reduce_motion(controller.reduce_motion());
    controller.install_recent(entries, config_dir);
}

/// Installs the release source behind Check now and starts the
/// once-per-start update check from the installed `[updates]` settings: the
/// preview release when `--update-notice-preview` names a version, else the
/// latest GitHub release.
fn start_update_check(
    controller: &std::sync::Arc<std::sync::Mutex<focusforge_gui::AppController>>,
    args: &Args,
) {
    let preview = args.update_notice_preview.clone();
    let factory: focusforge_gui::ReleaseSourceFactory =
        std::sync::Arc::new(move || match preview.clone() {
            Some(version) => {
                Box::new(move || Ok(focusforge_gui::update_settings::preview_release(&version)))
                    as focusforge_gui::ReleaseFetch
            }
            None => {
                let source = focusforge_gui::job::HttpReleaseSource::new();
                Box::new(move || source.fetch())
            }
        });
    let mut controller = controller.lock().unwrap();
    let settings = controller.update_settings().clone();
    controller.set_release_source(factory.clone());
    // The thread reports through the sink and needs no join.
    drop(controller.start_update_check(&settings, factory()));
}

/// Parses a whole number of at least 1; `None` for anything else, including
/// a negative or non-numeric value.
fn parse_positive(spec: &str) -> Option<u64> {
    spec.parse::<u64>().ok().filter(|&n| n > 0)
}

/// Reads one slow-down option: logs the expected form and returns `None`
/// for a value that does not parse, leaving that option off.
fn slow_down_value(name: &str, spec: Option<&String>) -> Option<u64> {
    let spec = spec?;
    let parsed = parse_positive(spec);
    if parsed.is_none() {
        tracing::warn!("{name} expects a whole number of at least 1, got {spec:?}");
    }
    parsed
}

/// Installs `--slow-run`, `--slow-run-seconds` and `--slow-open` on the
/// controller.
fn install_slow_down(
    controller: &std::sync::Arc<std::sync::Mutex<focusforge_gui::AppController>>,
    args: &Args,
) {
    const DEFAULT_SLOW_RUN_SECONDS: u64 = 150;
    let run = slow_down_value("--slow-run", args.slow_run.as_ref());
    let seconds = slow_down_value("--slow-run-seconds", args.slow_run_seconds.as_ref());
    let hold = slow_down_value("--slow-open", args.slow_open.as_ref());
    let mut controller = controller.lock().unwrap();
    if let Some(run) = run {
        let floor = Duration::from_secs(seconds.unwrap_or(DEFAULT_SLOW_RUN_SECONDS));
        controller.set_slow_run(run as usize, floor);
    }
    if let Some(hold) = hold {
        controller.set_open_hold(Duration::from_secs(hold));
    }
}

/// `proposed`, or its file name inside the save folder when one is set.
fn save_destination(proposed: &Path) -> PathBuf {
    picker::in_save_folder(proposed).unwrap_or_else(|| proposed.to_path_buf())
}

/// Hands `--save-folder` to the pickers. A folder that is missing, not a
/// folder or not writable is an error naming the folder and the cause.
fn install_save_folder(args: &Args) -> Result<(), String> {
    let Some(spec) = &args.save_folder else {
        return Ok(());
    };
    let dir = std::fs::canonicalize(spec)
        .and_then(|dir| {
            if !dir.is_dir() {
                return Err(std::io::Error::other("not a folder"));
            }
            let probe = dir.join(".focusforge-write-probe");
            std::fs::File::create_new(&probe)?;
            std::fs::remove_file(&probe)?;
            Ok(dir)
        })
        .map_err(|cause| {
            format!(
                "--save-folder expects an existing folder you can write to, got \"{spec}\": {cause}"
            )
        })?;
    picker::set_save_folder(dir);
    Ok(())
}

/// A windowed Windows process starts without a console, so clap's help,
/// version and error text would go nowhere. Attaching the starting terminal's
/// console first lets it print there. Without a parent console (Explorer, the
/// Start menu) the call fails and nothing opens. Attaching resets all three
/// standard handles to the console, so a handle the parent redirected to a
/// file or pipe (`--help > help.txt`) is put back afterwards.
#[cfg(windows)]
#[allow(unsafe_code)]
fn attach_parent_console() {
    use windows_sys::Win32::Storage::FileSystem::{FILE_TYPE_DISK, FILE_TYPE_PIPE, GetFileType};
    use windows_sys::Win32::System::Console::{
        ATTACH_PARENT_PROCESS, AttachConsole, GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE,
        STD_OUTPUT_HANDLE, SetStdHandle,
    };
    let streams = [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE];
    // SAFETY: no call takes a pointer; `GetFileType` answers an unknown type
    // for a null or stale handle, which is then left alone.
    unsafe {
        let redirected = streams.map(|stream| {
            Some(GetStdHandle(stream))
                .filter(|&handle| matches!(GetFileType(handle), FILE_TYPE_DISK | FILE_TYPE_PIPE))
        });
        if AttachConsole(ATTACH_PARENT_PROCESS) != 0 {
            for (stream, handle) in streams.into_iter().zip(redirected) {
                if let Some(handle) = handle {
                    SetStdHandle(stream, handle);
                }
            }
        }
    }
}

#[cfg(not(windows))]
fn attach_parent_console() {}

/// Class of the window winit creates on the event-loop thread to receive what
/// other threads post to the loop. It is visible, has no owner and no
/// caption, so a tool that closes "the process's main window" can pick it.
#[cfg(windows)]
const EVENT_TARGET_CLASS: &str = "Winit Thread Event Target";

/// The main window's slot, filled once it exists.
type MainWindowSlot = Rc<RefCell<Option<slint::Weak<AppWindow>>>>;

#[cfg(windows)]
thread_local! {
    /// The event target's window procedure before `event_target_proc` took over.
    static EVENT_TARGET_PROC: Cell<isize> = const { Cell::new(0) };
    static CLOSE_TARGET: RefCell<Option<MainWindowSlot>> = const { RefCell::new(None) };
}

/// Sends the main window the close request a native close produces, from the
/// event loop, so the close guards run exactly as for Alt+F4. Before the main
/// window exists the request is dropped.
#[cfg(windows)]
fn forward_close_to_main_window() {
    let Some(app) = CLOSE_TARGET
        .with_borrow(Clone::clone)
        .and_then(|slot| slot.borrow().clone())
    else {
        return;
    };
    slint::Timer::single_shot(Duration::ZERO, move || {
        if let Some(app) = app.upgrade() {
            app.window()
                .dispatch_event(slint::platform::WindowEvent::CloseRequested);
        }
    });
}

/// Window procedure of the event target: a close request is forwarded to the
/// main window and never reaches `DefWindowProcW`, which would destroy the
/// window and drop every later wake-up of the event loop, the quit that ends
/// it included. Everything else goes to winit's own procedure.
#[cfg(windows)]
#[allow(unsafe_code)]
unsafe extern "system" fn event_target_proc(
    hwnd: windows_sys::Win32::Foundation::HWND,
    msg: u32,
    wparam: windows_sys::Win32::Foundation::WPARAM,
    lparam: windows_sys::Win32::Foundation::LPARAM,
) -> windows_sys::Win32::Foundation::LRESULT {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CallWindowProcW, SC_CLOSE, WM_CLOSE, WM_SYSCOMMAND, WNDPROC,
    };
    if msg == WM_CLOSE || (msg == WM_SYSCOMMAND && (wparam as u32 & 0xFFF0) == SC_CLOSE) {
        forward_close_to_main_window();
        return 0;
    }
    let previous = EVENT_TARGET_PROC.get();
    // SAFETY: `previous` is the procedure `SetWindowLongPtrW` returned for
    // this window, never null once this procedure is installed; the message
    // goes through unchanged.
    unsafe {
        CallWindowProcW(
            std::mem::transmute::<isize, WNDPROC>(previous),
            hwnd,
            msg,
            wparam,
            lparam,
        )
    }
}

/// `EnumThreadWindows` callback: stores the event target's handle through
/// `lparam` and stops.
#[cfg(windows)]
#[allow(unsafe_code)]
unsafe extern "system" fn find_event_target(
    hwnd: windows_sys::Win32::Foundation::HWND,
    lparam: windows_sys::Win32::Foundation::LPARAM,
) -> windows_sys::core::BOOL {
    use windows_sys::Win32::UI::WindowsAndMessaging::GetClassNameW;
    let mut class = [0u16; 64];
    // SAFETY: the buffer is as long as the length passed.
    let len = unsafe { GetClassNameW(hwnd, class.as_mut_ptr(), class.len() as i32) };
    if String::from_utf16_lossy(&class[..len.max(0) as usize]) != EVENT_TARGET_CLASS {
        return 1;
    }
    // SAFETY: `lparam` is the `HWND` slot `forward_event_target_close` lends
    // for the duration of the enumeration.
    unsafe { *(lparam as *mut windows_sys::Win32::Foundation::HWND) = hwnd };
    0
}

/// A `WM_CLOSE` or `SC_CLOSE` sent to winit's event target window, by
/// `taskkill` without `/F` or by a tool that closes the process's first
/// visible window, becomes a close request on the main window held in
/// `app_handle`. Call on the event-loop thread once the backend is selected.
#[cfg(windows)]
#[allow(unsafe_code)]
fn forward_event_target_close(app_handle: MainWindowSlot) {
    use windows_sys::Win32::Foundation::{HWND, LPARAM};
    use windows_sys::Win32::System::Threading::GetCurrentThreadId;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumThreadWindows, GWLP_WNDPROC, SetWindowLongPtrW,
    };
    CLOSE_TARGET.with_borrow_mut(|target| *target = Some(app_handle));
    let mut found: HWND = std::ptr::null_mut();
    // SAFETY: the callback writes only through `lparam`, which points at
    // `found` for the duration of the call.
    unsafe {
        EnumThreadWindows(
            GetCurrentThreadId(),
            Some(find_event_target),
            &mut found as *mut HWND as LPARAM,
        )
    };
    if found.is_null() {
        tracing::warn!("no `{EVENT_TARGET_CLASS}` window on the event-loop thread");
        return;
    }
    // SAFETY: the window belongs to this thread, and `event_target_proc` has
    // the window procedure signature.
    let previous =
        unsafe { SetWindowLongPtrW(found, GWLP_WNDPROC, event_target_proc as *const () as isize) };
    if previous == 0 {
        tracing::warn!("cannot subclass the `{EVENT_TARGET_CLASS}` window");
        return;
    }
    EVENT_TARGET_PROC.set(previous);
}

#[cfg(not(windows))]
fn forward_event_target_close(_app_handle: MainWindowSlot) {}

/// Lets Slint accept the software adapter `manual_wgpu_configuration` may
/// choose; a value the user set is kept.
#[allow(unsafe_code)]
fn allow_software_adapter() {
    if std::env::var_os("SLINT_WGPU_CPU").is_none() {
        // SAFETY: called first in `main`, before any other thread exists.
        unsafe { std::env::set_var("SLINT_WGPU_CPU", "1") };
    }
}

fn main() -> ExitCode {
    // Before any thread or child process exists, so none inherits the tokens
    // and none reads the environment while it changes.
    let launch_tokens = take_launch_tokens();
    allow_software_adapter();
    focusforge_gui::performance_settings::limit_allocator_retention();
    // Ahead of every parser: a re-spawned monitor process carries no
    // arguments of its own and never opens a window.
    if let Some(code) = focusforge_diagnostics::run_monitor() {
        return ExitCode::from(code as u8);
    }
    let args = Args::try_parse().unwrap_or_else(|error| {
        attach_parent_console();
        error.exit()
    });
    let start = resolve_start(&args);
    // Held across `run`, so what it buffers is flushed as it drops here.
    let _diagnostics = focusforge_diagnostics::init(&focusforge_diagnostics::Options {
        log_dir: start.diagnostics.log_dir.clone(),
        crash_dir: start.diagnostics.crash_dir.clone(),
        verbosity: 0,
    });
    // The earliest point a forced crash is observable: `init` is what
    // installs the hook that reports it.
    focusforge_diagnostics::force_crash("startup");

    let result = run(&args, launch_tokens, &start);
    focusforge_gui::bridge::finish_input_trace();
    result
}

/// Everything the arguments ask for, from the first refusal through the
/// event loop. Every ending is a returned code rather than a process exit,
/// which runs no destructor: the diagnostics value `main` holds has to drop
/// for what it buffers to reach disk. Exit codes: 0 for a window closed
/// normally, 1 for a failure while opening one, 2 for a refused argument, 3
/// for a session ended because the graphics device was lost.
fn run(
    args: &Args,
    launch_tokens: LaunchTokens,
    start: &focusforge_gui::storage_start::StartFolders,
) -> ExitCode {
    #[cfg(not(feature = "theme-sheet"))]
    if args.theme_sheet {
        tracing::error!(
            "--theme-sheet needs a build with the theme-sheet feature \
             (cargo build -p focusforge-gui --features theme-sheet)"
        );
        return ExitCode::from(2);
    }
    if let Some(section) = &args.settings_section
        && focusforge_gui::SettingsSection::from_slug(section).is_none()
    {
        let accepted = focusforge_gui::SettingsSection::ALL
            .map(|s| format!("{:?}", s.slug()))
            .join(" or ");
        tracing::error!("--settings-section accepts {accepted}, got {section:?}");
        return ExitCode::from(2);
    }
    if args.appearance_preview.is_some()
        && args.settings_section.as_deref()
            != Some(focusforge_gui::SettingsSection::Appearance.slug())
    {
        tracing::error!("--appearance-preview requires --settings-section appearance");
        return ExitCode::from(2);
    }
    if let Some(tab) = &args.dock_tab
        && tab != "images"
        && tab != "settings"
    {
        tracing::error!("--dock-tab accepts only \"images\" or \"settings\", got {tab:?}");
        return ExitCode::from(2);
    }
    if let Some(state) = &args.toolbar_state
        && !TOOLBAR_STATES.contains(&state.as_str())
    {
        tracing::error!("--toolbar-state accepts one of {TOOLBAR_STATES:?}, got {state:?}");
        return ExitCode::from(2);
    }
    if let Err(refusal) = install_save_folder(args) {
        tracing::error!("{refusal}");
        return ExitCode::from(2);
    }
    let fuse_launch = match fuse_launch(args) {
        Ok(launch) => launch,
        Err(refusal) => {
            tracing::error!("{refusal}");
            return ExitCode::from(2);
        }
    };

    // Built before `select_backend`: the drop route (`bridge::DropHandler`)
    // installs on the `BackendSelector` chain before any window exists, and
    // needs the same renderer cell every other open path feeds.
    let mut controller_state =
        AppController::with_capture_config_dir(focusforge_gui::storage_start::rig_folder(
            args.capture_config_dir.as_deref(),
            focusforge_diagnostics::config_dir_from_variable().as_deref(),
            start.settings_dir.as_deref(),
        ));
    controller_state.set_default_settings_folder(start.default_dir.clone());
    controller_state.install_working_folder(start.settings_dir.as_deref());
    controller_state.publish_start_outcomes(&start.outcomes);
    controller_state.run_pending_clear();
    let removed = controller_state.remove_orphaned_stores();
    if removed > 0 {
        tracing::info!(
            removed,
            "removed developed-frame stores left by ended processes"
        );
    }
    controller_state.set_analytics_background(true);
    #[cfg(feature = "capture-simulator")]
    if let Some(scenario) = &args.simulated_devices
        && let Some(lister) = focusforge_gui::rig::simulated_devices(scenario)
    {
        controller_state.set_device_lister(lister);
    }
    let controller = Arc::new(Mutex::new(controller_state));
    let canvas: Rc<RefCell<Canvas>> = Rc::new(RefCell::new(Canvas::default()));
    let app_handle: Rc<RefCell<Option<slint::Weak<AppWindow>>>> = Rc::new(RefCell::new(None));
    // Shared with `bridge::install`'s own failure toast, so a blocked drop
    // and a blocked add never close each other's auto-dismiss timer early.
    let toast_timer: Rc<RefCell<Option<slint::Timer>>> = Rc::new(RefCell::new(None));
    let drop_unavailable = match select_backend(
        controller.clone(),
        canvas.clone(),
        app_handle.clone(),
        toast_timer.clone(),
        launch_tokens,
    ) {
        Ok(unavailable) => unavailable,
        Err(code) => return code,
    };
    forward_event_target_close(app_handle.clone());

    let inspection = Inspection::default();
    let code = if args.theme_sheet {
        run_sheet(args, &inspection)
    } else {
        let saved_language = start
            .settings_dir
            .as_deref()
            .map(focusforge_gui::appearance_settings::load_language)
            .unwrap_or_default();
        let app = AppWindow::new().expect("failed to instantiate AppWindow");
        let running_language =
            focusforge_gui::window_language::start(args.language.as_deref(), saved_language);
        *app_handle.borrow_mut() = Some(app.as_weak());
        app.global::<Shell>().set_drop_unavailable(drop_unavailable);
        let focusforge_gui::bridge::Installed {
            controller,
            job_timer,
            toast_timer,
            preview_timer,
        } = bridge::install(&app, controller, canvas.clone(), toast_timer);
        let _ = &job_timer;
        let _ = &toast_timer;
        let _ = &preview_timer;

        {
            let mut controller = controller.lock().unwrap();
            controller.install_language(saved_language);
            controller.install_window_language(running_language, sys_locale::get_locale());
            bridge::push_language_row(&app, &controller);
        }
        install_input_table(&controller, &app, args, start.settings_dir.clone());
        apply_appearance_preview(
            &app,
            &mut controller.lock().unwrap(),
            args.appearance_preview,
        );
        install_recent(&controller, &app, start.settings_dir.clone());
        install_diagnostics(&controller, &app, start);
        bridge::install_crash_notice(&controller, &app, &toast_timer);
        match &args.about_preview {
            // The check reports through the sink and needs no join.
            Some(state) => drop(controller.lock().unwrap().set_about_preview(state)),
            None => start_update_check(&controller, args),
        }
        install_slow_down(&controller, args);
        bridge::push_performance_view(&app, &controller);
        bridge::push_storage_view(&app, &controller);
        bridge::push_about_view(&app);
        bridge::push_update_controls_view(&app, &controller);

        if let Some(state) = &args.toolbar_state {
            let mut controller = controller.lock().unwrap();
            controller.set_toolbar_preview(state.as_str());
            bridge::push_job(&app, &controller.job_view());
        }
        if let Some(stage) = &args.export_dialog_preview {
            apply_export_dialog_preview(&app, stage.as_str());
        }

        // Each load runs on its own worker thread; a refusal reaches the
        // window's own refusal dialog. Only the first load starts here -- the
        // load timer starts each queued `--open` path in turn once the one
        // before it settles, and repaints once the last one has.
        let open_wait_timer: Rc<RefCell<Option<slint::Timer>>> = Rc::new(RefCell::new(None));
        if let Some((first, queued)) = startup_loads(args) {
            controller.lock().unwrap().open_paths(&first);
            bridge::start_load_timer(
                app.as_weak(),
                controller.clone(),
                canvas.clone(),
                &open_wait_timer,
                queued,
            );
        }

        let analytics_timer = Rc::new(slint::Timer::default());
        if args.analytics {
            if let Some(ms) = args.analytics_hold_ms {
                controller
                    .lock()
                    .unwrap()
                    .set_analytics_hold(Duration::from_millis(ms));
            }
            if let Some(size) = args.analytics_tile_size {
                controller.lock().unwrap().set_analytics_tile_size(size);
            }
            if let Some(ms) = args.analytics_tile_pause_ms {
                controller
                    .lock()
                    .unwrap()
                    .set_analytics_tile_pause(Duration::from_millis(ms));
            }
            let controller = controller.clone();
            let timer = analytics_timer.clone();
            let tabs = args.open.len() + usize::from(!args.paths.is_empty());
            analytics_timer.start(
                slint::TimerMode::Repeated,
                Duration::from_millis(50),
                move || {
                    let mut controller = controller.lock().unwrap();
                    // Every `--open` has produced a tab; a later load would
                    // switch tabs and close the overlay.
                    if controller.load_in_flight() || controller.project_tabs().len() < tabs {
                        return;
                    }
                    controller.toggle_analytics();
                    timer.stop();
                },
            );
        }

        let undock_timer = Rc::new(slint::Timer::default());
        if let Some(pane) = args.undock_pane {
            let app_weak = app.as_weak();
            let timer = undock_timer.clone();
            let dock_after = args.dock_after;
            let reopen_after = args.reopen_after;
            let close_main_after = args.close_main_after;
            let exit_after = args.exit_after;
            let inspection = inspection.clone();
            undock_timer.start(
                slint::TimerMode::Repeated,
                Duration::from_millis(50),
                move || {
                    let Some(app) = app_weak.upgrade() else {
                        return;
                    };
                    if app.global::<Shell>().get_project_loaded() {
                        timer.stop();
                        if let Some(ms) = exit_after {
                            inspection.watchdog.set_interval(Duration::from_millis(ms));
                        }
                        match pane {
                            UndockPane::Frame => {
                                app.global::<Shell>().invoke_frame_undock_requested()
                            }
                            UndockPane::Composite => {
                                app.global::<Shell>().invoke_composite_undock_requested()
                            }
                        }
                        if let Some(ms) = dock_after {
                            let app_weak = app.as_weak();
                            let settled = inspection.settled.clone();
                            slint::Timer::single_shot(Duration::from_millis(ms), move || {
                                bridge::dock_comparison_for_inspection();
                                let Some(reopen_ms) = reopen_after else {
                                    settled.set(true);
                                    return;
                                };
                                let app_weak = app_weak.clone();
                                let settled = settled.clone();
                                slint::Timer::single_shot(
                                    Duration::from_millis(reopen_ms),
                                    move || {
                                        if let Some(app) = app_weak.upgrade() {
                                            match pane {
                                                UndockPane::Frame => app
                                                    .global::<Shell>()
                                                    .invoke_frame_undock_requested(),
                                                UndockPane::Composite => app
                                                    .global::<Shell>()
                                                    .invoke_composite_undock_requested(),
                                            }
                                        }
                                        settled.set(true);
                                    },
                                );
                            });
                        } else {
                            inspection.settled.set(true);
                        }
                        if let Some(ms) = close_main_after {
                            let app_weak = app.as_weak();
                            slint::Timer::single_shot(Duration::from_millis(ms), move || {
                                if let Some(app) = app_weak.upgrade() {
                                    app.global::<Shell>().invoke_window_close_requested();
                                }
                            });
                        }
                    }
                },
            );
        }

        if let Some(tab) = &args.dock_tab {
            let tab = if tab == "settings" {
                focusforge_gui::DockTab::Settings
            } else {
                focusforge_gui::DockTab::Images
            };
            controller.lock().unwrap().select_dock_tab(tab);
        }

        if args.images_sort_menu_open {
            controller.lock().unwrap().toggle_images_sort_menu();
        }

        if args.projects_overlay && args.fuse_tabs.is_empty() {
            controller.lock().unwrap().toggle_projects_overlay();
        }
        if args.live_stack {
            let mut controller = controller.lock().unwrap();
            controller.take_live_stack();
            for entry in &args.live_type {
                match entry.split_once('=') {
                    Some(("start", text)) => controller.live_edit_range(RangeField::Start, text),
                    Some(("end", text)) => controller.live_edit_range(RangeField::End, text),
                    Some(("step", text)) => controller.live_edit_range(RangeField::Step, text),
                    Some((id, text)) => controller.live_edit_timing(id, text),
                    None => tracing::warn!("--live-type expects FIELD=TEXT, got {entry:?}"),
                }
            }
            if let Some(name) = &args.rig_profile {
                if let Err(err) = controller.select_rig_profile(name) {
                    tracing::warn!("--rig-profile {name}: {err:?}");
                } else {
                    if args.rig_connect {
                        controller.connect_rig();
                    }
                    if args.rig_test {
                        controller.test_rig();
                    }
                    if args.rig_settings {
                        controller.open_rig_settings();
                    }
                    for entry in &args.rig_type {
                        match entry.split_once('=') {
                            Some((id, text)) => {
                                controller.edit_rig_settings(|e| {
                                    e.edit_field(focusforge_gui::rig::Column::Rail, id, text);
                                });
                            }
                            None => tracing::warn!("--rig-type expects ID=TEXT, got {entry:?}"),
                        }
                    }
                    if let Some(id) = &args.rig_search {
                        controller.press_rig_device_search(focusforge_gui::rig::Column::Rail, id);
                    }
                    if args.rig_delete {
                        controller.ask_rig_profile_delete();
                    }
                }
            }
            if args.rig_new_profile {
                controller.open_new_rig_profile();
                if let Some(name) = &args.rig_name {
                    controller.edit_rig_settings(|e| e.edit_name(name));
                }
            }
            if args.rig_menu {
                controller.toggle_rig_menu();
            }
            if args.jog_fine {
                controller.set_jog_fine(true);
            }
            if args.jog_mode_menu {
                controller.toggle_jog_mode_menu();
            }
        }
        bridge::arm_rig_poll(&app.as_weak(), &controller);
        if !args.jog_press.is_empty() {
            start_jog_press_timer(app.as_weak(), controller.clone(), args.jog_press.clone());
        }
        if args.calculator {
            let mut controller = controller.lock().unwrap();
            controller.toggle_calculator();
            if args.calculator_apply {
                controller.calculator_apply();
            }
        }

        let frame_remove_timer: Rc<RefCell<Option<slint::Timer>>> = Rc::new(RefCell::new(None));
        if let Some(index) = args.frame_remove_warning {
            start_frame_remove_timer(
                app.as_weak(),
                controller.clone(),
                &frame_remove_timer,
                index,
                &open_wait_timer,
            );
        }

        let export_gate = ExportGate::default();
        let fuse_tabs_timer: Rc<RefCell<Option<slint::Timer>>> = Rc::new(RefCell::new(None));
        if export_active_row_runs(args) {
            start_export_active_row_timer(
                app.as_weak(),
                controller.clone(),
                &export_gate.timer,
                &export_gate.fuse_presses_left,
            );
        }

        if !args.fuse_tabs.is_empty() {
            start_fuse_tabs_timer(
                app.as_weak(),
                controller.clone(),
                &fuse_tabs_timer,
                args.fuse_tabs.clone(),
                FuseTabsFollowUp {
                    save: args.save_active_project,
                    close: args.request_close,
                    quit: args.request_quit,
                    overlay: args.projects_overlay,
                    enter_editor: args.enter_editor,
                    cancel_quit_after: args.cancel_quit_after,
                },
                &open_wait_timer,
                &export_gate,
            );
        }
        let fuse_folder_timer: Rc<RefCell<Option<slint::Timer>>> = Rc::default();
        if let Some(launch) = fuse_launch {
            start_fuse_folder_timer(
                app.as_weak(),
                controller.clone(),
                &fuse_folder_timer,
                launch,
                &open_wait_timer,
                &export_gate,
            );
        }

        run_window(
            app,
            args,
            Some(controller),
            Some(canvas),
            app_handle.borrow().clone(),
            &inspection,
        )
    };

    ExitCode::from(code as u8)
}

#[cfg(test)]
mod tests {
    use super::*;
    use focusforge_core::registry;

    /// `count` of the mantis-64 frames copied into `<parent>/<name>`.
    fn mantis_folder(parent: &Path, name: &str, count: usize) -> PathBuf {
        let root = parent.join(name);
        std::fs::create_dir(&root).unwrap();
        for index in 0..count {
            let frame = format!("{index:02}.tif");
            std::fs::copy(
                Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../../fixtures/mantis-64/frames")
                    .join(&frame),
                root.join(frame),
            )
            .unwrap();
        }
        root
    }

    /// Advances the timers and the load worker's completion, which this
    /// backend has no event loop to deliver, until no load or run is pending
    /// and every timer in `slots` has stopped.
    fn pump_until_settled(
        app: &AppWindow,
        controller: &Arc<Mutex<AppController>>,
        slots: &[&Rc<RefCell<Option<slint::Timer>>>],
    ) {
        let started = std::time::Instant::now();
        loop {
            i_slint_backend_testing::mock_elapsed_time(job::POLL);
            if controller.lock().unwrap().settle_open().is_some() {
                bridge::push_projects(app, controller);
            }
            let idle = {
                let controller = controller.lock().unwrap();
                !controller.load_in_flight() && !controller.work_pending()
            };
            if idle
                && !slots
                    .iter()
                    .any(|slot| slot.borrow().as_ref().is_some_and(slint::Timer::running))
            {
                break;
            }
            assert!(
                started.elapsed() < Duration::from_secs(120),
                "runs never settled"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn version_flag_prints_the_binary_name_and_workspace_version() {
        let error = Args::try_parse_from(["focusforge-gui", "--version"])
            .err()
            .expect("--version is a recognised flag that stops parsing");

        assert_eq!(error.kind(), clap::error::ErrorKind::DisplayVersion);
        let text = error.render().to_string();
        assert!(text.starts_with("focusforge-gui "), "{text}");
        assert!(text.contains(env!("CARGO_PKG_VERSION")), "{text}");
    }

    #[test]
    fn update_notice_preview_flag_parses_and_stays_out_of_the_help() {
        use clap::CommandFactory;

        let args =
            Args::try_parse_from(["focusforge-gui", "--update-notice-preview", "999.0.0"]).unwrap();
        assert_eq!(args.update_notice_preview.as_deref(), Some("999.0.0"));
        let help = Args::command().render_long_help().to_string();
        assert!(!help.contains("update-notice-preview"), "{help}");
    }

    #[test]
    fn about_preview_flag_parses_and_stays_out_of_the_help() {
        use clap::CommandFactory;

        for state in [
            "idle",
            "checking",
            "up-to-date",
            "newer",
            "skipped",
            "failed",
            "save-error",
        ] {
            let args = Args::try_parse_from(["focusforge-gui", "--about-preview", state]).unwrap();
            assert_eq!(args.about_preview.as_deref(), Some(state));
        }
        let rejected = Args::try_parse_from(["focusforge-gui", "--about-preview", "bogus"])
            .err()
            .expect("an unknown state is refused at parse time");
        assert_eq!(rejected.kind(), clap::error::ErrorKind::InvalidValue);
        let help = Args::command().render_long_help().to_string();
        assert!(!help.contains("about-preview"), "{help}");
    }

    // tier: synthetic; layer: GUI controller
    #[test]
    fn language_flag_parses_and_stays_out_of_the_help() {
        use clap::CommandFactory;

        let args = Args::try_parse_from(["focusforge-gui", "--language", "fr"]).unwrap();
        assert_eq!(args.language.as_deref(), Some("fr"));
        let help = Args::command().render_long_help().to_string();
        assert!(!help.contains("--language"), "{help}");
    }

    #[test]
    fn newer_setup_keeps_a_queued_older_teardown_stale() {
        let generation = std::cell::Cell::new(0);
        let old_setup = begin_lifecycle(&generation);
        let new_setup = begin_lifecycle(&generation);

        assert_ne!(old_setup, new_setup);
        assert!(!teardown_is_current(&generation, old_setup));
        assert!(teardown_is_current(&generation, new_setup));
    }

    /// With two `--open` folders, the second tab does not exist until the
    /// load timer starts its load. A `--fuse-tabs` press for it must wait for
    /// that tab instead of landing on the first one, which ignores it.
    #[test]
    fn fuse_tabs_press_for_a_later_open_waits_for_that_tab() {
        focusforge_gui::window_language::init_test_window();
        // Declared before the window, whose callbacks keep the controller and
        // its mapped frames alive: a mapped file cannot be removed on Windows.
        let dir = tempfile::tempdir().unwrap();
        let app = AppWindow::new().unwrap();
        app.window().set_size(slint::PhysicalSize::new(1440, 900));
        let (first, second) = (
            mantis_folder(dir.path(), "first", 3),
            mantis_folder(dir.path(), "second", 3),
        );
        let mut state = AppController::new();
        state.set_scratch_root_for_test(dir.path().join("scratch"));
        let controller = Arc::new(Mutex::new(state));
        let canvas: Rc<RefCell<Canvas>> = Rc::new(RefCell::new(Canvas::default()));
        let _installed = bridge::install(
            &app,
            controller.clone(),
            canvas.clone(),
            Rc::new(RefCell::new(None)),
        );

        // As `main` starts them: the first load settled, the rest left to
        // the load timer, and the press timer created after it.
        let load = controller
            .lock()
            .unwrap()
            .open_paths(std::slice::from_ref(&first))
            .expect("the first load starts");
        load.join().unwrap();
        controller.lock().unwrap().settle_open().unwrap();
        let open_slot: Rc<RefCell<Option<slint::Timer>>> = Rc::new(RefCell::new(None));
        bridge::start_load_timer(
            app.as_weak(),
            controller.clone(),
            canvas,
            &open_slot,
            vec![second],
        );
        let press_slot: Rc<RefCell<Option<slint::Timer>>> = Rc::new(RefCell::new(None));
        start_fuse_tabs_timer(
            app.as_weak(),
            controller.clone(),
            &press_slot,
            vec![0, 1],
            FuseTabsFollowUp {
                save: false,
                close: false,
                quit: false,
                overlay: false,
                enter_editor: false,
                cancel_quit_after: None,
            },
            &open_slot,
            &ExportGate::default(),
        );

        pump_until_settled(&app, &controller, &[&open_slot, &press_slot]);

        let mut controller = controller.lock().unwrap();
        assert_eq!(controller.project_tabs().len(), 2);
        for tab in 0..2 {
            controller.select_project(tab);
            assert!(
                controller.pending_divergence().is_some(),
                "tab {tab} fused and parked at its own question"
            );
        }
    }

    /// With two `--open` folders, a frame-remove press must wait until the
    /// last one has loaded and then act on that tab, not on the first.
    #[test]
    fn frame_remove_press_waits_for_every_queued_open() {
        focusforge_gui::window_language::init_test_window();
        let app = AppWindow::new().unwrap();
        app.window().set_size(slint::PhysicalSize::new(1440, 900));
        let dir = tempfile::tempdir().unwrap();
        let first = mantis_folder(dir.path(), "first", 3);
        let second = mantis_folder(dir.path(), "second", 2);
        let mut state = AppController::new();
        state.set_scratch_root_for_test(dir.path().join("scratch"));
        let controller = Arc::new(Mutex::new(state));
        let canvas: Rc<RefCell<Canvas>> = Rc::new(RefCell::new(Canvas::default()));
        let _installed = bridge::install(
            &app,
            controller.clone(),
            canvas.clone(),
            Rc::new(RefCell::new(None)),
        );

        let load = controller
            .lock()
            .unwrap()
            .open_paths(std::slice::from_ref(&first))
            .expect("the first load starts");
        load.join().unwrap();
        controller.lock().unwrap().settle_open().unwrap();
        let open_slot: Rc<RefCell<Option<slint::Timer>>> = Rc::new(RefCell::new(None));
        bridge::start_load_timer(
            app.as_weak(),
            controller.clone(),
            canvas,
            &open_slot,
            vec![second],
        );
        let press_slot: Rc<RefCell<Option<slint::Timer>>> = Rc::new(RefCell::new(None));
        start_frame_remove_timer(
            app.as_weak(),
            controller.clone(),
            &press_slot,
            1,
            &open_slot,
        );

        pump_until_settled(&app, &controller, &[&open_slot, &press_slot]);

        let mut controller = controller.lock().unwrap();
        assert_eq!(controller.project_tabs().len(), 2);
        let frames = |controller: &mut AppController, tab: usize| {
            controller.select_project(tab);
            controller.images_panel().rows.len()
        };
        assert_eq!(
            frames(&mut controller, 1),
            1,
            "the last-opened tab lost frame 1"
        );
        assert_eq!(frames(&mut controller, 0), 3, "the first tab is untouched");
    }

    type TimerSlot = Rc<RefCell<Option<slint::Timer>>>;

    /// A window opening `folder` with the `--fuse` timer waiting on it, as
    /// `run` starts them; scratch files go under `root`. The caller keeps
    /// the last value alive for as long as the window.
    fn launch_fuse(
        root: &Path,
        folder: PathBuf,
        algorithm: &str,
        settings: &[(&str, &str)],
    ) -> (
        AppWindow,
        Arc<Mutex<AppController>>,
        TimerSlot,
        ExportGate,
        impl Sized + use<>,
    ) {
        let app = AppWindow::new().unwrap();
        app.window().set_size(slint::PhysicalSize::new(1440, 900));
        let mut state = AppController::new();
        state.set_scratch_root_for_test(root.join("scratch"));
        let controller = Arc::new(Mutex::new(state));
        let canvas: Rc<RefCell<Canvas>> = Rc::new(RefCell::new(Canvas::default()));
        let installed = bridge::install(
            &app,
            controller.clone(),
            canvas.clone(),
            Rc::new(RefCell::new(None)),
        );
        controller.lock().unwrap().open_paths(&[folder]);
        let open_slot = TimerSlot::default();
        bridge::start_load_timer(
            app.as_weak(),
            controller.clone(),
            canvas,
            &open_slot,
            Vec::new(),
        );
        let slot = TimerSlot::default();
        let gate = ExportGate::default();
        start_fuse_folder_timer(
            app.as_weak(),
            controller.clone(),
            &slot,
            LaunchSettings {
                algorithm: algorithm.to_string(),
                settings: settings
                    .iter()
                    .map(|(key, value)| (key.to_string(), value.to_string()))
                    .collect(),
            },
            &open_slot,
            &gate,
        );
        (app, controller, slot, gate, (installed, open_slot))
    }

    fn default_algorithm() -> &'static str {
        registry::default_stack().unwrap().id()
    }

    fn project_files(root: &Path) -> Vec<PathBuf> {
        let mut found = Vec::new();
        for entry in std::fs::read_dir(root).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                found.extend(project_files(&path));
            } else if path.extension().is_some_and(|ext| ext == "ffp") {
                found.push(path);
            }
        }
        found
    }

    #[test]
    fn fuse_flag_fuses_a_one_stack_folder_without_writing_a_project() {
        focusforge_gui::window_language::init_test_window();
        let dir = tempfile::tempdir().unwrap();
        let folder = mantis_folder(dir.path(), "stack", 3);
        let (app, controller, slot, gate, _alive) =
            launch_fuse(dir.path(), folder, default_algorithm(), &[]);
        assert!(
            gate.fuse_presses_left.get(),
            "an export waits for the press"
        );

        pump_until_settled(&app, &controller, &[&slot]);

        assert!(!gate.fuse_presses_left.get());
        let controller = controller.lock().unwrap();
        let tabs = controller.project_tabs();
        assert_eq!(tabs.len(), 1);
        assert!(tabs[0].unsaved);
        assert!(
            controller.pending_divergence().is_some(),
            "the run finished and parked at its Keep question"
        );
        let request = controller.job_request_for(0).unwrap();
        assert_eq!(request.fuse_id, default_algorithm());
        assert_eq!(project_files(dir.path()), Vec::<PathBuf>::new());
    }

    #[test]
    fn fuse_flag_applies_the_chosen_algorithm_and_settings() {
        use focusforge_core::params::{ParamKind, ParamValue};

        focusforge_gui::window_language::init_test_window();
        let dir = tempfile::tempdir().unwrap();
        let folder = mantis_folder(dir.path(), "stack", 3);
        let (algorithm, desc, text) = registry::stack_algorithms()
            .into_iter()
            .filter(|algorithm| algorithm.id() != default_algorithm())
            .find_map(|algorithm| {
                algorithm.params().iter().find_map(|desc| {
                    let text = match (&desc.kind, &desc.default) {
                        (ParamKind::Bool, ParamValue::Bool(on)) => (!on).to_string(),
                        (ParamKind::Int { min, .. }, ParamValue::Int(v)) if min != v => {
                            min.to_string()
                        }
                        (ParamKind::Float { min, .. }, ParamValue::Float(v)) if min != v => {
                            min.to_string()
                        }
                        _ => return None,
                    };
                    Some((algorithm, desc, text))
                })
            })
            .expect("a non-default algorithm has a parameter that can leave its default");
        let crop = focusforge_core::project::params_for(algorithm)
            .iter()
            .any(|d| d.id == "auto-crop" && d.default == ParamValue::Bool(true));
        let (app, controller, slot, _gate, _alive) = launch_fuse(
            dir.path(),
            folder,
            algorithm.id(),
            &[
                (desc.id.as_str(), text.as_str()),
                ("auto-crop", if crop { "false" } else { "true" }),
            ],
        );

        pump_until_settled(&app, &controller, &[&slot]);

        let request = controller.lock().unwrap().job_request_for(0).unwrap();
        assert_eq!(request.fuse_id, algorithm.id());
        assert_eq!(
            request.fuse_values.get(&desc.id),
            Some(&ParamValue::parse(desc, &text).unwrap())
        );
        assert_eq!(request.crop, !crop, "a project key reaches the project map");
    }

    #[test]
    fn fuse_flag_waits_for_the_grouping_answer() {
        use focusforge_gui::entry::OpenAs;

        focusforge_gui::window_language::init_test_window();
        for answer in [OpenAs::OneProject, OpenAs::NProjects] {
            let dir = tempfile::tempdir().unwrap();
            let both = dir.path().join("both");
            std::fs::create_dir(&both).unwrap();
            mantis_folder(&both, "first", 3);
            mantis_folder(&both, "second", 3);
            let (app, controller, slot, _gate, _alive) =
                launch_fuse(dir.path(), both, default_algorithm(), &[]);
            let started = std::time::Instant::now();
            while controller.lock().unwrap().pending_question().is_none() {
                i_slint_backend_testing::mock_elapsed_time(job::POLL);
                controller.lock().unwrap().settle_open();
                assert!(started.elapsed() < Duration::from_secs(120), "no question");
                std::thread::sleep(Duration::from_millis(5));
            }
            for _ in 0..5 {
                i_slint_backend_testing::mock_elapsed_time(job::POLL);
            }
            assert!(slot.borrow().as_ref().is_some_and(slint::Timer::running));
            assert!(controller.lock().unwrap().project_tabs().is_empty());
            assert!(!controller.lock().unwrap().work_pending());

            let load = controller.lock().unwrap().answer_question(answer);
            load.expect("the answer starts a load").join().unwrap();
            pump_until_settled(&app, &controller, &[&slot]);

            let mut controller = controller.lock().unwrap();
            let tabs = controller.project_tabs().len();
            let ran = |controller: &AppController| {
                controller.pending_divergence().is_some() || controller.checkpoint_count() > Some(0)
            };
            if answer == OpenAs::OneProject {
                assert_eq!(tabs, 1);
                assert!(ran(&controller), "the merged tab fused");
            } else {
                assert_eq!(tabs, 2);
                for tab in 0..tabs {
                    controller.select_project(tab);
                    assert!(!ran(&controller), "tab {tab} must not fuse");
                }
            }
        }
    }

    #[test]
    fn fuse_flag_on_an_empty_folder_refuses_and_starts_nothing() {
        focusforge_gui::window_language::init_test_window();
        let dir = tempfile::tempdir().unwrap();
        let empty = dir.path().join("empty");
        std::fs::create_dir(&empty).unwrap();
        let (app, controller, slot, gate, _alive) =
            launch_fuse(dir.path(), empty, default_algorithm(), &[]);

        pump_until_settled(&app, &controller, &[&slot]);

        assert!(!gate.fuse_presses_left.get());
        let controller = controller.lock().unwrap();
        assert!(controller.last_refusal().is_some());
        assert!(controller.project_tabs().is_empty());
        assert!(!controller.work_pending());
    }

    /// `Fuse stack` is disabled below two frames, so there is nothing to press.
    #[test]
    fn fuse_flag_presses_nothing_on_a_single_frame() {
        focusforge_gui::window_language::init_test_window();
        let dir = tempfile::tempdir().unwrap();
        let folder = mantis_folder(dir.path(), "one", 1);
        let (app, controller, slot, _gate, _alive) =
            launch_fuse(dir.path(), folder, default_algorithm(), &[]);

        pump_until_settled(&app, &controller, &[&slot]);

        let controller = controller.lock().unwrap();
        assert_eq!(controller.project_tabs().len(), 1);
        assert_eq!(controller.checkpoint_count(), Some(0));
        assert!(controller.pending_divergence().is_none());
        assert_eq!(controller.job_view(), AppController::new().job_view());
    }

    #[test]
    fn fuse_flag_parse_rules() {
        use clap::CommandFactory;
        use clap::error::ErrorKind;

        let kind = |args: &[&str]| parse(args).err().expect("refused").kind();
        for args in [["--algorithm", "x"], ["--set", "a=1"]] {
            assert_eq!(kind(&args), ErrorKind::MissingRequiredArgument, "{args:?}");
        }
        for args in [
            &["--fuse", "d", "a.tif"][..],
            &["--fuse", "d", "--open", "e"],
            &["--fuse", "d", "--fuse-tabs", "0"],
        ] {
            assert_eq!(kind(args), ErrorKind::ArgumentConflict, "{args:?}");
        }
        let args = parse(&["--fuse", "d", "--export-active-row"]).unwrap();
        assert_eq!(startup_loads(&args), Some((paths(&["d"]), Vec::new())));
        assert!(export_active_row_runs(&args));

        let help = Args::command().render_long_help().to_string();
        let entry = help
            .split_once("--fuse <FOLDER>")
            .expect("--fuse is listed with its value name")
            .1;
        let entry = entry.split("\n      --").next().unwrap();
        assert!(entry.contains("Saves no project file"), "{entry}");
    }

    fn parse(args: &[&str]) -> Result<Args, clap::Error> {
        Args::try_parse_from(std::iter::once("focusforge-gui").chain(args.iter().copied()))
    }

    fn paths(names: &[&str]) -> Vec<PathBuf> {
        names.iter().map(PathBuf::from).collect()
    }

    #[test]
    fn positional_paths_open_as_one_drop() {
        let args = parse(&["a.tif", "b.tif", "c.tif", "--exit-after", "5"]).unwrap();
        assert_eq!(args.paths, paths(&["a.tif", "b.tif", "c.tif"]));
        assert_eq!(
            startup_loads(&args),
            Some((paths(&["a.tif", "b.tif", "c.tif"]), Vec::new()))
        );
        let folder = parse(&["frames"]).unwrap();
        assert_eq!(
            startup_loads(&folder),
            Some((paths(&["frames"]), Vec::new()))
        );
    }

    #[test]
    fn positional_paths_load_before_the_open_queue() {
        let args = parse(&["a.tif", "b.tif", "--open", "x", "--open", "y"]).unwrap();
        assert_eq!(
            startup_loads(&args),
            Some((paths(&["a.tif", "b.tif"]), paths(&["x", "y"])))
        );
        // `--open` takes one value, so the second word is a positional.
        let args = parse(&["--open", "a", "b"]).unwrap();
        assert_eq!(args.open, paths(&["a"]));
        assert_eq!(args.paths, paths(&["b"]));
        assert!(parse(&["--frame-remove-warning", "1", "x.ffp"]).is_ok());
    }

    #[test]
    fn positional_paths_leave_open_alone_unchanged() {
        let args = parse(&["--open", "x", "--open", "y", "--open", "z"]).unwrap();
        assert!(args.paths.is_empty());
        assert_eq!(
            startup_loads(&args),
            Some((paths(&["x"]), paths(&["y", "z"])))
        );
        assert_eq!(startup_loads(&parse(&[]).unwrap()), None);
    }

    #[test]
    fn export_active_row_runs_for_every_way_of_opening_frames() {
        for opened in [
            &["a.tif", "b.tif"][..],
            &["frames"][..],
            &["--open", "frames"][..],
        ] {
            let mut argv = opened.to_vec();
            argv.push("--export-active-row");
            assert!(
                export_active_row_runs(&parse(&argv).unwrap()),
                "{argv:?} opens frames, so the export fires"
            );
        }
        assert!(
            !export_active_row_runs(&parse(&["--export-active-row"]).unwrap()),
            "nothing is opened, so there is nothing to export"
        );
        assert!(!export_active_row_runs(&parse(&["a.tif"]).unwrap()));
    }

    #[test]
    fn positional_paths_do_not_unlock_flags_that_need_open() {
        let error = parse(&["x.ffp", "--undock-pane", "frame"])
            .err()
            .expect("--undock-pane still requires --open");
        assert_eq!(
            error.kind(),
            clap::error::ErrorKind::MissingRequiredArgument
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_display_selection_prefers_x11_when_available() {
        assert_eq!(LinuxDisplayBackend::from_availability(false, false), None);
        assert_eq!(
            LinuxDisplayBackend::from_availability(true, false),
            Some(LinuxDisplayBackend::X11)
        );
        assert_eq!(
            LinuxDisplayBackend::from_availability(false, true),
            Some(LinuxDisplayBackend::Wayland)
        );
        assert_eq!(
            LinuxDisplayBackend::from_availability(true, true),
            Some(LinuxDisplayBackend::X11)
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn native_wayland_keeps_an_explicit_validation_choice() {
        let flags = wgpu::InstanceFlags::VALIDATION;
        assert!(
            !adjust_manual_wgpu_flags(flags, LinuxDisplayBackend::Wayland, false)
                .contains(wgpu::InstanceFlags::VALIDATION)
        );
        assert!(
            adjust_manual_wgpu_flags(flags, LinuxDisplayBackend::Wayland, true)
                .contains(wgpu::InstanceFlags::VALIDATION)
        );
        assert!(
            adjust_manual_wgpu_flags(flags, LinuxDisplayBackend::X11, false)
                .contains(wgpu::InstanceFlags::VALIDATION)
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn startup_token_comes_from_the_session_variable() {
        let value = |v: &str| (!v.is_empty()).then(|| v.to_string());
        let cases = [
            // (backend, DESKTOP_STARTUP_ID, XDG_ACTIVATION_TOKEN, token)
            (LinuxDisplayBackend::X11, "x", "w", Some("x")),
            (LinuxDisplayBackend::Wayland, "x", "w", Some("w")),
            (LinuxDisplayBackend::X11, "x", "", Some("x")),
            (LinuxDisplayBackend::Wayland, "", "w", Some("w")),
            (LinuxDisplayBackend::X11, "", "w", Some("w")),
            (LinuxDisplayBackend::Wayland, "x", "", Some("x")),
            (LinuxDisplayBackend::X11, "", "", None),
            (LinuxDisplayBackend::Wayland, "", "", None),
        ];
        for (backend, x11, wayland, expected) in cases {
            assert_eq!(
                startup_token(backend, value(x11), value(wayland)),
                expected.map(str::to_string),
                "{backend:?}, x11 {x11:?}, wayland {wayland:?}"
            );
        }
        // An empty variable reads as an unset one.
        assert_eq!(
            startup_token(
                LinuxDisplayBackend::X11,
                Some(String::new()),
                Some(String::new())
            ),
            None
        );
    }

    #[test]
    fn adapter_order_puts_gpu_types_before_cpu_and_keeps_order_within_a_type() {
        use wgpu::DeviceType::*;
        let types = [
            Cpu,
            IntegratedGpu,
            Other,
            Cpu,
            VirtualGpu,
            DiscreteGpu,
            IntegratedGpu,
        ];
        assert_eq!(adapter_order(&types), [5, 1, 6, 4, 2, 0, 3]);
    }

    #[test]
    fn adapter_order_keeps_a_cpu_only_list_and_an_empty_list() {
        use wgpu::DeviceType::Cpu;
        assert_eq!(adapter_order(&[Cpu, Cpu]), [0, 1]);
        assert!(adapter_order(&[]).is_empty());
    }

    #[test]
    fn adapter_fallthrough_takes_the_first_success_and_stops() {
        let mut calls = 0;
        let candidates = vec![
            ("a".to_string(), 1),
            ("b".to_string(), 2),
            ("c".to_string(), 3),
        ];
        let (adapter, device) = first_working_adapter(candidates, |adapter| {
            calls += 1;
            if *adapter == 1 {
                Err("no features".to_string())
            } else {
                Ok(adapter * 10)
            }
        })
        .expect("the second candidate works");
        assert_eq!((adapter, device, calls), (2, 20, 2));
    }

    #[test]
    fn adapter_fallthrough_names_every_failure() {
        let candidates = vec![
            ("alpha".to_string(), ()),
            ("beta".to_string(), ()),
            ("gamma".to_string(), ()),
        ];
        let error = first_working_adapter::<_, ()>(candidates, |_| Err("boom".to_string()))
            .expect_err("every candidate fails");
        for name in ["alpha", "beta", "gamma"] {
            assert!(error.contains(name), "{error}");
        }
        assert!(error.contains("boom"), "{error}");
    }

    #[test]
    fn adapter_fallthrough_errs_on_an_empty_list() {
        let error =
            first_working_adapter::<(), ()>(Vec::new(), |_| Ok(())).expect_err("nothing to try");
        assert!(error.contains("no wgpu adapter"), "{error}");
    }

    #[test]
    fn export_preview_names_a_fusion_method() {
        focusforge_gui::window_language::init_test_window();
        let app = AppWindow::new().unwrap();
        let methods: Vec<&str> = focusforge_core::registry::stack_algorithms()
            .iter()
            .map(|a| a.display_name())
            .collect();
        for spec in ["ready", "writing", "refused", "refused-format"] {
            apply_export_dialog_preview(&app, spec);
            let context = app.global::<Shell>().get_export_context().to_string();
            let method = context.split(" · ").next().unwrap_or_default();
            assert!(
                methods.contains(&method),
                "{method:?} in {context:?} is not a registered display name ({methods:?})"
            );
            assert!(!context.contains("ORB"), "{context:?}");
        }
    }

    // tier: synthetic; layer: GUI view
    #[test]
    fn export_preview_refusals_match_the_live_export() {
        use focusforge_core::project::ProjectError;
        use slint::Model as _;

        focusforge_gui::window_language::init_test_window();
        let app = AppWindow::new().unwrap();
        let too_large = ProjectError::ExportTooLarge {
            path: PathBuf::from("mantis.jpg"),
            format: "jpeg".into(),
            width: 70_000,
            height: 40_000,
            limit: 65_535,
        };
        let unavailable = ProjectError::ExportSourcesUnavailable {
            path: PathBuf::from("mantis.tif"),
            detail: "missing: mantis_014.tif\nchanged: mantis_037.tif".into(),
        };
        let size_line =
            "JPEG can't be bigger than 65,535 pixels on a side. This image is 70,000 × 40,000.";
        for (spec, error, expected) in [
            (
                "refused",
                unavailable,
                &["mantis_014.tif — missing", "mantis_037.tif — changed"][..],
            ),
            ("refused-format", too_large, &[size_line][..]),
        ] {
            apply_export_dialog_preview(&app, spec);
            let shown: Vec<String> = app
                .global::<Shell>()
                .get_export_refusal_lines()
                .iter()
                .map(String::from)
                .collect();
            assert_eq!(shown, expected, "{spec}");
            let live: Vec<String> = job::export_refusal_lines(&job::ExportError::Project(error))
                .iter()
                .map(|line| focusforge_gui::texts::render(&app, line))
                .collect();
            assert_eq!(shown, live, "{spec}");
        }
    }
}
