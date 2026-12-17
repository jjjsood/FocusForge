// SPDX-License-Identifier: GPL-3.0-only

//! The editor spans a `trace` build records: each brush segment from the UI
//! thread through the worker to the published, rendered frame, plus release,
//! pan, zoom and source switch. Each test re-runs itself in a child process,
//! because the trace subscriber, the timing accounting and the Slint platform
//! are each set once per process; the parent then reads the child's trace.

#![cfg(feature = "trace")]

mod common;

use focusforge_gui::Shell;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use focusforge_core::tile::Rect;
use focusforge_diagnostics::Options;
use focusforge_gpu::blend::Blender;
use focusforge_gpu::device::SharedDevice;
use focusforge_gui::bridge;
use focusforge_gui::job;
use focusforge_gui::viewport::PaneRect;
use focusforge_gui::{AppController, AppWindow};
use serde_json::Value;
use slint::ComponentHandle as _;
use slint::platform::PointerEventButton;

const CHILD: &str = "FOCUSFORGE_EDITOR_TRACE_CHILD";
const SAMPLES_PER_PIXEL: usize = 3;
const STEP_INTERVAL: Duration = Duration::from_millis(40);
const TAIL_TICKS: u32 = 10;
/// One wheel notch: two of the controller's 60 px detents.
const NOTCH: f32 = 120.0;

/// One scripted editor session.
#[derive(Clone, Copy)]
struct Session<'a> {
    /// The device the canvas publishes on; `None` leaves every publish out.
    device: Option<&'a SharedDevice>,
    /// Whether strokes blend on the device rather than the CPU. A device
    /// blend takes a region of `DEVICE_BLEND_MIN_SAMPLES` or more, which the
    /// 64 px fixture never holds: the session runs on the 512 px one with the
    /// largest brush.
    device_blend: bool,
    /// Motion steps of the one drag stroke.
    segments: usize,
    /// Whether the session ends with a pan, five zoom notches and three
    /// source steps after the stroke.
    actions: bool,
}

type Step = Box<dyn Fn(&AppWindow)>;

fn pointer(button: PointerEventButton, kind: i32, x: f32, y: f32) -> Step {
    Box::new(move |app| {
        app.global::<Shell>()
            .invoke_canvas_pointer(button, kind, x, y, false, false, false)
    })
}

fn dragged(x: f32, y: f32) -> Step {
    Box::new(move |app| app.global::<Shell>().invoke_canvas_dragged(x, y))
}

fn wheel(delta: f32, x: f32, y: f32, ctrl: bool) -> Step {
    Box::new(move |app| {
        app.global::<Shell>()
            .invoke_canvas_scrolled(0.0, delta, x, y, ctrl, false, false)
    })
}

/// The generation of the edited image's resident tiles, which every install
/// moves.
fn tile_generation(controller: &Mutex<AppController>) -> u64 {
    controller
        .lock()
        .unwrap()
        .edited_view()
        .expect("the editor holds resident tiles")
        .tiles
        .generation()
}

/// Runs `session` in a fresh window and returns the edited image's samples
/// once every region has been installed.
fn run_session(session: Session) -> Vec<f32> {
    static RUNS: AtomicUsize = AtomicUsize::new(0);
    let name = format!(
        "editor_trace_{}_{}",
        std::process::id(),
        RUNS.fetch_add(1, Ordering::Relaxed)
    );

    let app = AppWindow::new().unwrap();
    app.window().set_size(slint::PhysicalSize::new(1440, 900));
    let pane = |x| PaneRect {
        x,
        y: 0.0,
        width: 512.0,
        height: 512.0,
        scale_factor: 1.0,
    };
    let (left, right) = (pane(0.0), pane(520.0));

    let (fixture, image_side) = if session.device_blend {
        ("mantis-512", 512)
    } else {
        ("mantis-64", 64)
    };
    let mut opened = common::scratch_controller(&name);
    common::open_fixture_tab(&mut opened, &name, fixture, 3);
    common::fuse(&mut opened);
    opened.set_pane_geometry(left, right);
    if let (Some(shared), true) = (session.device, session.device_blend) {
        opened.attach_blender(Blender::new(shared.device(), shared.queue()));
    }
    common::enter_editor(&mut opened);
    if session.device_blend {
        let ceiling = opened.brush_toolbar_view().size_ceiling;
        common::set_brush_through_flyout(&mut opened, "size", f64::from(ceiling));
    }
    opened.select_frame(1);
    opened.take_session_started();
    opened.take_render_started();
    opened.take_origin_started();
    opened.take_thumbnails_started();
    let controller = Arc::new(Mutex::new(opened));
    let canvas = common::empty_canvas();
    if let Some(shared) = session.device {
        canvas
            .borrow_mut()
            .attach_device(shared.device().clone(), shared.queue().clone());
    }
    struct Detach(Rc<RefCell<bridge::Canvas>>);
    impl Drop for Detach {
        fn drop(&mut self) {
            self.0.borrow_mut().detach_device();
        }
    }
    let _detach = Detach(canvas.clone());
    let _installed = bridge::install(
        &app,
        controller.clone(),
        canvas.clone(),
        Rc::new(RefCell::new(None)),
    );

    // Set by a step after which the script waits for the exact pane reads.
    let hold = Rc::new(Cell::new(false));
    // The tile generation a stroke step saw before its motion; the script
    // waits until an install moves it.
    let installing: Rc<Cell<Option<u64>>> = Rc::default();
    let (x0, y0) = (right.x + 200.0, 200.0);
    let mut script: Vec<Step> = vec![
        pointer(PointerEventButton::Left, 2, x0, y0),
        pointer(PointerEventButton::Left, 0, x0, y0),
    ];
    let (mut x, mut y) = (x0, y0);
    for step in 0..session.segments {
        x += 12.0;
        y += if step % 2 == 0 { 5.0 } else { -3.0 };
        let motion = dragged(x, y);
        let (controller, installing) = (controller.clone(), installing.clone());
        script.push(Box::new(move |app| {
            installing.set(Some(tile_generation(&controller)));
            motion(app);
        }));
    }
    script.push(pointer(PointerEventButton::Left, 1, x, y));
    if session.actions {
        let centre = (right.x + 256.0, 256.0);
        script.push(pointer(PointerEventButton::Middle, 0, centre.0, centre.1));
        for step in 1..=3 {
            script.push(dragged(centre.0 + 6.0 * step as f32, centre.1));
        }
        script.push(pointer(
            PointerEventButton::Middle,
            1,
            centre.0 + 18.0,
            centre.1,
        ));
        for notch in 0..5 {
            let delta = if notch < 3 { NOTCH } else { -NOTCH };
            let step = wheel(delta, centre.0, centre.1, false);
            // The last zoom notch holds the script until the pane reads the
            // zoom queued are published, so no zoom publish lands among the
            // source steps.
            script.push(if notch == 4 {
                let hold = hold.clone();
                Box::new(move |app| {
                    step(app);
                    hold.set(true);
                })
            } else {
                step
            });
        }
        // Each Ctrl+wheel notch must land on another frame than the one
        // before it, and holds the script until its pane read is published.
        let selected = Rc::new(RefCell::new(
            controller.lock().unwrap().selected_frame_path(),
        ));
        for notch in 0..3 {
            let delta = if notch % 2 == 0 { -NOTCH } else { NOTCH };
            let step = wheel(delta, centre.0, centre.1, true);
            let (controller, selected, hold) = (controller.clone(), selected.clone(), hold.clone());
            script.push(Box::new(move |app| {
                step(app);
                let now = controller.lock().unwrap().selected_frame_path();
                let before = selected.replace(now.clone());
                assert_ne!(
                    before, now,
                    "Ctrl+wheel notch {notch} selects another frame"
                );
                hold.set(true);
            }));
        }
    }

    let script = RefCell::new(VecDeque::from(script));
    let tail = Cell::new(0u32);
    let weak = app.as_weak();
    let driven_canvas = canvas.clone();
    let driven_controller = controller.clone();
    let driver = slint::Timer::default();
    driver.start(slint::TimerMode::Repeated, STEP_INTERVAL, move || {
        let app = weak.upgrade().expect("the window outlives its script");
        if hold.get() {
            if !driven_canvas.borrow().exact_idle() {
                return;
            }
            hold.set(false);
        }
        if installing
            .get()
            .is_some_and(|before| tile_generation(&driven_controller) == before)
        {
            return;
        }
        let next = script.borrow_mut().pop_front();
        match next {
            Some(step) => step(&app),
            None => {
                tail.set(tail.get() + 1);
                if tail.get() >= TAIL_TICKS {
                    slint::quit_event_loop().expect("the loop is running");
                }
            }
        }
    });
    let frames = slint::Timer::default();
    frames.start(
        slint::TimerMode::Repeated,
        Duration::from_millis(16),
        bridge::record_frame_rendered,
    );
    let watchdog = slint::Timer::default();
    watchdog.start(
        slint::TimerMode::SingleShot,
        Duration::from_secs(120),
        || panic!("the scripted session did not finish"),
    );
    slint::run_event_loop_until_quit().expect("the event loop runs");
    drop((driver, frames, watchdog));

    let mut controller = controller.lock().unwrap();
    common::settle_region_renders(&mut controller);
    let mut samples = vec![-1.0f32; (image_side * image_side) as usize * SAMPLES_PER_PIXEL];
    controller
        .edited_view()
        .expect("the editor holds resident tiles")
        .tiles
        .overlay_into(Rect::new(0, 0, image_side, image_side), &mut samples);
    assert!(
        samples.iter().any(|sample| *sample >= 0.0),
        "the stroke painted resident samples"
    );
    samples
}

/// Re-runs `test` in a child process, with the trace file set when `trace`
/// names one and `env` added, and returns whether it succeeded. The child
/// initialises diagnostics itself, with native-crash capture off so it does
/// not re-spawn this binary as its own monitor.
fn run_child(test: &str, trace: Option<&Path>, env: &[(&str, &str)]) -> bool {
    let mut command = Command::new(std::env::current_exe().expect("the test binary has a path"));
    command
        .args([
            "--exact",
            test,
            "--include-ignored",
            "--test-threads=1",
            "--nocapture",
        ])
        .env(CHILD, "1")
        .env("FF_CRASH_MONITOR", "off")
        .envs(env.iter().copied())
        .env_remove("FOCUSFORGE_TRACE_FILE");
    if let Some(path) = trace {
        command.env("FOCUSFORGE_TRACE_FILE", path);
    }
    command.status().expect("the child test starts").success()
}

fn trace_path(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"));
    std::fs::create_dir_all(&dir).expect("the target temp directory is writable");
    let path = dir.join(format!("{name}.json"));
    let _ = std::fs::remove_file(&path);
    path
}

fn diagnostics_options() -> Options {
    Options {
        log_dir: None,
        crash_dir: None,
        verbosity: -1,
    }
}

/// One `gui_*` or `gpu_*` span of the trace.
#[derive(Debug, Clone)]
struct Span {
    kind: String,
    tid: u64,
    start: f64,
    end: f64,
    stroke: u64,
    segment: u64,
    area: u64,
    blended: u64,
    generation: u64,
    count: u64,
    first: u64,
    last: u64,
    coalesced: u64,
}

fn number(value: &Value) -> u64 {
    value
        .as_u64()
        .or_else(|| {
            value
                .as_str()
                .and_then(|text| text.trim_matches('"').parse().ok())
        })
        .unwrap_or(0)
}

/// The closed span records of the trace file, paired per thread.
fn read_spans(path: &Path) -> Vec<Span> {
    let text = std::fs::read_to_string(path).expect("the child wrote its trace");
    let events: Vec<Value> = serde_json::from_str(&text).expect("the trace is one closed array");
    let mut open: std::collections::HashMap<u64, Vec<Option<Span>>> = Default::default();
    let mut spans = Vec::new();
    for event in &events {
        let tid = event["tid"].as_u64().unwrap_or(0);
        match event["ph"].as_str() {
            Some("B") => {
                let args = &event["args"];
                let span = (event["name"] == "timing").then(|| Span {
                    kind: args["kind"]
                        .as_str()
                        .unwrap_or("")
                        .trim_matches('"')
                        .to_owned(),
                    tid,
                    start: event["ts"].as_f64().unwrap_or(0.0),
                    end: 0.0,
                    stroke: number(&args["stroke"]),
                    segment: number(&args["segment"]),
                    area: number(&args["area"]),
                    blended: number(&args["blended"]),
                    generation: number(&args["generation"]),
                    count: number(&args["count"]),
                    first: number(&args["first"]),
                    last: number(&args["last"]),
                    coalesced: number(&args["coalesced"]),
                });
                open.entry(tid).or_default().push(span);
            }
            Some("E") => {
                if let Some(Some(mut span)) = open.entry(tid).or_default().pop() {
                    span.end = event["ts"].as_f64().unwrap_or(span.start);
                    spans.push(span);
                }
            }
            _ => {}
        }
    }
    spans.sort_by(|a, b| a.start.total_cmp(&b.start));
    spans
}

fn of<'a>(spans: &'a [Span], kind: &'a str) -> impl Iterator<Item = &'a Span> + 'a {
    spans.iter().filter(move |span| span.kind == kind)
}

fn inside(outer: &Span, inner: &Span) -> bool {
    outer.tid == inner.tid && inner.start >= outer.start && inner.end <= outer.end
}

fn contains(spans: &[Span], outer: &Span, kind: &str) -> bool {
    of(spans, kind).any(|inner| inside(outer, inner))
}

fn edit_of<'a>(spans: &'a [Span], kind: &'a str, stroke: u64, segment: u64) -> Vec<&'a Span> {
    of(spans, kind)
        .filter(|span| span.stroke == stroke && span.segment == segment)
        .collect()
}

#[test]
fn live_stroke_records_every_stage_per_segment() {
    const CASES: [(bool, usize); 4] = [(true, 3), (true, 7), (false, 3), (false, 7)];
    let test = "live_stroke_records_every_stage_per_segment";
    if std::env::var_os(CHILD).is_none() {
        if focusforge_gpu::device::shared_device_or_skip().is_none() {
            return;
        }
        let path = trace_path(test);
        assert!(run_child(test, Some(&path), &[]), "the traced child passes");
        check_segment_chains(&path, &CASES);
        return;
    }

    let shared =
        focusforge_gpu::device::shared_device_or_skip().expect("the parent saw a graphics adapter");
    i_slint_backend_testing::init_integration_test_with_system_time();
    let session = |(device_blend, segments)| Session {
        device: Some(shared),
        device_blend,
        segments,
        actions: false,
    };
    let untraced: Vec<_> = CASES
        .iter()
        .map(|case| run_session(session(*case)))
        .collect();
    let diagnostics = focusforge_diagnostics::init(&diagnostics_options());
    assert!(focusforge_core::timing::timing_enabled());
    for (case, expected) in CASES.iter().zip(&untraced) {
        assert!(
            run_session(session(*case)) == *expected,
            "a traced stroke leaves the samples of the untraced one: {case:?}"
        );
    }
    drop(diagnostics);
}

/// Each segment's spans form one chain. This needs a session that installs a
/// segment before feeding the next: ticks the worker has not taken fold into
/// one job.
fn check_segment_chains(path: &Path, cases: &[(bool, usize)]) {
    let spans = read_spans(path);
    let strokes: BTreeSet<u64> = of(&spans, "gui_stroke_segment")
        .map(|span| span.stroke)
        .collect();
    assert_eq!(strokes.len(), cases.len(), "one stroke per traced case");
    for (stroke, (device_blend, segments)) in strokes.into_iter().zip(cases) {
        for segment in 1..=*segments as u64 {
            let at = format!("stroke {stroke} segment {segment}");
            let [queued] = edit_of(&spans, "gui_stroke_segment", stroke, segment)[..] else {
                panic!("{at}: one gui_stroke_segment");
            };
            let [job] = edit_of(&spans, "gui_region_job", stroke, segment)[..] else {
                panic!("{at}: one gui_region_job");
            };
            assert!(queued.area > 0 && job.area == queued.area, "{at}: the area");
            assert!(job.blended > 0, "{at}: the job's blended segments");
            let blends: Vec<&Span> = of(&spans, "gui_region_blend")
                .filter(|blend| inside(job, blend))
                .collect();
            assert!(!blends.is_empty(), "{at}: the job holds a blend");
            let waits = blends
                .iter()
                .filter(|blend| contains(&spans, blend, "gpu_readback_wait"))
                .count();
            if *device_blend {
                assert!(
                    job.area as usize * SAMPLES_PER_PIXEL >= job::DEVICE_BLEND_MIN_SAMPLES,
                    "{at}: the region holds enough samples for the device blend"
                );
                assert_eq!(
                    waits,
                    blends.len(),
                    "{at}: each device blend waits on a readback"
                );
            } else {
                assert_eq!(waits, 0, "{at}: the CPU blend reads nothing back");
            }
            let park = of(&spans, "gui_region_park")
                .find(|park| park.tid == job.tid && park.start >= job.end)
                .unwrap_or_else(|| panic!("{at}: the worker parks the batch"));
            let [install] = edit_of(&spans, "gui_region_install", stroke, segment)[..] else {
                panic!("{at}: one gui_region_install");
            };
            assert_eq!(install.area, job.area, "{at}: the install area");
            let settle = of(&spans, "gui_region_render_settle")
                .find(|settle| settle.start >= park.start && inside(settle, install))
                .unwrap_or_else(|| panic!("{at}: a settle holds the install"));
            let shown = of(&spans, "gui_composite_shown")
                .find(|shown| shown.start >= settle.start && shown.generation >= install.generation)
                .unwrap_or_else(|| panic!("{at}: the composite shows the install"));
            let publish = of(&spans, "gui_canvas_publish")
                .filter(|publish| publish.tid == shown.tid && publish.end <= shown.start)
                .last()
                .unwrap_or_else(|| panic!("{at}: a publish precedes the marker"));
            for stage in [
                "gui_publish_copy",
                "gui_publish_overlay_lookup",
                "gui_publish_upload",
            ] {
                assert!(
                    contains(&spans, publish, stage),
                    "{at}: the publish holds {stage}"
                );
            }
            assert!(
                of(&spans, "gui_frame_rendered").any(|frame| frame.start >= shown.start),
                "{at}: a frame is rendered after the composite shows it"
            );
        }
    }
}

#[test]
fn editor_actions_record_settle_pan_zoom_and_source_switch() {
    let test = "editor_actions_record_settle_pan_zoom_and_source_switch";
    if std::env::var_os(CHILD).is_none() {
        if focusforge_gpu::device::shared_device_or_skip().is_none() {
            return;
        }
        let path = trace_path(test);
        assert!(run_child(test, Some(&path), &[]), "the traced child passes");
        check_actions(&path);
        return;
    }

    let shared =
        focusforge_gpu::device::shared_device_or_skip().expect("the parent saw a graphics adapter");
    i_slint_backend_testing::init_integration_test_with_system_time();
    let diagnostics = focusforge_diagnostics::init(&diagnostics_options());
    run_session(Session {
        device: Some(shared),
        device_blend: true,
        segments: 3,
        actions: true,
    });
    drop(diagnostics);
}

fn check_actions(path: &Path) {
    let spans = read_spans(path);
    let [release] = of(&spans, "gui_stroke_release").collect::<Vec<_>>()[..] else {
        panic!("one gui_stroke_release");
    };
    assert_eq!(release.segment, 3, "the release counts the segments taken");
    let installs: Vec<&Span> = of(&spans, "gui_region_install")
        .filter(|install| install.stroke == release.stroke)
        .collect();
    assert!(!installs.is_empty(), "the stroke's ticks installed");
    assert!(
        installs.iter().all(|install| install.segment != 0),
        "the release installs nothing of its own"
    );
    let last = installs
        .iter()
        .map(|install| install.generation)
        .max()
        .unwrap();
    let shown = of(&spans, "gui_composite_shown")
        .find(|shown| shown.generation >= last)
        .expect("the composite reaches the final generation");
    assert!(of(&spans, "gui_frame_rendered").any(|frame| frame.start >= shown.start));

    let pans = of(&spans, "gui_action_pan").count();
    let zooms = of(&spans, "gui_action_zoom").count();
    assert!(pans >= 1, "a middle-button drag records its pan");
    assert_eq!(zooms, 5, "one zoom record per wheel notch");
    for kind in [
        "gui_action_pan",
        "gui_action_zoom",
        "gui_action_source_step",
    ] {
        for action in of(&spans, kind) {
            assert!(
                of(&spans, "gui_frame_rendered").any(|frame| frame.start >= action.start),
                "{kind}: a frame is rendered after it"
            );
        }
    }
    let steps: Vec<&Span> = of(&spans, "gui_action_source_step").collect();
    assert_eq!(steps.len(), 3, "one record per Ctrl+wheel notch");
    // The script holds each step until the pane reads before it are
    // published, so a step's window holds its own publish alone: a zoom's
    // late publish would make the first window hold two.
    for (at, step) in steps.iter().enumerate() {
        let until = steps.get(at + 1).map_or(f64::INFINITY, |next| next.start);
        let publishes: Vec<&Span> = of(&spans, "gui_frame_pane_publish")
            .filter(|publish| publish.start >= step.start && publish.start < until)
            .collect();
        let [publish] = publishes[..] else {
            panic!(
                "source step {at}: one frame pane publish, found {}",
                publishes.len()
            );
        };
        assert!(
            contains(&spans, publish, "gui_publish_upload"),
            "source step {at} uploads the new frame"
        );
    }
    let opens: Vec<&Span> = of(&spans, "gui_frame_open").collect();
    assert!(
        opens.len() >= steps.len(),
        "every source step opens a frame"
    );
    for open in opens {
        for part in [
            "gui_frame_open_release",
            "gui_frame_open_header",
            "gui_frame_open_reader",
        ] {
            assert!(contains(&spans, open, part), "a frame open records {part}");
        }
    }
}

/// Ticks every step of [`run_editor_state`] waits at least, so the workers
/// and the frames that follow an action reach the trace before the next one.
const STATE_MIN_TICKS: u32 = 8;

/// One action of the editor-state script, and what must hold before the next.
type StateStep = (
    Box<dyn Fn(&AppWindow, &Arc<Mutex<AppController>>)>,
    Box<dyn Fn(&AppController) -> bool>,
);

/// A step that acts on the controller under its lock.
fn state_step(
    act: impl Fn(&mut AppController) + 'static,
    ready: impl Fn(&AppController) -> bool + 'static,
) -> StateStep {
    (
        Box::new(move |_, controller| act(&mut controller.lock().unwrap())),
        Box::new(ready),
    )
}

/// A step that acts through the window's callbacks, as a pointer or key does;
/// the controller lock is free while it runs.
fn ui_step(
    act: impl Fn(&AppWindow, &Arc<Mutex<AppController>>) + 'static,
    ready: impl Fn(&AppController) -> bool + 'static,
) -> StateStep {
    (Box::new(act), Box::new(ready))
}

/// Plays `script` on the event loop over `controller`: a step runs once the
/// one before it has waited [`STATE_MIN_TICKS`] ticks and its ready check
/// holds, and the loop quits [`TAIL_TICKS`] ticks after the last step.
/// Frames are stamped every 16 ms; a script still running after `watchdog`
/// panics.
fn drive_state_steps(
    app: &AppWindow,
    controller: &Arc<Mutex<AppController>>,
    script: Vec<StateStep>,
    watchdog: Duration,
) {
    let current: Cell<Option<usize>> = Cell::new(None);
    let waited = Cell::new(0u32);
    let tail = Cell::new(0u32);
    let driven = controller.clone();
    let weak = app.as_weak();
    let driver = slint::Timer::default();
    driver.start(slint::TimerMode::Repeated, STEP_INTERVAL, move || {
        let next = match current.get() {
            Some(at) => {
                waited.set(waited.get() + 1);
                if waited.get() < STATE_MIN_TICKS || !(script[at].1)(&driven.lock().unwrap()) {
                    return;
                }
                at + 1
            }
            None => 0,
        };
        match script.get(next) {
            Some((act, _)) => {
                let app = weak.upgrade().expect("the window outlives its script");
                act(&app, &driven);
                current.set(Some(next));
                waited.set(0);
            }
            None => {
                tail.set(tail.get() + 1);
                if tail.get() >= TAIL_TICKS {
                    slint::quit_event_loop().expect("the loop is running");
                }
            }
        }
    });
    let frames = slint::Timer::default();
    frames.start(
        slint::TimerMode::Repeated,
        Duration::from_millis(16),
        bridge::record_frame_rendered,
    );
    let limit = slint::Timer::default();
    limit.start(slint::TimerMode::SingleShot, watchdog, || {
        panic!("the scripted steps did not finish")
    });
    slint::run_event_loop_until_quit().expect("the event loop runs");
}

/// Runs the editor-state actions in a fresh window over a 2-stroke project
/// held in memory: the row switches fused, ops, fused, ops; one stroke, its
/// undo and its redo; a save into a new project; an open of that project. Returns the
/// edited image's samples after the redo.
fn run_editor_state(device: Option<&SharedDevice>) -> Vec<f32> {
    static RUNS: AtomicUsize = AtomicUsize::new(0);
    let name = format!(
        "editor_state_{}_{}",
        std::process::id(),
        RUNS.fetch_add(1, Ordering::Relaxed)
    );
    let app = AppWindow::new().unwrap();
    app.window().set_size(slint::PhysicalSize::new(1440, 900));
    let pane = |x| PaneRect {
        x,
        y: 0.0,
        width: 512.0,
        height: 512.0,
        scale_factor: 1.0,
    };

    let mut opened = common::scratch_controller(&name);
    common::open_fixture_tab(&mut opened, &name, "mantis-64", 3);
    common::fuse(&mut opened);
    opened.set_pane_geometry(pane(0.0), pane(520.0));
    common::enter_editor(&mut opened);
    common::retouch(&mut opened, &[10, 30]);
    common::settle_render(&mut opened);
    opened.take_session_started();
    opened.take_render_started();
    opened.take_origin_started();
    opened.take_thumbnails_started();
    let ops_id = common::panel_selected(&opened).expect("the saved checkpoint is selected");
    let fused_id = common::panel_ids(&opened)
        .into_iter()
        .find(|id| *id != ops_id)
        .expect("the fused row is listed beside the ops row");
    let saved_dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("{name}-saved"));
    let _ = std::fs::remove_dir_all(&saved_dir);
    std::fs::create_dir_all(&saved_dir).expect("the target temp directory is writable");
    let saved: Rc<RefCell<Option<PathBuf>>> = Rc::default();

    let controller = Arc::new(Mutex::new(opened));
    let canvas = common::empty_canvas();
    if let Some(shared) = device {
        canvas
            .borrow_mut()
            .attach_device(shared.device().clone(), shared.queue().clone());
    }
    struct Detach(Rc<RefCell<bridge::Canvas>>);
    impl Drop for Detach {
        fn drop(&mut self) {
            self.0.borrow_mut().detach_device();
        }
    }
    let _detach = Detach(canvas.clone());
    let _installed = bridge::install(
        &app,
        controller.clone(),
        canvas.clone(),
        Rc::new(RefCell::new(None)),
    );

    let samples: Rc<RefCell<Vec<f32>>> = Rc::default();
    let switch_to = |id: &str| {
        let id = id.to_owned();
        state_step(
            move |controller| common::select_panel_row(controller, &id),
            |controller| controller.edit_session().is_some(),
        )
    };
    let capture = samples.clone();
    let (target, remember) = (saved_dir.clone(), saved.clone());
    let open_from = saved.clone();
    let script: Vec<StateStep> = vec![
        switch_to(&fused_id),
        switch_to(&ops_id),
        switch_to(&fused_id),
        switch_to(&ops_id),
        // The chain a row opens with is the session's base: only a stroke
        // painted in the session can be undone.
        state_step(|controller| common::stroke_at(controller, 50), |_| true),
        state_step(AppController::undo, |controller| {
            controller.edit_session().is_some()
        }),
        state_step(AppController::redo, |controller| {
            controller.edit_session().is_some()
        }),
        state_step(
            move |controller| {
                common::settle_region_renders(controller);
                let side = 64;
                let mut read = vec![-1.0f32; side * side * SAMPLES_PER_PIXEL];
                controller
                    .edited_view()
                    .expect("the editor holds resident tiles")
                    .tiles
                    .overlay_into(Rect::new(0, 0, side as u32, side as u32), &mut read);
                *capture.borrow_mut() = read;
            },
            |_| true,
        ),
        state_step(
            move |controller| {
                assert!(
                    controller.start_save_active_project(|proposed| {
                        let path = target.join(proposed.file_name().expect("a proposed name"));
                        *remember.borrow_mut() = Some(path.clone());
                        Some(path)
                    }),
                    "the save starts"
                );
            },
            |controller| !controller.save_in_flight(),
        ),
        state_step(
            move |controller| {
                let path = open_from.borrow().clone().expect("the save named a path");
                assert!(controller.open_paths(&[path]).is_some(), "the open starts");
            },
            |_| true,
        ),
    ];

    drive_state_steps(&app, &controller, script, Duration::from_secs(120));

    let read = samples.take();
    assert!(
        read.iter().any(|sample| *sample >= 0.0),
        "the redo left resident samples"
    );
    read
}

#[test]
fn editor_state_actions_record_action_to_result() {
    let test = "editor_state_actions_record_action_to_result";
    if std::env::var_os(CHILD).is_none() {
        if focusforge_gpu::device::shared_device_or_skip().is_none() {
            return;
        }
        let path = trace_path(test);
        assert!(run_child(test, Some(&path), &[]), "the traced child passes");
        check_editor_state(&path);
        return;
    }

    let shared =
        focusforge_gpu::device::shared_device_or_skip().expect("the parent saw a graphics adapter");
    i_slint_backend_testing::init_integration_test_with_system_time();
    let untraced = run_editor_state(Some(shared));
    let diagnostics = focusforge_diagnostics::init(&diagnostics_options());
    assert!(focusforge_core::timing::timing_enabled());
    assert!(
        run_editor_state(Some(shared)) == untraced,
        "traced editor-state actions leave the samples of the untraced ones"
    );
    drop(diagnostics);
}

fn check_editor_state(path: &Path) {
    let mut spans = read_spans(path);
    let script_start = of(&spans, "gui_frame_rendered")
        .next()
        .expect("the script's frames reach the trace")
        .start;
    spans.retain(|span| span.start >= script_start);
    let frame_after = |at: f64| of(&spans, "gui_frame_rendered").any(|frame| frame.start >= at);
    let first_after = |kinds: &[&str], from: f64, until: f64| {
        spans.iter().find(|span| {
            kinds.contains(&span.kind.as_str()) && span.start >= from && span.start < until
        })
    };
    let next_start =
        |actions: &[&Span], at: usize| actions.get(at + 1).map_or(f64::INFINITY, |next| next.start);

    let rows: Vec<&Span> = of(&spans, "gui_action_row_switch").collect();
    assert_eq!(rows.len(), 4, "one record per row switch");
    for (at, action) in rows.iter().enumerate() {
        let settle = first_after(
            &["gui_checkpoint_render_settle"],
            action.start,
            next_start(&rows, at),
        );
        let shown = settle.map_or(action.end, |settle| settle.end);
        assert!(frame_after(shown), "row switch {at}: a frame follows");
    }

    let opens: Vec<&Span> = of(&spans, "gui_action_session_open").collect();
    assert!(
        opens.iter().filter(|open| open.count == 2).count() >= 2,
        "the ops row's session open carries its 2 strokes"
    );
    assert!(
        opens.iter().all(|open| open.count == 0 || open.count == 2),
        "no session open carries another stroke count"
    );
    for (at, open) in opens.iter().enumerate() {
        let settle = first_after(&["gui_session_settle"], open.start, next_start(&opens, at))
            .unwrap_or_else(|| panic!("session open {at}: a settle follows"));
        assert!(
            frame_after(settle.end),
            "session open {at}: a frame follows"
        );
    }

    for kind in ["gui_action_undo", "gui_action_redo"] {
        let [action] = of(&spans, kind).collect::<Vec<_>>()[..] else {
            panic!("one {kind}");
        };
        let install = of(&spans, "gui_region_install")
            .find(|install| install.stroke == 0 && install.start >= action.start)
            .unwrap_or_else(|| panic!("{kind}: a stroke-0 install follows"));
        assert!(
            frame_after(install.end),
            "{kind}: a frame follows the install"
        );
    }

    let [save] = of(&spans, "gui_save_project").collect::<Vec<_>>()[..] else {
        panic!("one gui_save_project");
    };
    let [write] = of(&spans, "gui_save_write").collect::<Vec<_>>()[..] else {
        panic!("one gui_save_write");
    };
    assert!(
        write.tid != save.tid && write.start >= save.start,
        "the write runs on the worker after the dispatch"
    );

    let [open] = of(&spans, "gui_open_paths").collect::<Vec<_>>()[..] else {
        panic!("one gui_open_paths");
    };
    let settle = of(&spans, "gui_settle_open")
        .find(|settle| settle.start >= open.start)
        .expect("the open settles");
    assert!(frame_after(settle.end), "a frame follows the open's settle");
}

type CanvasCell = Rc<RefCell<bridge::Canvas>>;

/// The image list's index of each Results row, in list order.
fn result_rows(controller: &AppController) -> Vec<usize> {
    controller
        .images_panel()
        .rows
        .iter()
        .enumerate()
        .filter(|(_, row)| matches!(row.kind, focusforge_gui::images::RowKind::Checkpoint))
        .map(|(at, _)| at)
        .collect()
}

/// A step through the window that is ready once no background work runs and
/// no pane read waits.
fn idle_step(
    canvas: &CanvasCell,
    act: impl Fn(&AppWindow, &Arc<Mutex<AppController>>) + 'static,
) -> StateStep {
    let canvas = canvas.clone();
    ui_step(act, move |controller| {
        controller.background_idle() && canvas.borrow().exact_idle()
    })
}

/// A click on Results row `place`.
fn click_result(canvas: &CanvasCell, place: usize) -> StateStep {
    idle_step(canvas, move |app, controller| {
        let at = result_rows(&controller.lock().unwrap())[place];
        app.global::<Shell>()
            .invoke_images_frame_selected(at as i32);
    })
}

/// `choice`'s action with the checkpoint renders held, ready once a result's
/// preview is on the canvas (at once for a choice that shows no preview), and
/// a step that lets the renders go and waits out the full picture. The
/// preview's publish and the frame stamps after it come before any full
/// picture.
fn held_until_previewed(canvas: &CanvasCell, choice: StateStep) -> [StateStep; 2] {
    let (act, _) = choice;
    let shown = canvas.clone();
    [
        ui_step(
            move |app, controller| {
                controller
                    .lock()
                    .unwrap()
                    .hold_checkpoint_renders_for_test(true);
                act(app, controller);
            },
            move |controller| {
                if !matches!(
                    controller.frame_pane(),
                    Some(focusforge_gui::FramePane::Preview { .. })
                ) {
                    return true;
                }
                let canvas = shown.borrow();
                let renderer_empty = canvas
                    .renderer()
                    .is_some_and(|renderer| renderer.frame_path().is_none());
                renderer_empty
                    && controller
                        .frame_draw()
                        .is_some_and(|draw| canvas.frame_backdrop_placement(&draw).is_some())
            },
        ),
        idle_step(canvas, |_, controller| {
            controller
                .lock()
                .unwrap()
                .hold_checkpoint_renders_for_test(false);
        }),
    ]
}

/// Plays the steps `script` builds over `controller` in `app`, with the
/// canvas publishing on `device`.
fn play_result_choices(
    app: &AppWindow,
    controller: AppController,
    device: &SharedDevice,
    script: impl FnOnce(&CanvasCell) -> Vec<StateStep>,
    watchdog: Duration,
) {
    let controller = Arc::new(Mutex::new(controller));
    let canvas = common::empty_canvas();
    canvas
        .borrow_mut()
        .attach_device(device.device().clone(), device.queue().clone());
    struct Detach(CanvasCell);
    impl Drop for Detach {
        fn drop(&mut self) {
            self.0.borrow_mut().detach_device();
        }
    }
    let _detach = Detach(canvas.clone());
    let _installed = bridge::install(
        app,
        controller.clone(),
        canvas.clone(),
        Rc::new(RefCell::new(None)),
    );
    drive_state_steps(app, &controller, script(&canvas), watchdog);
}

fn pane_at(x: f32) -> PaneRect {
    PaneRect {
        x,
        y: 0.0,
        width: 512.0,
        height: 512.0,
        scale_factor: 1.0,
    }
}

/// Chooses the two Results rows of a fused and an in-memory retouched result
/// by click, Up, Ctrl+wheel and a frame-row click, in the editor and then in
/// stacking. With `screen_edge` set, the results also get their previews.
fn run_result_choices(device: &SharedDevice, screen_edge: Option<u32>) {
    let name = format!("result_choice_{}", std::process::id());
    let app = AppWindow::new().unwrap();
    app.window().set_size(slint::PhysicalSize::new(1440, 900));
    let mut opened = common::scratch_controller(&name);
    common::open_fixture_tab(&mut opened, &name, "mantis-64", 3);
    common::fuse(&mut opened);
    opened.set_pane_geometry(pane_at(0.0), pane_at(520.0));
    common::enter_editor(&mut opened);
    common::retouch(&mut opened, &[10, 30]);
    common::settle_render(&mut opened);
    opened.take_session_started();
    opened.take_render_started();
    opened.take_origin_started();
    opened.take_thumbnails_started();
    assert_eq!(
        result_rows(&opened).len(),
        2,
        "a fused and a retouched result"
    );
    if let Some(edge) = screen_edge {
        opened.set_screen_long_edge(edge);
        // Every click then finds its preview ready.
        common::settle_result_previews(&mut opened);
    }

    let script = |canvas: &CanvasCell| {
        let held = screen_edge.is_some();
        let choices = |canvas: &CanvasCell| -> Vec<StateStep> {
            let mut steps = Vec::new();
            for choice in [
                click_result(canvas, 0),
                click_result(canvas, 1),
                idle_step(canvas, |app, _| {
                    app.global::<Shell>().invoke_images_frame_keyboard_moved(-1)
                }),
                // One detent down: 60 px.
                idle_step(canvas, |app, _| {
                    app.global::<Shell>().invoke_canvas_scrolled(
                        0.0,
                        -NOTCH / 2.0,
                        776.0,
                        256.0,
                        true,
                        false,
                        false,
                    );
                }),
            ] {
                if held {
                    steps.extend(held_until_previewed(canvas, choice));
                } else {
                    steps.push(choice);
                }
            }
            steps.push(idle_step(canvas, |app, controller| {
                let frame = controller
                    .lock()
                    .unwrap()
                    .images_panel()
                    .rows
                    .iter()
                    .position(|row| matches!(row.kind, focusforge_gui::images::RowKind::Frame))
                    .expect("a frame row is listed");
                app.global::<Shell>()
                    .invoke_images_frame_selected(frame as i32);
            }));
            steps
        };
        let mut steps = choices(canvas);
        steps.push(idle_step(canvas, |_, controller| {
            let mut controller = controller.lock().unwrap();
            assert!(controller.set_mode(focusforge_gui::ShellMode::Stacking));
        }));
        steps.extend(choices(canvas));
        steps
    };
    play_result_choices(&app, opened, device, script, Duration::from_secs(120));
}

#[test]
fn result_choice_records_one_span_per_choice_in_both_modes() {
    let test = "result_choice_records_one_span_per_choice_in_both_modes";
    if std::env::var_os(CHILD).is_none() {
        if focusforge_gpu::device::shared_device_or_skip().is_none() {
            return;
        }
        let path = trace_path(test);
        assert!(run_child(test, Some(&path), &[]), "the traced child passes");
        check_result_choices(&path);
        return;
    }

    let shared =
        focusforge_gpu::device::shared_device_or_skip().expect("the parent saw a graphics adapter");
    i_slint_backend_testing::init_integration_test_with_system_time();
    let diagnostics = focusforge_diagnostics::init(&diagnostics_options());
    assert!(focusforge_core::timing::timing_enabled());
    run_result_choices(shared, None);
    drop(diagnostics);
}

#[test]
fn render_ahead_has_its_own_span() {
    let test = "render_ahead_has_its_own_span";
    if std::env::var_os(CHILD).is_none() {
        if focusforge_gpu::device::shared_device_or_skip().is_none() {
            return;
        }
        let path = trace_path(test);
        assert!(run_child(test, Some(&path), &[]), "the traced child passes");
        check_render_ahead_spans(&path);
        return;
    }

    let shared =
        focusforge_gpu::device::shared_device_or_skip().expect("the parent saw a graphics adapter");
    i_slint_backend_testing::init_integration_test_with_system_time();
    let diagnostics = focusforge_diagnostics::init(&diagnostics_options());
    assert!(focusforge_core::timing::timing_enabled());
    run_result_choices(shared, Some(64));
    drop(diagnostics);
}

/// A preview render and a choice's full render record spans of their own,
/// and neither runs inside the other.
fn check_render_ahead_spans(path: &Path) {
    let spans = read_spans(path);
    let previews: Vec<&Span> = of(&spans, "gui_result_preview_render").collect();
    let renders: Vec<&Span> = of(&spans, "gui_checkpoint_source_render").collect();
    assert!(!previews.is_empty(), "the results get previews");
    assert!(!renders.is_empty(), "a choice renders its full picture");
    for preview in &previews {
        for render in &renders {
            assert!(
                !inside(preview, render) && !inside(render, preview),
                "a preview render and a full render never nest"
            );
        }
    }

    // A click that shows a preview publishes it marked; the full picture's
    // publish carries no mark.
    let publishes: Vec<&Span> = of(&spans, "gui_frame_pane_publish").collect();
    let marked: Vec<&&Span> = publishes
        .iter()
        .filter(|publish| contains(&spans, publish, "gui_publish_preview"))
        .collect();
    assert!(!marked.is_empty(), "a click publishes a preview");
    for publish in &marked {
        assert!(
            contains(&spans, publish, "gui_publish_upload"),
            "the marked publish holds its upload"
        );
    }
    assert!(
        publishes
            .iter()
            .any(|publish| !contains(&spans, publish, "gui_publish_preview")),
        "a full picture's publish is unmarked"
    );

    // The preview reaches the screen before the full picture does.
    let report = result_click_report(path);
    let first_view = &report["modes"]["editor"]["first_view"];
    let median = |picture: &str| {
        first_view[picture]["median_ms"]
            .as_f64()
            .unwrap_or_else(|| panic!("editor first view: a {picture} time\n{report}"))
    };
    assert!(
        median("first_picture") < median("full_picture"),
        "editor first view: the first picture shows before the full picture\n{report}"
    );
}

/// The analyzer's result-click report over the trace at `path`.
fn result_click_report(path: &Path) -> Value {
    let analyzer = common::workspace_root().join("tools/editor-latency.py");
    let output = Command::new("python3")
        .arg("-I")
        .arg(&analyzer)
        .args(["--result-click", "--json"])
        .arg(path)
        .output()
        .expect("python3 runs");
    assert!(
        output.status.success(),
        "the analyzer reads the trace: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("the report is JSON")
}

fn check_result_choices(path: &Path) {
    let spans = read_spans(path);
    let choices: Vec<&Span> = of(&spans, "gui_action_result_choice").collect();
    // Per mode: click 0, click 1, Up, Ctrl+wheel back down; the frame-row
    // click records none. `last` is the pane (0, the left, in both modes),
    // `coalesced` the mode.
    let fields: Vec<(u64, u64, u64, u64)> = choices
        .iter()
        .map(|span| (span.first, span.last, span.count, span.coalesced))
        .collect();
    let mut expected = Vec::new();
    for mode in [1, 0] {
        expected.extend([0, 1, 0, 1].map(|place| (place, 0, 2, mode)));
    }
    assert_eq!(
        fields, expected,
        "one span per choice: place, pane, count, mode"
    );

    let report = result_click_report(path);
    for mode in ["stacking", "editor"] {
        for group in ["first_view", "revisit"] {
            let entry = &report["modes"][mode][group];
            assert_eq!(entry["actions"], 2, "{mode} {group}: two choices");
            for picture in ["first_picture", "full_picture"] {
                let figure = &entry[picture];
                assert_eq!(figure["count"], 2, "{mode} {group} {picture}: both joined");
                assert_eq!(figure["superseded"], 0, "{mode} {group} {picture}");
                assert_eq!(figure["unjoined"], 0, "{mode} {group} {picture}");
            }
            assert_eq!(
                entry["first_picture"], entry["full_picture"],
                "{mode} {group}: no preview publish, so the two times coincide"
            );
        }
    }
}

/// Chooses every Results row of the project named by
/// `FOCUSFORGE_RESULT_CLICK_PROJECT` downwards and again upwards, in the mode
/// named by `FOCUSFORGE_RESULT_CLICK_MODE`, after adding an in-memory result.
/// Each row is chosen once the previous choice has left no background work.
fn run_result_click_reference(device: &SharedDevice, project: PathBuf, stacking: bool) {
    let app = AppWindow::new().unwrap();
    app.window().set_size(slint::PhysicalSize::new(1440, 900));
    let mut opened = AppController::new();
    common::open_and_settle(&mut opened, &[project]);
    opened.set_pane_geometry(pane_at(0.0), pane_at(520.0));
    common::enter_editor(&mut opened);
    common::retouch(&mut opened, &[30]);
    // The long edge of a 5K display. The testing backend delivers no window
    // event that would push the screen size, and without one no result gets a
    // preview.
    const SCREEN_EDGE: u32 = 5120;
    opened.set_screen_long_edge(SCREEN_EDGE);
    if stacking {
        assert!(opened.set_mode(focusforge_gui::ShellMode::Stacking));
    }
    let results = result_rows(&opened).len();
    assert!(results >= 4, "the project lists at least four results");

    let script = move |canvas: &CanvasCell| {
        let mut steps = vec![idle_step(canvas, |_, _| {})];
        let order = (0..results).chain((0..results - 1).rev());
        steps.extend(order.map(|place| click_result(canvas, place)));
        steps
    };
    play_result_choices(&app, opened, device, script, Duration::from_secs(1800));
}

#[test]
#[ignore = "reads the 16 GB reference stack"]
fn result_click_reference() {
    const PROJECT: &str = "FOCUSFORGE_RESULT_CLICK_PROJECT";
    const MODE: &str = "FOCUSFORGE_RESULT_CLICK_MODE";
    let test = "result_click_reference";
    if std::env::var_os(CHILD).is_none() {
        let (Some(project), Some(_)) = (
            std::env::var_os(PROJECT),
            std::env::var_os("FOCUSFORGE_REFERENCE_STACK"),
        ) else {
            println!("SKIP: {PROJECT} or FOCUSFORGE_REFERENCE_STACK is not set");
            return;
        };
        if focusforge_gpu::device::shared_device_or_skip().is_none() {
            return;
        }
        for mode in ["stacking", "editor"] {
            let data = common::tree(&format!("result_click_reference_{mode}_data"));
            let path = trace_path(&format!("result_click_reference_{mode}"));
            let env = [
                (PROJECT, project.to_str().expect("a UTF-8 project path")),
                (MODE, mode),
                (
                    "FOCUSFORGE_DATA_DIR",
                    data.to_str().expect("a UTF-8 data path"),
                ),
            ];
            assert!(run_child(test, Some(&path), &env), "the {mode} run passes");
            println!("trace ({mode}): {}", path.display());
        }
        return;
    }

    let shared =
        focusforge_gpu::device::shared_device_or_skip().expect("the parent saw a graphics adapter");
    i_slint_backend_testing::init_integration_test_with_system_time();
    let diagnostics = focusforge_diagnostics::init(&diagnostics_options());
    assert!(focusforge_core::timing::timing_enabled());
    let project = PathBuf::from(std::env::var_os(PROJECT).expect("the parent set the project"));
    let stacking = std::env::var(MODE).is_ok_and(|mode| mode == "stacking");
    run_result_click_reference(shared, project, stacking);
    drop(diagnostics);
}

/// Counts the measurement spans (`timing`, `timing_level`, ...) opened in the
/// process, on any thread, and keeps none. The fuse that sets a session up
/// opens spans of its own, which are not measurements.
struct SpanCounter;

static SPANS_OPENED: AtomicUsize = AtomicUsize::new(0);

impl tracing::Subscriber for SpanCounter {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, attributes: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        if attributes.metadata().name().starts_with("timing") {
            SPANS_OPENED.fetch_add(1, Ordering::Relaxed);
        }
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}

    fn event(&self, _: &tracing::Event<'_>) {}

    fn enter(&self, _: &tracing::span::Id) {}

    fn exit(&self, _: &tracing::span::Id) {}
}

#[test]
fn live_stroke_records_nothing_without_a_trace_file() {
    const COUNT_SPANS: &str = "FOCUSFORGE_EDITOR_TRACE_COUNT_SPANS";
    let test = "live_stroke_records_nothing_without_a_trace_file";
    if std::env::var_os(CHILD).is_none() {
        assert!(
            run_child(test, None, &[]),
            "the child with diagnostics and no trace file passes"
        );
        assert!(
            run_child(test, None, &[(COUNT_SPANS, "1")]),
            "the child counting spans passes"
        );
        return;
    }

    i_slint_backend_testing::init_integration_test_with_system_time();
    let stroke = || {
        run_session(Session {
            device: None,
            device_blend: false,
            segments: 5,
            actions: false,
        })
    };
    if std::env::var_os(COUNT_SPANS).is_some() {
        tracing::subscriber::set_global_default(SpanCounter)
            .expect("no subscriber is installed in this process yet");
        stroke();
        assert_eq!(
            SPANS_OPENED.load(Ordering::Relaxed),
            0,
            "a stroke and its release open no span without a trace file"
        );
        return;
    }
    let _diagnostics = focusforge_diagnostics::init(&diagnostics_options());
    assert!(!focusforge_core::timing::timing_enabled());
    assert!(focusforge_core::timing::timing_snapshot().is_none());
    stroke();
    assert!(
        focusforge_core::timing::timing_snapshot().is_none(),
        "a stroke and its release leave accounting off"
    );
}

#[test]
fn editor_state_actions_record_nothing_without_a_trace_file() {
    const COUNT_SPANS: &str = "FOCUSFORGE_EDITOR_TRACE_COUNT_SPANS";
    let test = "editor_state_actions_record_nothing_without_a_trace_file";
    if std::env::var_os(CHILD).is_none() {
        assert!(
            run_child(test, None, &[]),
            "the child with diagnostics and no trace file passes"
        );
        assert!(
            run_child(test, None, &[(COUNT_SPANS, "1")]),
            "the child counting spans passes"
        );
        return;
    }

    i_slint_backend_testing::init_integration_test_with_system_time();
    if std::env::var_os(COUNT_SPANS).is_some() {
        tracing::subscriber::set_global_default(SpanCounter)
            .expect("no subscriber is installed in this process yet");
        run_editor_state(None);
        assert_eq!(
            SPANS_OPENED.load(Ordering::Relaxed),
            0,
            "the editor-state actions open no span without a trace file"
        );
        return;
    }
    let _diagnostics = focusforge_diagnostics::init(&diagnostics_options());
    assert!(!focusforge_core::timing::timing_enabled());
    run_editor_state(None);
    assert!(
        focusforge_core::timing::timing_snapshot().is_none(),
        "the editor-state actions leave accounting off"
    );
}

const HOVER_CASE: &str = "FOCUSFORGE_EDITOR_TRACE_HOVER_CASE";
const HOVER_MOVES: usize = 20;
/// Ticks before the first move, so the window's start-up repaints and polls
/// have passed.
const HOVER_WARMUP_TICKS: u32 = 20;

/// Twenty pointer moves with no button held, 40 ms apart, over the canvas of a
/// window whose controller is in `case` ("stacking", "empty" or "editor").
fn run_hover(case: &str) {
    let name = format!("editor_trace_hover_{case}_{}", std::process::id());
    let app = AppWindow::new().unwrap();
    app.window().set_size(slint::PhysicalSize::new(1440, 900));
    let pane = |x| PaneRect {
        x,
        y: 0.0,
        width: 512.0,
        height: 512.0,
        scale_factor: 1.0,
    };
    let (left, right) = (pane(0.0), pane(520.0));

    let mut opened = common::scratch_controller(&name);
    if case != "empty" {
        common::open_fixture_tab(&mut opened, &name, "mantis-64", 3);
        common::fuse(&mut opened);
    }
    opened.set_pane_geometry(left, right);
    if case == "stacking" {
        // A fuse that lands on the viewed tab opens the editor.
        assert!(opened.set_mode(focusforge_gui::ShellMode::Stacking));
    }
    if case == "editor" {
        common::enter_editor(&mut opened);
        opened.take_session_started();
        opened.take_render_started();
        opened.take_origin_started();
        opened.take_thumbnails_started();
    }
    let controller = Arc::new(Mutex::new(opened));
    let _installed = bridge::install(
        &app,
        controller.clone(),
        common::empty_canvas(),
        Rc::new(RefCell::new(None)),
    );

    let moves = RefCell::new(
        (0..HOVER_MOVES)
            .map(|i| {
                pointer(
                    PointerEventButton::Left,
                    2,
                    right.x + 40.0 + 17.0 * i as f32,
                    60.0 + 11.0 * i as f32,
                )
            })
            .collect::<VecDeque<_>>(),
    );
    let (warmup, tail) = (Cell::new(HOVER_WARMUP_TICKS), Cell::new(0u32));
    let weak = app.as_weak();
    let driver = slint::Timer::default();
    driver.start(slint::TimerMode::Repeated, STEP_INTERVAL, move || {
        let app = weak.upgrade().expect("the window outlives its script");
        if warmup.get() > 0 {
            warmup.set(warmup.get() - 1);
            return;
        }
        let next = moves.borrow_mut().pop_front();
        match next {
            Some(step) => step(&app),
            None => {
                tail.set(tail.get() + 1);
                if tail.get() >= TAIL_TICKS {
                    slint::quit_event_loop().expect("the loop is running");
                }
            }
        }
    });
    let watchdog = slint::Timer::default();
    watchdog.start(
        slint::TimerMode::SingleShot,
        Duration::from_secs(120),
        || panic!("the hover script did not finish"),
    );
    slint::run_event_loop_until_quit().expect("the event loop runs");
    drop((driver, watchdog));
}

/// The input count and the repaints and self-closed inputs that start inside
/// the moves' window: from the first input to one step after the last.
fn hover_window(spans: &[Span]) -> (usize, usize, usize) {
    let inputs: Vec<&Span> = of(spans, "gui_input").collect();
    let (first, last) = (
        inputs.first().expect("the moves were recorded"),
        inputs.last().expect("the moves were recorded"),
    );
    let end = last.end + STEP_INTERVAL.as_micros() as f64;
    let within = |kind: &str| {
        of(spans, kind)
            .filter(|span| span.start >= first.start && span.start < end)
            .count()
    };
    (
        inputs.len(),
        within("gui_repaint"),
        within("gui_input_unchanged"),
    )
}

#[test]
fn hover_repaints_only_in_the_editor() {
    let test = "hover_repaints_only_in_the_editor";
    if std::env::var_os(CHILD).is_none() {
        for (case, repaints_expected) in [("stacking", false), ("empty", false), ("editor", true)] {
            let path = trace_path(&format!("{test}_{case}"));
            assert!(
                run_child(test, Some(&path), &[(HOVER_CASE, case)]),
                "the traced {case} child passes"
            );
            let (inputs, repaints, unchanged) = hover_window(&read_spans(&path));
            assert_eq!(inputs, HOVER_MOVES, "{case}: every move is an input");
            if repaints_expected {
                assert!(repaints >= 1, "{case}: the brush cursor repaints");
            } else {
                assert_eq!(repaints, 0, "{case}: a hover with nothing to show repaints");
                assert_eq!(unchanged, inputs, "{case}: each move closes its own input");
            }
        }
        return;
    }

    i_slint_backend_testing::init_integration_test_with_system_time();
    let _diagnostics = focusforge_diagnostics::init(&diagnostics_options());
    assert!(focusforge_core::timing::timing_enabled());
    let case = std::env::var(HOVER_CASE).expect("the parent names the case");
    run_hover(&case);
}

/// A saved project over `count` copied `mantis-64` frames, with a 4 x 4 px
/// composite and map. Returns the frames' directory and the project's path.
fn sealed_mantis_project(name: &str, count: usize) -> (PathBuf, PathBuf) {
    use focusforge_core::io::{TiffSpec, TiffWriter};
    use focusforge_core::params::ParamValues;
    use focusforge_core::project::{Metrics, SealRequest, seal};
    use focusforge_core::zmap::{ZMapInfo, ZMapWriter};

    let dir = common::tree(name);
    let sources: Vec<PathBuf> = (0..count)
        .map(|i| {
            let file = format!("{i:02}.tif");
            common::copy_frame(&dir, &file, i);
            dir.join(file)
        })
        .collect();
    let staging = common::tree(&format!("{name}_staging"));
    let composite = staging.join("composite.tif");
    let zmap = staging.join("zmap.tif");
    let full = focusforge_core::io::Rect::new(0, 0, 4, 4);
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
    let mut map = ZMapWriter::create(&zmap, ZMapInfo::new(4, 4, count as u32).unwrap()).unwrap();
    map.write_tile(full, &[0u16; 4 * 4]).unwrap();
    map.finish().unwrap();
    let project_path = staging.join("project.ffp");
    seal(SealRequest {
        project_path: &project_path,
        staged_composite: &composite,
        staged_zmap: &zmap,
        sources: &sources,
        algorithm: "laplacian",
        params: &ParamValues::new(),
        align: None,
        registration: focusforge_core::align::Registration::default(),
        composite_description: "staged".to_string(),
        label: None,
        metrics: Metrics::default(),
    })
    .unwrap();
    (dir, project_path)
}

#[test]
fn add_frames_reads_metadata_on_the_worker() {
    let test = "add_frames_reads_metadata_on_the_worker";
    if std::env::var_os(CHILD).is_none() {
        let path = trace_path(test);
        assert!(run_child(test, Some(&path), &[]), "the traced child passes");
        let spans = read_spans(&path);
        let controller_tid = of(&spans, "gui_open_paths")
            .next()
            .expect("the opens reach the trace")
            .tid;
        let reads: Vec<u64> = of(&spans, "gui_image_metadata")
            .map(|read| read.tid)
            .collect();
        assert!(
            reads.len() >= 4,
            "two opens, the add and the locate each read metadata: {reads:?}"
        );
        assert!(
            reads.iter().all(|tid| *tid != controller_tid),
            "every metadata read runs off the controller thread {controller_tid}: {reads:?}"
        );
        return;
    }

    let diagnostics = focusforge_diagnostics::init(&diagnostics_options());
    let mut controller = AppController::new();
    common::open_frames_from(&mut controller, "mantis-64", "editor_trace_add_meta", 3);
    let extra = common::tree("editor_trace_add_meta_extra");
    for (name, when) in [
        ("03.tif", "2026:08:29 18:42:41"),
        ("04.tif", "2026:08:29 18:42:43"),
    ] {
        focusforge_core::io::test_frames::write_frame_with_capture_time(
            &extra.join(name),
            8,
            4,
            Some(when),
        )
        .unwrap();
    }
    common::add_and_settle(
        &mut controller,
        &[extra.join("03.tif"), extra.join("04.tif")],
    )
    .expect("two TIFF frames join a TIFF tab");
    assert_eq!(controller.images_panel().rows.len(), 5, "the add applied");

    // A locate needs a saved project, whose add would wait behind the
    // re-fuse warning, so it runs on a second tab.
    let (_, project) = sealed_mantis_project("editor_trace_locate_meta", 3);
    assert!(matches!(
        common::open_and_settle(&mut controller, &[project]),
        focusforge_gui::OpenOutcome::Opened(_)
    ));
    let moved = common::tree("editor_trace_locate_meta_moved");
    for i in 0..3 {
        common::copy_frame(&moved, &format!("{i:02}.tif"), i);
    }
    let id = controller
        .tab_id_at(1)
        .expect("the saved project has a tab");
    common::locate_and_settle(
        &mut controller,
        focusforge_gui::entry::LocateTarget::Tab(id),
        moved,
    );
    assert!(
        controller.last_refusal().is_none(),
        "the moved folder verifies"
    );
    drop(diagnostics);
}

#[test]
fn settle_open_reads_no_frame_geometry() {
    let test = "settle_open_reads_no_frame_geometry";
    if std::env::var_os(CHILD).is_none() {
        let path = trace_path(test);
        assert!(run_child(test, Some(&path), &[]), "the traced child passes");
        let spans = read_spans(&path);
        let controller_tid = of(&spans, "gui_open_paths")
            .next()
            .expect("the opens reach the trace")
            .tid;
        assert!(
            of(&spans, "frame_set_open").next().is_some(),
            "frame-set opens reach the trace"
        );
        let settles: Vec<&Span> = of(&spans, "gui_settle_open").collect();
        assert!(settles.len() >= 4, "every open settles: {}", settles.len());
        for settle in &settles {
            assert!(
                !contains(&spans, settle, "frame_set_open"),
                "a settle at {} opens no frame set",
                settle.start
            );
        }
        let reads: Vec<&Span> = of(&spans, "gui_image_metadata").collect();
        let [.., a, b] = reads[..] else {
            panic!("the two-stack open reads metadata twice");
        };
        assert!(
            a.tid != b.tid && a.tid != controller_tid && b.tid != controller_tid,
            "the two stacks read on two worker threads: {} {} (controller {controller_tid})",
            a.tid,
            b.tid
        );
        return;
    }

    use focusforge_gui::entry::{GuiProject, tab_image_size, tab_stack_context};
    let diagnostics = focusforge_diagnostics::init(&diagnostics_options());
    let reads = || {
        focusforge_core::timing::timing_snapshot()
            .expect("trace accounting is enabled")
            .metadata_reads
    };
    let mut controller = AppController::new();

    let before = reads();
    let mantis = common::open_frames_from(&mut controller, "mantis-64", "editor_trace_geometry", 3);
    assert_eq!(
        reads() - before,
        0,
        "a folder open reads no capture time again"
    );
    let raw = common::tree("editor_trace_geometry_rw2");
    std::fs::copy(
        common::workspace_root().join("fixtures/panasonic-lx7-rw2/frame.rw2"),
        raw.join("frame.rw2"),
    )
    .unwrap();
    assert!(matches!(
        common::open_and_settle(&mut controller, std::slice::from_ref(&raw)),
        focusforge_gui::OpenOutcome::Opened(_)
    ));
    let frames: Vec<PathBuf> = (0..3).map(|i| mantis.join(format!("{i:02}.tif"))).collect();
    let before = reads();
    assert!(matches!(
        common::open_and_settle(&mut controller, &frames),
        focusforge_gui::OpenOutcome::Opened(_)
    ));
    assert_eq!(
        reads() - before,
        3,
        "a multi-file drop reads each frame once"
    );

    let groups = [
        (mantis.clone(), frames.clone()),
        (raw.clone(), vec![raw.join("frame.rw2")]),
        (mantis.clone(), frames.clone()),
    ];
    for (index, (dir, group_frames)) in groups.into_iter().enumerate() {
        let project = GuiProject::Unsaved(focusforge_core::io::one_group(&dir, group_frames));
        assert_eq!(
            controller.tab_geometry_for_test(index),
            (tab_stack_context(&project), tab_image_size(&project)),
            "tab {index} holds the geometry its first frame reads"
        );
    }

    // A replacement raises the duplicate question; its "new project"
    // answer builds a tab without a load result.
    let duplicate = common::tree("editor_trace_geometry_duplicate");
    common::copy_frame(&duplicate, "dup.tif", 1);
    common::add_and_settle(&mut controller, &[duplicate.join("dup.tif")])
        .expect("a TIFF frame joins a TIFF tab");
    assert!(controller.new_project_instead(), "the copy opens");
    let copy = controller.project_tabs().len() - 1;
    let copy_frames: Vec<PathBuf> = controller
        .images_panel()
        .rows
        .iter()
        .filter(|row| row.frame.is_some())
        .map(|row| row.path.clone())
        .collect();
    let project = GuiProject::Unsaved(focusforge_core::io::one_group(&mantis, copy_frames));
    assert_eq!(
        controller.tab_geometry_for_test(copy),
        (tab_stack_context(&project), tab_image_size(&project)),
        "a tab built without a load result reads the same geometry"
    );

    let two_stacks = common::workspace_root().join("fixtures/open-two-stacks");
    assert!(matches!(
        common::open_and_settle(&mut controller, &[two_stacks]),
        focusforge_gui::OpenOutcome::Question(..)
    ));
    assert!(matches!(
        common::answer_and_settle(&mut controller, focusforge_gui::OpenAs::NProjects),
        focusforge_gui::OpenOutcome::Opened(_)
    ));
    assert_eq!(
        focusforge_core::timing::timing_snapshot()
            .expect("trace accounting is enabled")
            .exhausted,
        0,
        "every span was admitted"
    );
    drop(diagnostics);
}
