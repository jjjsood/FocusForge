// SPDX-License-Identifier: GPL-3.0-or-later
//! The simulated rig against the capture contracts. Timed motion runs in real
//! time, so assertions are lower bounds and orderings only.

use std::fs;
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use focusforge_capture::simulator::{
    DEFOCUS_LEVELS, Fault, SimulatedRig, SimulatorConfig, connect,
};
use focusforge_capture::{
    Axis, AxisCapabilities, CaptureError, ErrorKind, FrameSourceCapabilities, Provenance,
    TriggerCapabilities,
};
use focusforge_core::fuse::LiveDepthMap;
use focusforge_core::host;
use focusforge_core::io::open_frame_set;
use focusforge_core::params::{self, ParamValues};
use focusforge_core::registry;
use focusforge_core::tile::HostBudget;
use focusforge_core::tile::plan::DEFAULT_TILE_SIZE;
use tempfile::TempDir;

const FAST: u64 = 20_000_000; // 20 mm/s

fn frames_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/mantis-512/frames")
}

fn config(capture: &TempDir) -> SimulatorConfig {
    let mut c = SimulatorConfig::new(frames_dir(), capture.path().join("capture"));
    c.axis.travel_nm = Some((0, 10_000_000));
    c
}

fn rig(c: SimulatorConfig) -> SimulatedRig {
    connect(c).expect("simulator connects")
}

fn kind<T: std::fmt::Debug>(r: Result<T, CaptureError>) -> ErrorKind {
    r.expect_err("call fails").kind
}

#[test]
fn axis_arrives_at_target_in_both_directions_instant_and_timed() {
    for speed in [None, Some((FAST, FAST))] {
        let dir = TempDir::new().unwrap();
        let mut c = config(&dir);
        c.axis.speed_range_nm_per_s = speed;
        c.command_latency = Duration::from_millis(5);
        let r = rig(c);
        let axis = r.axis();
        for target in [400_000, 100_000, 600_000, 0] {
            let from = axis.position().unwrap();
            let t0 = Instant::now();
            axis.move_to(target).unwrap();
            let took = t0.elapsed();
            assert_eq!(axis.position().unwrap(), target);
            let mut floor = Duration::from_millis(5);
            if let Some((_, v)) = speed {
                floor += Duration::from_secs_f64(from.abs_diff(target) as f64 / v as f64);
            }
            assert!(took >= floor, "{took:?} < {floor:?} for {from} -> {target}");
        }
    }
}

#[test]
fn axis_carriage_lags_by_slack_after_reversal_without_backlash() {
    let dir = TempDir::new().unwrap();
    let mut c = config(&dir);
    c.slack_nm = 300;
    let r = rig(c);
    let axis = r.axis();
    axis.move_to(5_000).unwrap();
    assert_eq!(r.carriage_nm(), 5_000, "first direction has no slack");
    axis.move_to(2_000).unwrap();
    assert_eq!(axis.position().unwrap(), 2_000);
    assert_eq!(
        r.carriage_nm(),
        2_300,
        "reversed down: carriage stays above"
    );
    axis.move_to(1_000).unwrap();
    assert_eq!(
        r.carriage_nm(),
        1_300,
        "slack persists in the same direction"
    );
    axis.move_to(4_000).unwrap();
    assert_eq!(axis.position().unwrap(), 4_000);
    assert_eq!(r.carriage_nm(), 3_700, "reversed up: carriage stays below");
}

#[test]
fn axis_carriage_equals_target_when_the_device_compensates_backlash() {
    let dir = TempDir::new().unwrap();
    let mut c = config(&dir);
    c.slack_nm = 300;
    c.axis.backlash_nm = Some(300);
    let r = rig(c);
    let axis = r.axis();
    for target in [5_000, 2_000, 4_000] {
        axis.move_to(target).unwrap();
        assert_eq!(axis.position().unwrap(), target);
        assert_eq!(r.carriage_nm(), target);
    }
}

#[test]
fn stop_from_another_thread_ends_a_timed_move() {
    let dir = TempDir::new().unwrap();
    let mut c = config(&dir);
    c.axis.speed_range_nm_per_s = Some((1_000_000, 1_000_000)); // 1 mm/s
    let r = rig(c);
    let axis: Arc<dyn Axis> = r.axis();
    let stopper = {
        let axis = Arc::clone(&axis);
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(60));
            axis.stop().unwrap();
        })
    };
    let e = axis.move_to(1_000_000).expect_err("move is stopped");
    stopper.join().unwrap();
    assert_eq!(e.kind, ErrorKind::Stopped);
    let at = axis.position().unwrap();
    assert!(0 < at && at < 1_000_000, "stopped at {at}");
    thread::sleep(Duration::from_millis(30));
    assert_eq!(axis.position().unwrap(), at);
}

#[test]
fn stop_on_an_idle_axis_changes_nothing() {
    let dir = TempDir::new().unwrap();
    let r = rig(config(&dir));
    let axis = r.axis();
    axis.move_to(700).unwrap();
    axis.stop().unwrap();
    assert_eq!(axis.position().unwrap(), 700);
    axis.move_to(900).unwrap();
    assert_eq!(axis.position().unwrap(), 900);
}

#[test]
fn capabilities_are_the_configured_ones_and_differences_show() {
    let dir = TempDir::new().unwrap();
    let mut a = config(&dir);
    a.axis.provenance = Provenance::Read;
    a.axis.speed_range_nm_per_s = Some((100, 5_000));
    a.trigger.exposure_end_known = true;
    a.frame_source.reports_capture_time = true;
    let ra = rig(a.clone());
    assert_eq!(ra.axis().capabilities(), a.axis);
    assert_eq!(ra.trigger().capabilities(), a.trigger);
    assert_eq!(ra.frame_source().capabilities(), a.frame_source);

    let mut b = a.clone();
    b.axis.provenance = Provenance::Counted;
    b.axis.speed_range_nm_per_s = None;
    b.trigger.exposure_end_known = false;
    let rb = rig(b);
    assert_ne!(ra.axis().capabilities(), rb.axis().capabilities());
    assert_eq!(rb.axis().capabilities().provenance, Provenance::Counted);
    assert_eq!(rb.axis().capabilities().speed_range_nm_per_s, None);
    assert!(!rb.trigger().capabilities().exposure_end_known);
}

#[test]
fn capabilities_default_to_not_reported() {
    let axis = AxisCapabilities::default();
    assert_eq!(axis.resolution_pm, None);
    assert_eq!(axis.min_step_nm, None);
    assert_eq!(axis.speed_range_nm_per_s, None);
    assert_eq!(axis.backlash_nm, None);
    assert_eq!(axis.travel_nm, None);
    assert!(!axis.burst);
    let trigger = TriggerCapabilities::default();
    assert_eq!(trigger.min_interval, None);
    assert!(!trigger.exposure_end_known);
    assert_eq!(
        FrameSourceCapabilities::default(),
        FrameSourceCapabilities {
            reports_capture_time: false,
            can_request_capture: false
        }
    );
}

fn fixture_bytes(index: usize) -> Vec<u8> {
    fs::read(frames_dir().join(format!("{index:02}.tif"))).unwrap()
}

#[test]
fn frame_source_copies_the_nearest_frame_once_in_fire_order() {
    const START: i64 = 2_500_000;
    const STEP: i64 = 700_000;
    for reports_time in [false, true] {
        let dir = TempDir::new().unwrap();
        let mut c = config(&dir);
        c.sweep_start_nm = START;
        c.sweep_step_nm = NonZeroU64::new(STEP as u64).unwrap();
        c.frame_source.reports_capture_time = reports_time;
        let r = rig(c);
        let (axis, trigger, source) = (r.axis(), r.trigger(), r.frame_source());
        source.start().unwrap();
        // On sweep points and between them, in both directions.
        let stops = [
            (0, START),
            (3, START + 3 * STEP),
            (3, START + 3 * STEP + 200_000),
            (4, START + 3 * STEP + 500_000),
            (1, START + STEP - 100_000),
            (7, START + 7 * STEP),
            (2, START + 2 * STEP + 300_000),
        ];
        for (_, at) in stops {
            axis.move_to(at).unwrap();
            trigger.fire().unwrap();
        }
        let mut seen = Vec::new();
        for (index, _) in stops {
            let frame = source.next_frame(Duration::from_secs(5)).unwrap();
            assert_eq!(frame.captured_at.is_some(), reports_time);
            assert_eq!(fs::read(&frame.path).unwrap(), fixture_bytes(index));
            assert!(frame.path.starts_with(dir.path()));
            assert!(!seen.contains(&frame.path), "delivered twice");
            seen.push(frame.path);
        }
        assert_eq!(
            kind(source.next_frame(Duration::from_millis(30))),
            ErrorKind::NoFrameArrived
        );
    }
}

#[test]
fn frame_source_stop_wakes_a_blocked_reader() {
    let dir = TempDir::new().unwrap();
    let r = rig(config(&dir));
    let source = r.frame_source();
    source.start().unwrap();
    let waiter = {
        let source = Arc::clone(&source);
        thread::spawn(move || source.next_frame(Duration::from_secs(30)))
    };
    thread::sleep(Duration::from_millis(40));
    source.stop().unwrap();
    assert_eq!(kind(waiter.join().unwrap()), ErrorKind::Stopped);
}

#[test]
fn error_kinds_display_the_adr_names() {
    let names = [
        (ErrorKind::NotConnected, "not connected"),
        (ErrorKind::Timeout, "timeout"),
        (ErrorKind::RefusedMove, "refused move"),
        (ErrorKind::OutOfTravel, "out of travel"),
        (ErrorKind::TriggerFailed, "trigger failed"),
        (ErrorKind::NoFrameArrived, "no frame arrived"),
        (ErrorKind::Stopped, "stopped"),
        (ErrorKind::Unsupported, "unsupported"),
    ];
    for (k, name) in names {
        assert_eq!(k.to_string(), name);
    }
}

#[test]
fn error_move_outside_the_limits_is_out_of_travel_and_keeps_the_position() {
    let dir = TempDir::new().unwrap();
    let r = rig(config(&dir));
    let axis = r.axis();
    axis.move_to(1_000).unwrap();
    assert_eq!(kind(axis.move_to(-1)), ErrorKind::OutOfTravel);
    assert_eq!(kind(axis.move_to(10_000_001)), ErrorKind::OutOfTravel);
    assert_eq!(axis.position().unwrap(), 1_000);
}

#[test]
fn error_armed_refusal_is_one_shot() {
    let dir = TempDir::new().unwrap();
    let r = rig(config(&dir));
    let axis = r.axis();
    axis.move_to(1_000).unwrap();
    r.inject(Fault::RefuseMove);
    assert_eq!(kind(axis.move_to(2_000)), ErrorKind::RefusedMove);
    assert_eq!(axis.position().unwrap(), 1_000);
    axis.move_to(2_000).unwrap();
    assert_eq!(axis.position().unwrap(), 2_000);
}

#[test]
fn error_misfire_on_an_exposure_end_known_trigger_is_trigger_failed() {
    let dir = TempDir::new().unwrap();
    let mut c = config(&dir);
    c.trigger.exposure_end_known = true;
    let r = rig(c);
    let (trigger, source) = (r.trigger(), r.frame_source());
    source.start().unwrap();
    r.inject(Fault::Misfire);
    assert_eq!(kind(trigger.fire()), ErrorKind::TriggerFailed);
    assert_eq!(
        kind(source.next_frame(Duration::from_millis(30))),
        ErrorKind::NoFrameArrived
    );
    trigger.fire().unwrap();
    source.next_frame(Duration::from_secs(5)).unwrap();
}

#[test]
fn error_misfire_on_a_request_only_trigger_shows_as_no_frame() {
    let dir = TempDir::new().unwrap();
    let r = rig(config(&dir));
    let (trigger, source) = (r.trigger(), r.frame_source());
    source.start().unwrap();
    r.inject(Fault::Misfire);
    trigger.fire().unwrap();
    assert_eq!(
        kind(source.next_frame(Duration::from_millis(30))),
        ErrorKind::NoFrameArrived
    );
    assert_eq!(fs::read_dir(dir.path().join("capture")).unwrap().count(), 0);
}

#[test]
fn error_disconnect_is_sticky_on_every_call() {
    let dir = TempDir::new().unwrap();
    let r = rig(config(&dir));
    let (axis, trigger, source) = (r.axis(), r.trigger(), r.frame_source());
    axis.move_to(1_000).unwrap();
    r.inject(Fault::Disconnect);
    assert_eq!(kind(axis.move_to(2_000)), ErrorKind::NotConnected);
    assert_eq!(kind(axis.position()), ErrorKind::NotConnected);
    assert_eq!(kind(axis.stop()), ErrorKind::NotConnected);
    assert_eq!(kind(trigger.fire()), ErrorKind::NotConnected);
    assert_eq!(kind(source.start()), ErrorKind::NotConnected);
    assert_eq!(kind(source.stop()), ErrorKind::NotConnected);
    assert_eq!(
        kind(source.next_frame(Duration::from_millis(10))),
        ErrorKind::NotConnected
    );
    // A rebuilt rig is connected again.
    let again = rig(config(&dir));
    again.axis().move_to(1_000).unwrap();
}

#[test]
fn error_connect_fails_not_connected_without_frames_or_capture_folder() {
    let dir = TempDir::new().unwrap();

    let mut missing = config(&dir);
    missing.frames_dir = dir.path().join("absent");
    assert_eq!(kind(connect(missing)), ErrorKind::NotConnected);

    let empty = dir.path().join("empty");
    fs::create_dir(&empty).unwrap();
    fs::write(empty.join("notes.txt"), b"x").unwrap();
    let mut no_frames = config(&dir);
    no_frames.frames_dir = empty;
    assert_eq!(kind(connect(no_frames)), ErrorKind::NotConnected);

    let file = dir.path().join("regular-file");
    fs::write(&file, b"x").unwrap();
    let mut blocked = config(&dir);
    blocked.capture_dir = file.join("capture");
    assert_eq!(kind(connect(blocked)), ErrorKind::NotConnected);
}

/// Mean focus score per 64 px cell of a frame file.
fn cell_scores(path: &Path) -> Vec<f32> {
    let budget = HostBudget::host_derived(&host::snapshot());
    let algorithm = registry::find_stack("depth-map").expect("depth-map is registered");
    let resolved = params::resolve_in(
        algorithm.params(),
        &ParamValues::new(),
        None,
        &host::snapshot(),
    )
    .expect("default settings resolve");
    let values = params::resolved_values(&resolved);
    let opened = open_frame_set(&[path.to_path_buf()], budget).expect("frame opens");
    let (width, height) = opened.reader.dimensions();
    let mut live = LiveDepthMap::new(
        width,
        height,
        opened.reader.frame(0).samples_per_pixel,
        &values,
        DEFAULT_TILE_SIZE,
    )
    .expect("live stack");
    live.fold(opened.reader.as_ref(), 0)
        .expect("fold")
        .cell_scores
}

#[test]
fn simulator_defocuses_outside_the_replayed_span() {
    const START: i64 = 0;
    const STEP: i64 = 300_000;
    const FRAMES: i64 = 8;
    let levels = i64::from(DEFOCUS_LEVELS);
    // (carriage position at the span's edge, direction away from the frames, nearest frame)
    for (edge, away, nearest) in [(START, -1, 0), (START + (FRAMES - 1) * STEP, 1, FRAMES - 1)] {
        let dir = TempDir::new().unwrap();
        let mut c = config(&dir);
        c.axis.travel_nm = Some((-5_000_000, 10_000_000));
        c.sweep_start_nm = START;
        c.sweep_step_nm = NonZeroU64::new(STEP as u64).unwrap();
        let r = rig(c);
        let (axis, trigger, source) = (r.axis(), r.trigger(), r.frame_source());
        source.start().unwrap();
        let mut shot = Vec::new();
        for k in [0, 1, 2, levels, levels + 2] {
            axis.move_to(edge + away * k * STEP).unwrap();
            trigger.fire().unwrap();
            shot.push(source.next_frame(Duration::from_secs(5)).unwrap().path);
        }
        assert_eq!(
            fs::read(&shot[0]).unwrap(),
            fixture_bytes(nearest as usize),
            "inside the span the source frame is copied"
        );
        let scores: Vec<Vec<f32>> = shot.iter().map(|p| cell_scores(p)).collect();
        for (nearer, farther) in [(0, 1), (1, 2)] {
            for (cell, (a, b)) in scores[nearer].iter().zip(&scores[farther]).enumerate() {
                assert!(b < a, "cell {cell}: {b} not below {a} (side {away})");
            }
        }
        assert_eq!(
            fs::read(&shot[3]).unwrap(),
            fs::read(&shot[4]).unwrap(),
            "frames {levels} or more steps out are alike"
        );
    }
}
