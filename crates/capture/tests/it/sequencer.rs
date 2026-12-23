// SPDX-License-Identifier: GPL-3.0-only
//! The sequencer on the simulated rig, driven through a recording wrapper
//! that implements the three contracts itself. Timed behaviour runs in real
//! time, so timestamp assertions are lower bounds and orderings.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::thread::{self, ThreadId};
use std::time::{Duration, Instant, SystemTime};

use focusforge_capture::folder_watch::Rejected;
use focusforge_capture::reshoot::{self as closed_loop, Outcome, ReshootError};
use focusforge_capture::run_folder::{PLAN_FILE, unfinished_runs};
use focusforge_capture::second_axis::{self, Plan, PlanError, SecondAxisError, Stack};
use focusforge_capture::sequencer::{
    Event, InvalidRun, Rig, RunControl, SEQUENCER_PARAMS, SequenceError, Settings, Start,
    positions, reshoot, run, validate,
};
use focusforge_capture::simulator::{Fault, SimulatedRig, SimulatorConfig, connect};
use focusforge_capture::{
    Axis, AxisCapabilities, AxisUnit, CaptureError, ErrorKind, Frame, FrameSource,
    FrameSourceCapabilities, Trigger, TriggerCapabilities,
};
use focusforge_core::host;
use focusforge_core::params::{ParamValue, ParamValues, resolve_in, resolved_values};
use focusforge_core::project::capture_log::{self, CAPTURE_LOG, CaptureLog};
use tempfile::TempDir;

const MM: i64 = 1_000_000;

#[derive(Debug, Clone, PartialEq, Eq)]
enum Call {
    MoveStart(i64),
    MoveEnd(i64),
    Stop(ThreadId),
    Fire,
    FrameWaitStart,
    FrameWaitEnd,
    SecondMoveStart(i64),
    SecondMoveEnd(i64),
    SecondStop,
}

type Calls = Arc<Mutex<Vec<(Instant, Call)>>>;

/// Implements all three contracts over the simulator's handles and records
/// every call with its time.
#[derive(Clone)]
struct Recorder {
    axis: Arc<dyn Axis>,
    trigger: Arc<dyn Trigger>,
    frames: Arc<dyn FrameSource>,
    second: Option<Arc<dyn Axis>>,
    calls: Calls,
}

/// The second axis of a two-axis simulator, recording its moves and stops.
struct SecondRecorder {
    axis: Arc<dyn Axis>,
    calls: Calls,
}

impl Axis for SecondRecorder {
    fn capabilities(&self) -> AxisCapabilities {
        self.axis.capabilities()
    }
    fn move_to(&self, target_nm: i64) -> Result<(), CaptureError> {
        let note = |call| self.calls.lock().unwrap().push((Instant::now(), call));
        note(Call::SecondMoveStart(target_nm));
        let result = self.axis.move_to(target_nm);
        note(Call::SecondMoveEnd(target_nm));
        result
    }
    fn position(&self) -> Result<i64, CaptureError> {
        self.axis.position()
    }
    fn stop(&self) -> Result<(), CaptureError> {
        self.calls
            .lock()
            .unwrap()
            .push((Instant::now(), Call::SecondStop));
        self.axis.stop()
    }
}

impl Recorder {
    fn new(rig: &SimulatedRig) -> Self {
        let calls = Calls::default();
        Self {
            axis: rig.axis(),
            trigger: rig.trigger(),
            frames: rig.frame_source(),
            second: rig.second_axis().map(|axis| {
                Arc::new(SecondRecorder {
                    axis,
                    calls: calls.clone(),
                }) as Arc<dyn Axis>
            }),
            calls,
        }
    }

    fn note(&self, call: Call) {
        self.calls.lock().unwrap().push((Instant::now(), call));
    }

    fn calls(&self) -> Vec<(Instant, Call)> {
        self.calls.lock().unwrap().clone()
    }

    fn rig(&self, with_frames: bool) -> Rig {
        Rig {
            axis: Arc::new(self.clone()),
            trigger: Arc::new(self.clone()),
            frames: with_frames.then(|| Arc::new(self.clone()) as Arc<dyn FrameSource>),
            second_axis: self.second.clone(),
        }
    }
}

impl Axis for Recorder {
    fn capabilities(&self) -> AxisCapabilities {
        self.axis.capabilities()
    }
    fn move_to(&self, target_nm: i64) -> Result<(), CaptureError> {
        self.note(Call::MoveStart(target_nm));
        let result = self.axis.move_to(target_nm);
        self.note(Call::MoveEnd(target_nm));
        result
    }
    fn position(&self) -> Result<i64, CaptureError> {
        self.axis.position()
    }
    fn stop(&self) -> Result<(), CaptureError> {
        self.note(Call::Stop(thread::current().id()));
        self.axis.stop()
    }
}

impl Trigger for Recorder {
    fn capabilities(&self) -> TriggerCapabilities {
        self.trigger.capabilities()
    }
    fn fire(&self) -> Result<(), CaptureError> {
        self.note(Call::Fire);
        self.trigger.fire()
    }
}

impl FrameSource for Recorder {
    fn capabilities(&self) -> FrameSourceCapabilities {
        self.frames.capabilities()
    }
    fn start(&self) -> Result<(), CaptureError> {
        self.frames.start()
    }
    fn stop(&self) -> Result<(), CaptureError> {
        self.frames.stop()
    }
    fn next_frame(&self, timeout: Duration) -> Result<Frame, CaptureError> {
        self.note(Call::FrameWaitStart);
        let result = self.frames.next_frame(timeout);
        self.note(Call::FrameWaitEnd);
        result
    }
}

fn frames_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/mantis-512/frames")
}

fn config(dir: &TempDir) -> SimulatorConfig {
    let mut c = SimulatorConfig::new(frames_dir(), dir.path().join("out"));
    c.axis.travel_nm = Some((-10 * MM, 100 * MM));
    c.axis.min_step_nm = Some(1_000);
    c.sweep_start_nm = 0;
    c.sweep_step_nm = std::num::NonZeroU64::new(300_000).unwrap();
    c
}

fn connected(c: SimulatorConfig) -> (SimulatedRig, Recorder) {
    let rig = connect(c).expect("simulator connects");
    let recorder = Recorder::new(&rig);
    (rig, recorder)
}

fn settings(settle_ms: u64, prerun_nm: u64) -> Settings {
    Settings {
        settle: Duration::from_millis(settle_ms),
        prerun_nm,
        post_shot: Duration::ZERO,
        frame_timeout: Duration::from_secs(5),
    }
}

fn out(dir: &TempDir) -> PathBuf {
    dir.path().join("out")
}

fn read_log(dir: &TempDir) -> CaptureLog {
    capture_log::read(&out(dir).join(CAPTURE_LOG)).expect("the log parses")
}

/// Stops the run when a test panics, so a scoped run thread cannot block the join.
struct StopOnDrop<'a>(&'a RunControl);

impl Drop for StopOnDrop<'_> {
    fn drop(&mut self) {
        let _ = self.0.stop();
    }
}

fn control(recorder: &Recorder) -> RunControl {
    RunControl::for_rig(&recorder.rig(false))
}

fn run_plain(
    recorder: &Recorder,
    with_frames: bool,
    targets: &[i64],
    s: &Settings,
    dir: &TempDir,
) -> Result<focusforge_capture::sequencer::Summary, SequenceError> {
    run(
        &recorder.rig(with_frames),
        targets,
        s,
        &out(dir),
        false,
        &control(recorder),
        |_| {},
    )
}

/// Move targets in call order.
fn moves(calls: &[(Instant, Call)]) -> Vec<i64> {
    calls
        .iter()
        .filter_map(|(_, c)| match c {
            Call::MoveStart(t) => Some(*t),
            _ => None,
        })
        .collect()
}

#[test]
fn sequencer_backlash_prerun() {
    let prerun = 500_000u64;
    let lists: Vec<(&str, Vec<i64>)> = vec![
        ("ascending", positions(0, 2 * MM, 300_000).unwrap()),
        ("descending", positions(2 * MM, 0, 300_000).unwrap()),
        ("negative start", positions(-2 * MM, -MM, 250_000).unwrap()),
        ("one target", vec![MM]),
        ("zigzag", vec![0, 2 * MM, MM, 3 * MM]),
    ];
    for (name, targets) in lists {
        let dir = TempDir::new().unwrap();
        let (_rig, rec) = connected(config(&dir));
        run_plain(&rec, false, &targets, &settings(0, prerun), &dir).unwrap();
        let calls = rec.calls();
        let dir_sign = if targets.last() < targets.first() {
            -1
        } else {
            1
        };
        // The move that precedes each fire is that shot's target.
        let shot_moves: Vec<i64> = calls
            .iter()
            .enumerate()
            .filter(|(_, (_, c))| *c == Call::Fire)
            .map(|(i, _)| {
                calls[..i]
                    .iter()
                    .rev()
                    .find_map(|(_, c)| match c {
                        Call::MoveEnd(t) => Some(*t),
                        _ => None,
                    })
                    .expect("a move before the fire")
            })
            .collect();
        assert_eq!(shot_moves, targets, "{name}: one shot move per target");
        // Every move onto a target comes from the run's side.
        let sequence = moves(&calls);
        for pair in sequence.windows(2) {
            if targets.contains(&pair[1]) {
                assert!(
                    (pair[1] - pair[0]) * dir_sign >= 0,
                    "{name}: {} -> {} approaches against the run",
                    pair[0],
                    pair[1]
                );
            }
        }
        let first = targets[0];
        let overshoot = first - dir_sign * prerun as i64;
        assert_eq!(sequence[0], overshoot, "{name}: prerun point first");
        assert_eq!(sequence[1], first, "{name}: then the first target");
        assert!(
            (sequence[0] - first) * dir_sign <= -(prerun as i64),
            "{name}: passes beyond the first target by the prerun"
        );
    }
}

#[test]
fn sequencer_backlash_prerun_is_skipped_when_the_axis_compensates() {
    let dir = TempDir::new().unwrap();
    let mut c = config(&dir);
    c.axis.backlash_nm = Some(2_000);
    let (_rig, rec) = connected(c);
    let targets = positions(0, MM, 250_000).unwrap();
    run_plain(&rec, false, &targets, &settings(0, 500_000), &dir).unwrap();
    assert_eq!(moves(&rec.calls()), targets);
}

#[test]
fn sequencer_settle_defaults_are_the_documented_values() {
    let resolved = resolve_in(
        &SEQUENCER_PARAMS,
        &ParamValues::new(),
        None,
        &host::snapshot(),
    )
    .expect("defaults resolve");
    let s = Settings::from_values(&resolved_values(&resolved));
    assert_eq!(s.settle, Duration::from_secs(1));
    assert_eq!(s.prerun_nm, 500_000);
    assert_eq!(s.post_shot, Duration::from_secs(1));
    assert_eq!(s.frame_timeout, Duration::from_secs(30));
    let mut set = ParamValues::new();
    set.insert("settle_s".to_string(), ParamValue::Float(0.25));
    let resolved = resolve_in(&SEQUENCER_PARAMS, &set, None, &host::snapshot()).unwrap();
    assert_eq!(
        Settings::from_values(&resolved_values(&resolved)).settle,
        Duration::from_millis(250)
    );
}

#[test]
fn sequencer_settle() {
    for settle_ms in [0u64, 50] {
        let dir = TempDir::new().unwrap();
        let (_rig, rec) = connected(config(&dir));
        let targets = positions(0, MM, 500_000).unwrap();
        run_plain(&rec, false, &targets, &settings(settle_ms, 0), &dir).unwrap();
        let calls = rec.calls();
        let mut moved = None;
        let mut fires = 0;
        for (at, call) in &calls {
            match call {
                Call::MoveEnd(_) => moved = Some(*at),
                Call::Fire => {
                    fires += 1;
                    let waited = at.duration_since(moved.expect("a move before the fire"));
                    assert!(
                        waited >= Duration::from_millis(settle_ms),
                        "settle {settle_ms} ms, fired after {waited:?}"
                    );
                }
                _ => {}
            }
        }
        assert_eq!(fires, targets.len());
    }
}

#[test]
fn sequencer_settle_respects_the_trigger_minimum_interval() {
    let dir = TempDir::new().unwrap();
    let mut c = config(&dir);
    c.trigger.min_interval = Some(Duration::from_millis(120));
    let (_rig, rec) = connected(c);
    let targets = positions(0, MM, 250_000).unwrap();
    run_plain(&rec, false, &targets, &settings(0, 0), &dir).unwrap();
    let fires: Vec<Instant> = rec
        .calls()
        .iter()
        .filter(|(_, c)| *c == Call::Fire)
        .map(|(t, _)| *t)
        .collect();
    assert_eq!(fires.len(), targets.len());
    for pair in fires.windows(2) {
        let gap = pair[1].duration_since(pair[0]);
        assert!(gap >= Duration::from_millis(120), "fires {gap:?} apart");
    }
}

#[test]
fn sequencer_shot_complete() {
    // With a frame source the next move starts after the previous frame arrived.
    let dir = TempDir::new().unwrap();
    let mut c = config(&dir);
    c.trigger.exposure_end_known = true;
    c.exposure = Duration::from_millis(30);
    let (_rig, rec) = connected(c);
    let targets = positions(0, MM, 500_000).unwrap();
    run_plain(&rec, true, &targets, &settings(0, 0), &dir).unwrap();
    let calls = rec.calls();
    for (i, (_, call)) in calls.iter().enumerate() {
        if *call == Call::Fire {
            let rest = &calls[i + 1..];
            let wait_end = rest
                .iter()
                .position(|(_, c)| *c == Call::FrameWaitEnd)
                .expect("the shot's frame was collected");
            let next_move = rest
                .iter()
                .position(|(_, c)| matches!(c, Call::MoveStart(_)));
            assert!(
                next_move.is_none_or(|m| m > wait_end),
                "a move started before the frame arrived"
            );
        }
    }

    // Without one the next move waits out the post-shot wait.
    let dir = TempDir::new().unwrap();
    let (_rig, rec) = connected(config(&dir));
    let mut s = settings(0, 0);
    s.post_shot = Duration::from_millis(80);
    run_plain(&rec, false, &targets, &s, &dir).unwrap();
    let calls = rec.calls();
    let mut fired = None;
    for (at, call) in &calls {
        match call {
            Call::Fire => fired = Some(*at),
            Call::MoveStart(_) => {
                if let Some(f) = fired.take() {
                    assert!(at.duration_since(f) >= Duration::from_millis(80));
                }
            }
            _ => {}
        }
    }
    assert!(fired.is_some(), "the last shot fired");
}

#[test]
fn sequencer_position_log() {
    let dir = TempDir::new().unwrap();
    let mut c = config(&dir);
    c.slack_nm = 0;
    let (_rig, rec) = connected(c);
    let targets = positions(0, MM, 400_000).unwrap();
    let summary = run_plain(&rec, true, &targets, &settings(0, 100_000), &dir).unwrap();
    assert_eq!((summary.taken, summary.total), (4, 4));
    assert_eq!(targets, vec![0, 400_000, 800_000, 1_000_000]);
    let log = read_log(&dir);
    assert_eq!(log.targets_nm, targets);
    assert_eq!(log.shots.len(), targets.len());
    for (i, shot) in log.shots.iter().enumerate() {
        assert_eq!((shot.index, shot.pass), (i, 0));
        assert_eq!(shot.target_nm, targets[i]);
        assert_eq!(shot.reported_nm, targets[i]);
        let name = shot.frame.as_ref().expect("a frame source delivered");
        assert!(out(&dir).join(name).is_file(), "{name}");
    }
    let text = fs::read_to_string(out(&dir).join(CAPTURE_LOG)).unwrap();
    assert!(text.starts_with("{\"record\":\"run\""));
    assert_eq!(text.lines().count(), targets.len() + 1);

    // Without a frame source the frame is null.
    let dir = TempDir::new().unwrap();
    let (_rig, rec) = connected(config(&dir));
    run_plain(&rec, false, &targets, &settings(0, 0), &dir).unwrap();
    assert!(read_log(&dir).shots.iter().all(|s| s.frame.is_none()));
}

#[test]
fn sequencer_position_log_survives_a_stop_and_a_torn_line() {
    let dir = TempDir::new().unwrap();
    let (_rig, rec) = connected(config(&dir));
    let targets = positions(0, 2 * MM, 500_000).unwrap();
    let ctl = control(&rec);
    let err = run(
        &rec.rig(false),
        &targets,
        &settings(0, 0),
        &out(&dir),
        false,
        &ctl,
        |e| {
            if matches!(e, Event::Shot { done: 2, .. }) {
                ctl.stop().unwrap();
            }
        },
    )
    .unwrap_err();
    assert!(
        matches!(err, SequenceError::Stopped { done: 2, total: 5 }),
        "{err}"
    );
    assert_eq!(read_log(&dir).shots.len(), 2);

    let log_path = out(&dir).join(CAPTURE_LOG);
    let mut file = fs::OpenOptions::new().append(true).open(&log_path).unwrap();
    file.write_all(b"{\"record\":\"shot\",\"ind").unwrap();
    assert_eq!(read_log(&dir).shots.len(), 2, "the torn line is ignored");
}

#[test]
fn sequencer_pause_resume() {
    let prerun = 200_000u64;
    let targets = positions(0, MM, 250_000).unwrap();

    let dir = TempDir::new().unwrap();
    let (_rig, rec) = connected(config(&dir));
    run_plain(&rec, false, &targets, &settings(0, prerun), &dir).unwrap();
    let reference: Vec<_> = read_log(&dir)
        .shots
        .iter()
        .map(|s| (s.index, s.target_nm, s.reported_nm, s.frame.clone()))
        .collect();

    let dir = TempDir::new().unwrap();
    let (_rig, rec) = connected(config(&dir));
    let ctl = control(&rec);
    let _stop_on_panic = StopOnDrop(&ctl);
    let (events, seen) = mpsc::channel();
    thread::scope(|scope| {
        let handle = scope.spawn(|| {
            run(
                &rec.rig(false),
                &targets,
                &settings(150, prerun),
                &out(&dir),
                false,
                &ctl,
                |e| events.send(e).unwrap(),
            )
        });
        // Request the pause while the first shot is settling.
        while !rec
            .calls()
            .iter()
            .any(|(_, c)| matches!(c, Call::MoveEnd(0)))
        {
            thread::sleep(Duration::from_millis(1));
        }
        ctl.pause();
        let first = seen.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(matches!(first, Event::Shot { done: 1, .. }), "{first:?}");
        assert_eq!(
            seen.recv_timeout(Duration::from_secs(5)).unwrap(),
            Event::Paused
        );
        let frozen = rec.calls().len();
        thread::sleep(Duration::from_millis(300));
        assert_eq!(
            rec.calls().len(),
            frozen,
            "nothing moves or fires while paused"
        );
        assert_eq!(read_log(&dir).shots.len(), 1);
        ctl.resume();
        let summary = handle.join().unwrap().unwrap();
        assert_eq!(
            (summary.taken, summary.total),
            (targets.len(), targets.len())
        );
    });

    let resumed: Vec<_> = read_log(&dir)
        .shots
        .iter()
        .map(|s| (s.index, s.target_nm, s.reported_nm, s.frame.clone()))
        .collect();
    assert_eq!(resumed, reference);
    // The prerun ran again before the shot that followed the pause.
    let sequence = moves(&rec.calls());
    let second = sequence.iter().position(|&m| m == targets[1]).unwrap();
    assert_eq!(sequence[second - 1], targets[1] - prerun as i64);
}

#[test]
fn sequencer_panic_stop() {
    // A 10 s move is cut short by a stop from this thread.
    let dir = TempDir::new().unwrap();
    let mut c = config(&dir);
    c.axis.speed_range_nm_per_s = Some((MM as u64, MM as u64));
    let (_rig, rec) = connected(c);
    let ctl = control(&rec);
    let _stop_on_panic = StopOnDrop(&ctl);
    let targets = vec![0, MM];
    let me = thread::current().id();
    let began = Instant::now();
    thread::scope(|scope| {
        let handle = scope.spawn(|| {
            run(
                &rec.rig(false),
                &targets,
                &settings(0, 500_000),
                &out(&dir),
                false,
                &ctl,
                |_| {},
            )
        });
        while rec.calls().is_empty() {
            thread::sleep(Duration::from_millis(1));
        }
        thread::sleep(Duration::from_millis(50));
        ctl.stop().unwrap();
        let err = handle.join().unwrap().unwrap_err();
        assert!(
            matches!(err, SequenceError::Stopped { done: 0, .. }),
            "{err}"
        );
    });
    assert!(
        began.elapsed() < Duration::from_secs(3),
        "{:?}",
        began.elapsed()
    );
    let calls = rec.calls();
    assert!(
        calls.iter().any(|(_, c)| *c == Call::Stop(me)),
        "stop came from this thread"
    );
    assert!(!calls.iter().any(|(_, c)| *c == Call::Fire));
    assert!(read_log(&dir).shots.is_empty());

    // A stop during the settle wait ends it without firing.
    let dir = TempDir::new().unwrap();
    let (_rig, rec) = connected(config(&dir));
    let ctl = control(&rec);
    let _stop_on_panic = StopOnDrop(&ctl);
    let began = Instant::now();
    thread::scope(|scope| {
        let handle = scope.spawn(|| {
            run(
                &rec.rig(false),
                &targets,
                &settings(10_000, 0),
                &out(&dir),
                false,
                &ctl,
                |_| {},
            )
        });
        while !rec
            .calls()
            .iter()
            .any(|(_, c)| matches!(c, Call::MoveEnd(0)))
        {
            thread::sleep(Duration::from_millis(1));
        }
        ctl.stop().unwrap();
        assert!(matches!(
            handle.join().unwrap().unwrap_err(),
            SequenceError::Stopped { done: 0, .. }
        ));
    });
    assert!(began.elapsed() < Duration::from_secs(3));
    assert!(!rec.calls().iter().any(|(_, c)| *c == Call::Fire));
}

enum Abort {
    Stop,
    RefusedMove,
    FrameTimeout,
}

#[test]
fn sequencer_resume_after_abort() {
    let targets = positions(0, 2 * MM, 250_000).unwrap();
    let prerun = 100_000u64;
    for (name, abort, kind) in [
        ("panic stop", Abort::Stop, None),
        (
            "refused move",
            Abort::RefusedMove,
            Some(ErrorKind::RefusedMove),
        ),
        (
            "frame timeout",
            Abort::FrameTimeout,
            Some(ErrorKind::NoFrameArrived),
        ),
    ] {
        let dir = TempDir::new().unwrap();
        let mut s = settings(0, prerun);
        s.frame_timeout = Duration::from_millis(100);
        let (rig, rec) = connected(config(&dir));
        let ctl = control(&rec);
        let err = run(&rec.rig(true), &targets, &s, &out(&dir), false, &ctl, |e| {
            if matches!(e, Event::Shot { done: 3, .. }) {
                match abort {
                    Abort::Stop => ctl.stop().unwrap(),
                    Abort::RefusedMove => rig.inject(Fault::RefuseMove),
                    Abort::FrameTimeout => rig.inject(Fault::Misfire),
                }
            }
        })
        .unwrap_err();
        match kind {
            None => assert!(
                matches!(err, SequenceError::Stopped { done: 3, .. }),
                "{name}: {err}"
            ),
            Some(k) => assert!(
                matches!(&err, SequenceError::Device { source, .. } if source.kind == k),
                "{name}: {err}"
            ),
        }
        assert_eq!(read_log(&dir).shots.len(), 3, "{name}");
        let before: Vec<(PathBuf, Vec<u8>)> = frame_files(&dir);
        assert_eq!(before.len(), 3, "{name}");

        // A fresh connection, a torn tail, then the resume.
        let log_path = out(&dir).join(CAPTURE_LOG);
        fs::OpenOptions::new()
            .append(true)
            .open(&log_path)
            .unwrap()
            .write_all(b"{\"record\":\"sh")
            .unwrap();
        let (_rig, rec) = connected(config(&dir));
        let summary = run(
            &rec.rig(true),
            &targets,
            &s,
            &out(&dir),
            true,
            &control(&rec),
            |_| {},
        )
        .unwrap();
        assert_eq!(summary.taken, targets.len() - 3, "{name}");
        let sequence = moves(&rec.calls());
        assert_eq!(
            sequence[0],
            targets[3] - prerun as i64,
            "{name}: prerun again"
        );
        assert_eq!(sequence[1], targets[3], "{name}");

        let log = read_log(&dir);
        let indices: Vec<usize> = log.shots.iter().map(|s| s.index).collect();
        assert_eq!(indices, (0..targets.len()).collect::<Vec<_>>(), "{name}");
        let shot_targets: BTreeSet<i64> = log.shots.iter().map(|s| s.target_nm).collect();
        assert_eq!(shot_targets, targets.iter().copied().collect(), "{name}");
        let after = frame_files(&dir);
        assert_eq!(after.len(), targets.len(), "{name}: no frame overwritten");
        for (path, bytes) in before {
            assert!(
                after.iter().any(|(p, b)| *p == path && *b == bytes),
                "{name}: {} changed",
                path.display()
            );
        }
        let names: BTreeSet<_> = log.shots.iter().filter_map(|s| s.frame.clone()).collect();
        assert_eq!(
            names.len(),
            targets.len(),
            "{name}: every shot has its own frame"
        );
    }
}

fn frame_files(dir: &TempDir) -> Vec<(PathBuf, Vec<u8>)> {
    let mut files: Vec<_> = fs::read_dir(out(dir))
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "tif"))
        .map(|p| {
            let bytes = fs::read(&p).unwrap();
            (p, bytes)
        })
        .collect();
    files.sort();
    files
}

#[test]
fn sequencer_refuses_invalid_input() {
    let caps = AxisCapabilities {
        min_step_nm: Some(1_000),
        travel_nm: Some((0, 10 * MM)),
        ..AxisCapabilities::default()
    };
    assert_eq!(validate(&[], &caps), Err(InvalidRun::NoTargets));
    assert!(matches!(
        validate(&[0, 500], &caps),
        Err(InvalidRun::StepBelowMinimum { step_nm: 500, .. })
    ));
    assert!(matches!(
        validate(&[0, MM, 11 * MM], &caps),
        Err(InvalidRun::TargetOutOfTravel { position_nm, .. }) if position_nm == 11 * MM
    ));
    assert_eq!(validate(&[0], &AxisCapabilities::default()), Ok(()));

    assert_eq!(
        positions(0, MM, 0),
        Err(InvalidRun::NonPositiveStep { step_nm: 0 })
    );
    assert_eq!(
        positions(0, MM, -5),
        Err(InvalidRun::NonPositiveStep { step_nm: -5 })
    );
    assert_eq!(positions(5, 5, 100), Ok(vec![5]));
    assert_eq!(positions(0, 250, 100), Ok(vec![0, 100, 200, 250]));
    assert_eq!(positions(250, 0, 100), Ok(vec![250, 150, 50, 0]));
    assert_eq!(positions(-100, 100, 100), Ok(vec![-100, 0, 100]));
}

#[test]
fn sequencer_refuses_before_any_device_call() {
    let dir = TempDir::new().unwrap();
    let (_rig, rec) = connected(config(&dir));
    let s = settings(0, 0);
    assert!(matches!(
        run_plain(&rec, false, &[], &s, &dir),
        Err(SequenceError::Invalid(InvalidRun::NoTargets))
    ));
    assert!(matches!(
        run_plain(&rec, false, &[0, 500], &s, &dir),
        Err(SequenceError::Invalid(InvalidRun::StepBelowMinimum { .. }))
    ));
    assert!(rec.calls().is_empty());

    let targets = vec![0, MM];
    run_plain(&rec, false, &targets, &s, &dir).unwrap();
    // A second fresh run into the same folder is refused.
    let refused = run_plain(&rec, false, &targets, &s, &dir).unwrap_err();
    assert!(matches!(refused, SequenceError::LogExists(_)));
    assert!(
        refused
            .to_string()
            .contains("resume it or use another folder"),
        "{refused}"
    );
    // A resume against another position list is refused.
    let other = vec![0, 2 * MM];
    let resume = |dir: &TempDir, targets: &[i64]| {
        run(
            &rec.rig(false),
            targets,
            &s,
            &out(dir),
            true,
            &control(&rec),
            |_| {},
        )
    };
    assert!(matches!(
        resume(&dir, &other),
        Err(SequenceError::LogMismatch(_))
    ));
    // A finished log resumes to nothing.
    assert_eq!(resume(&dir, &targets).unwrap().taken, 0);
    // A resume without a log is refused.
    let empty = TempDir::new().unwrap();
    assert!(matches!(
        resume(&empty, &targets),
        Err(SequenceError::NoLog(_))
    ));
}

/// Frames 1 mm apart, so a main pass that skips one fixture frame leaves a 2 mm gap.
fn skip_config(dir: &TempDir, defocus_after: Option<usize>, min_step_nm: u64) -> SimulatorConfig {
    let mut c = config(dir);
    c.sweep_step_nm = std::num::NonZeroU64::new(MM as u64).unwrap();
    c.axis.min_step_nm = Some(min_step_nm);
    c.defocus_after = defocus_after;
    c
}

/// Fixture positions in mm, with the frames at `skipped` left out, in run order.
fn skipping(skipped: &[i64], descending: bool) -> Vec<i64> {
    let mut targets: Vec<i64> = (0..8)
        .filter(|f| !skipped.contains(f))
        .map(|f| f * MM)
        .collect();
    if descending {
        targets.reverse();
    }
    targets
}

#[allow(clippy::too_many_arguments)]
fn reshoot_run(
    rec: &Recorder,
    targets: &[i64],
    passes: u32,
    prerun_nm: u64,
    dir: &TempDir,
    resume: bool,
    ctl: &RunControl,
    on_event: impl FnMut(Event),
) -> Result<Outcome, ReshootError> {
    closed_loop::run(
        &rec.rig(true),
        targets,
        &settings(0, prerun_nm),
        passes,
        &out(dir),
        resume,
        ctl,
        on_event,
    )
}

fn highest_pass(dir: &TempDir) -> u32 {
    read_log(dir).shots.iter().map(|s| s.pass).max().unwrap()
}

/// A three-pass run that skips frame 4 closes that gap in pass 1, and the
/// re-shot frame sorts between its rail neighbours.
fn closes_injected_gap(dir: &TempDir, coverage: &closed_loop::Coverage, descending: bool) {
    let case = format!("closes injected gap, descending {descending}");
    assert_eq!(coverage.passes.len(), 1, "{case}");
    // The sparse fixture frames also flag the steps between frames 1 to 3; their
    // midpoints land on a neighbour's frame.
    assert!(
        coverage.passes[0].targets_nm.contains(&(4 * MM)),
        "{case}: {:?}",
        coverage.passes[0].targets_nm
    );
    assert!(
        coverage.remaining.is_empty(),
        "{case}: {:?}",
        coverage.remaining
    );

    let log = read_log(dir);
    let main = log.shots.iter().filter(|s| s.pass == 0).count();
    assert_eq!(main, 7, "{case}");
    let reshot = log
        .shots
        .iter()
        .find(|s| s.pass == 1 && s.target_nm == 4 * MM)
        .unwrap_or_else(|| panic!("{case}: the skipped step's midpoint is shot in pass 1"));
    // Arrival order puts the re-shot frame last; rail order puts it between its neighbours.
    let frames: Vec<PathBuf> = log
        .shots
        .iter()
        .map(|s| out(dir).join(s.frame.as_ref().unwrap()))
        .collect();
    let ordered = capture_log::rail_order(&frames).expect("every frame is logged");
    let position_of = |frame: &PathBuf| {
        log.shots
            .iter()
            .find(|s| s.frame.as_deref() == frame.file_name().unwrap().to_str())
            .unwrap()
            .reported_nm
    };
    let at = ordered
        .iter()
        .position(|f| f.file_name().unwrap().to_str() == reshot.frame.as_deref())
        .unwrap();
    let (before, after) = (position_of(&ordered[at - 1]), position_of(&ordered[at + 1]));
    let expected = if descending {
        (5 * MM, 3 * MM)
    } else {
        (3 * MM, 5 * MM)
    };
    assert_eq!((before, after), expected, "{case}");
}

/// Each pass's shots, then one `Scored` per frame it adds, then its `Gaps`.
fn scoring_reports_each_frame(events: &[Event], coverage: &closed_loop::Coverage) {
    let reshot = coverage.passes[0].targets_nm.len();
    let mut expected: Vec<String> = Vec::new();
    for (shots, pass) in [(7, 0), (reshot, 1)] {
        expected.extend((0..shots).map(|_| format!("shot pass {pass}")));
        expected.extend((1..=shots).map(|k| format!("scored {k} of {shots}")));
        expected.push("gaps".to_string());
    }
    let seen: Vec<String> = events
        .iter()
        .map(|event| match event {
            Event::Shot { record, .. } => format!("shot pass {}", record.pass),
            Event::Scored { done, total } => format!("scored {done} of {total}"),
            Event::Gaps(_) => "gaps".to_string(),
            other => panic!("scoring reports each frame: unexpected {other:?}"),
        })
        .collect();
    assert_eq!(seen, expected, "scoring reports each frame");
}

#[test]
fn reshoot_respects_minimum_step() {
    let dir = TempDir::new().unwrap();
    let (_rig, rec) = connected(skip_config(&dir, Some(7), 600_000));
    let targets = skipping(&[4], false);
    let outcome = reshoot_run(
        &rec,
        &targets,
        3,
        500_000,
        &dir,
        false,
        &control(&rec),
        |_| {},
    )
    .unwrap();
    let coverage = outcome.coverage.unwrap();
    // The main pass moves 8 times (prerun, 7 targets), pass 1 twice (prerun, midpoint).
    assert_eq!(moves(&rec.calls()).len(), 10, "{:?}", moves(&rec.calls()));
    assert_eq!(coverage.passes.len(), 2);
    assert!(coverage.passes[1].targets_nm.is_empty());
    assert!(!coverage.passes[1].too_narrow.is_empty());
    assert_eq!(highest_pass(&dir), 1);
    assert!(!coverage.remaining.is_empty());
}

/// Name, main-pass targets, re-shoot targets, the axis's own backlash, expected moves.
type PrerunCase = (&'static str, Vec<i64>, Vec<i64>, Option<u64>, Vec<i64>);

#[test]
fn reshoot_applies_backlash_prerun() {
    let prerun = 500_000u64;
    let cases: [PrerunCase; 4] = [
        (
            "ascending, two targets",
            skipping(&[2, 5], false),
            vec![2 * MM, 5 * MM],
            None,
            vec![3 * MM / 2, 2 * MM, 5 * MM],
        ),
        (
            "ascending, one target",
            skipping(&[4], false),
            vec![4 * MM],
            None,
            vec![7 * MM / 2, 4 * MM],
        ),
        (
            "descending, one target",
            skipping(&[4], true),
            vec![4 * MM],
            None,
            vec![9 * MM / 2, 4 * MM],
        ),
        (
            "axis with its own backlash compensation",
            skipping(&[4], false),
            vec![4 * MM],
            Some(10_000),
            vec![4 * MM],
        ),
    ];
    for (name, targets, pass_targets, backlash, expected) in cases {
        let dir = TempDir::new().unwrap();
        let mut c = skip_config(&dir, None, 1_000);
        c.axis.backlash_nm = backlash;
        let (_rig, rec) = connected(c);
        run_plain(&rec, true, &targets, &settings(0, prerun), &dir).unwrap();
        let before = moves(&rec.calls()).len();
        let taken = reshoot(
            &rec.rig(true),
            &targets,
            1,
            &pass_targets,
            &settings(0, prerun),
            &out(&dir),
            &control(&rec),
            |_| {},
        )
        .unwrap();
        assert_eq!(taken, pass_targets.len(), "{name}");
        assert_eq!(highest_pass(&dir), 1, "{name}");
        assert_eq!(moves(&rec.calls())[before..], expected[..], "{name}");
    }
}

#[test]
fn reshoot_panic_stop_and_resume() {
    let dir = TempDir::new().unwrap();
    let targets = skipping(&[4], false);
    {
        let (_rig, rec) = connected(skip_config(&dir, Some(7), 1_000));
        let ctl = control(&rec);
        let result = reshoot_run(&rec, &targets, 3, 0, &dir, false, &ctl, |event| {
            if matches!(&event, Event::Shot { record, .. } if record.pass == 1) {
                let _ = ctl.stop();
            }
        });
        assert!(
            matches!(
                result,
                Err(ReshootError::Sequence(SequenceError::Stopped { .. }))
            ),
            "{result:?}"
        );
    }
    assert_eq!(highest_pass(&dir), 1, "the log stays readable");

    let (_rig, rec) = connected(skip_config(&dir, Some(7), 1_000));
    let outcome = reshoot_run(&rec, &targets, 3, 0, &dir, true, &control(&rec), |_| {}).unwrap();
    let coverage = outcome.coverage.unwrap();
    assert_eq!(coverage.passes.len(), 2);
    assert_eq!(highest_pass(&dir), 3, "stops at the retry limit");
    assert!(
        !coverage.remaining.is_empty(),
        "stops at the retry limit with gaps open"
    );
    let main: Vec<usize> = read_log(&dir)
        .shots
        .iter()
        .filter(|s| s.pass == 0)
        .map(|s| s.index)
        .collect();
    assert_eq!(
        main,
        (0..7).collect::<Vec<_>>(),
        "no main-pass position is shot twice"
    );
}

#[test]
fn reshoot_stops_during_scoring() {
    for descending in [false, true] {
        let targets = skipping(&[4], descending);
        let expected = {
            let dir = TempDir::new().unwrap();
            let (_rig, rec) = connected(skip_config(&dir, None, 1_000));
            let mut events = Vec::new();
            let outcome = reshoot_run(&rec, &targets, 3, 0, &dir, false, &control(&rec), |e| {
                events.push(e);
            })
            .unwrap_or_else(|e| panic!("descending {descending}: {e}"));
            let coverage = outcome.coverage.expect("the rig delivers frames");
            closes_injected_gap(&dir, &coverage, descending);
            scoring_reports_each_frame(&events, &coverage);
            coverage.passes
        };

        let dir = TempDir::new().unwrap();
        let mut scored = Vec::new();
        {
            let (_rig, rec) = connected(skip_config(&dir, None, 1_000));
            let ctl = control(&rec);
            let result = reshoot_run(&rec, &targets, 3, 0, &dir, false, &ctl, |event| {
                if let Event::Scored { done, total } = event {
                    scored.push((done, total));
                    if done == 1 {
                        let _ = ctl.stop();
                    }
                }
            });
            assert!(
                matches!(
                    result,
                    Err(ReshootError::Sequence(SequenceError::Stopped { .. }))
                ),
                "descending {descending}: {result:?}"
            );
        }
        assert_eq!(scored, [(1, 7)], "descending {descending}");
        assert_eq!(highest_pass(&dir), 0, "the log stays readable");

        let (_rig, rec) = connected(skip_config(&dir, None, 1_000));
        let resumed =
            reshoot_run(&rec, &targets, 3, 0, &dir, true, &control(&rec), |_| {}).unwrap();
        assert_eq!(
            resumed.coverage.unwrap().passes,
            expected,
            "descending {descending}"
        );
    }
}

/// The three mantis-64 frames 1 mm apart: every target of `stack_targets` lands
/// on one of them, so each shot copies a frame and scoring stays cheap.
fn small_config(dir: &TempDir) -> SimulatorConfig {
    let mut c = config(dir);
    c.frames_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/mantis-64/frames");
    c.sweep_step_nm = std::num::NonZeroU64::new(MM as u64).unwrap();
    c
}

fn turntable(dir: &TempDir, speed_per_s: Option<u64>) -> SimulatorConfig {
    let mut c = small_config(dir);
    c.second_axis = Some(AxisCapabilities {
        unit: AxisUnit::Named("degrees".to_string()),
        min_step_nm: Some(5),
        travel_nm: Some((0, 360)),
        speed_range_nm_per_s: speed_per_s.map(|v| (v, v)),
        ..AxisCapabilities::default()
    });
    c
}

fn stack_targets() -> Vec<i64> {
    positions(0, 2_100_000, 300_000).unwrap()
}

fn plan(start: i64, step: i64, count: u32) -> Plan {
    Plan { start, step, count }
}

#[allow(clippy::too_many_arguments)]
fn run_stacks(
    rec: &Recorder,
    plan: Option<&Plan>,
    s: &Settings,
    dir: &TempDir,
    start: Start,
    ctl: &RunControl,
    on_event: impl FnMut(Event),
) -> Result<Vec<Stack>, SecondAxisError> {
    second_axis::run(
        &rec.rig(true),
        plan,
        &stack_targets(),
        s,
        0,
        &out(dir),
        start,
        ctl,
        on_event,
    )
}

fn position_folders(dir: &TempDir) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(out(dir))
        .unwrap()
        .map(|e| e.unwrap())
        .filter(|e| e.path().is_dir())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

fn log_in(folder: &Path) -> CaptureLog {
    capture_log::read(&folder.join(CAPTURE_LOG)).expect("the log parses")
}

fn second_moves(calls: &[(Instant, Call)]) -> Vec<i64> {
    calls
        .iter()
        .filter_map(|(_, c)| match c {
            Call::SecondMoveStart(v) => Some(*v),
            _ => None,
        })
        .collect()
}

#[test]
fn second_axis_runs_one_stack_per_position() {
    let targets = stack_targets();
    for (count, start, step, settle_ms) in [(1u32, 45i64, 10i64, 0u64), (3, 180, -90, 40)] {
        let dir = TempDir::new().unwrap();
        let (_rig, rec) = connected(turntable(&dir, None));
        let ctl = control(&rec);
        let stacks = run_stacks(
            &rec,
            Some(&plan(start, step, count)),
            &settings(settle_ms, 0),
            &dir,
            Start::Fresh,
            &ctl,
            |_| {},
        )
        .unwrap();
        assert_eq!(stacks.len(), count as usize);

        let calls = rec.calls();
        let wanted: Vec<i64> = (0..i64::from(count)).map(|i| start + i * step).collect();
        assert_eq!(second_moves(&calls), wanted, "count {count}");

        // Per position: its second-axis move, then a whole stack, nothing else.
        let mut fires_per_position = Vec::new();
        let mut moving_second = false;
        let mut ended_at: Option<Instant> = None;
        for (at, call) in &calls {
            match call {
                Call::SecondMoveStart(_) => {
                    moving_second = true;
                    fires_per_position.push(0);
                }
                Call::SecondMoveEnd(_) => {
                    moving_second = false;
                    ended_at = Some(*at);
                }
                Call::MoveStart(_) | Call::Fire => {
                    assert!(!moving_second, "a focus call inside a second-axis move");
                    if let Some(ended) = ended_at.take() {
                        assert!(
                            *at - ended >= Duration::from_millis(settle_ms),
                            "settled {:?}",
                            *at - ended
                        );
                    }
                    if *call == Call::Fire {
                        *fires_per_position.last_mut().unwrap() += 1;
                    }
                }
                _ => {}
            }
        }
        assert_eq!(fires_per_position, vec![targets.len(); count as usize]);
        if count == 3 {
            folders_group_one_stack_per_position(&dir);
            position_in_capture_log(&dir);
        }
    }
}

/// The three position folders of `plan(180, -90, 3)`, each holding one whole stack.
fn folders_group_one_stack_per_position(dir: &TempDir) {
    let label = "folders group one stack per position";
    assert_eq!(
        position_folders(dir),
        [
            "position-0-180-degrees",
            "position-1-90-degrees",
            "position-2-0-degrees"
        ],
        "{label}"
    );
    let loose: Vec<_> = fs::read_dir(out(dir))
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.is_file() && p.file_name().unwrap() != PLAN_FILE)
        .collect();
    assert!(
        loose.is_empty(),
        "{label}: the capture folder holds {loose:?}"
    );
    for name in position_folders(dir) {
        let folder = out(dir).join(&name);
        let shots = log_in(&folder).shots.len();
        assert_eq!(shots, stack_targets().len(), "{label}: {name}");
    }
    let proposal = focusforge_core::io::propose(&out(dir)).unwrap();
    assert_eq!(proposal.groups.len(), 3, "{label}");
    for group in &proposal.groups {
        let parents: BTreeSet<_> = group.frames.iter().map(|f| f.parent().unwrap()).collect();
        assert_eq!(parents.len(), 1, "{label}: {}", group.name);
        assert_eq!(group.frames.len(), stack_targets().len(), "{label}");
    }
}

/// Every shot of `plan(180, -90, 3)` logs its position's second-axis value.
fn position_in_capture_log(dir: &TempDir) {
    let label = "position in capture log";
    for (name, value) in [
        ("position-0-180-degrees", 180),
        ("position-1-90-degrees", 90),
        ("position-2-0-degrees", 0),
    ] {
        let folder = out(dir).join(name);
        let text = fs::read_to_string(folder.join(CAPTURE_LOG)).unwrap();
        let wanted = format!(r#""second_axis":{{"value":{value},"unit":"degrees"}}"#);
        let shots: Vec<&str> = text
            .lines()
            .filter(|l| l.contains(r#""record":"shot""#))
            .collect();
        assert_eq!(shots.len(), stack_targets().len(), "{label}: {name}");
        for line in shots {
            assert!(line.contains(&wanted), "{label}: {name}: {line}");
            assert!(
                line.contains(r#""target_nm""#) && line.contains(r#""reported_nm""#),
                "{label}: {line}"
            );
        }
        let frames: Vec<PathBuf> = log_in(&folder)
            .shots
            .iter()
            .map(|s| folder.join(s.frame.as_ref().unwrap()))
            .collect();
        let matched = capture_log::match_frames(&frames);
        assert!(
            matched.warnings.is_empty(),
            "{label}: {name}: {:?}",
            matched.warnings
        );
        for capture in matched.captures {
            let at = capture.unwrap().second_axis.unwrap();
            let got = (at.value, at.unit.as_str());
            assert_eq!(got, (value, "degrees"), "{label}: {name}");
        }
    }
}

#[test]
fn second_axis_refused_without_capability() {
    // (case, plan, two-axis rig, existing position folder, words in the refusal)
    type Case = (&'static str, Plan, bool, bool, &'static [&'static str]);
    let cases: [Case; 6] = [
        (
            "no second axis",
            plan(0, 90, 2),
            false,
            false,
            &["backend has no second axis"],
        ),
        (
            "outside travel",
            plan(300, 90, 3),
            true,
            false,
            &["390", "0 to 360", "degrees"],
        ),
        (
            "step below minimum",
            plan(0, 2, 3),
            true,
            false,
            &["minimum step"],
        ),
        ("zero step", plan(0, 0, 2), true, false, &["step"]),
        (
            "existing folder",
            plan(0, 90, 3),
            true,
            true,
            &["position-1-90-degrees", "resume it or use another folder"],
        ),
        ("focus targets", plan(0, 90, 2), true, false, &["200000000"]),
    ];
    for (name, plan, two, folder_exists, words) in cases {
        let dir = TempDir::new().unwrap();
        let (_rig, rec) = connected(if two {
            turntable(&dir, None)
        } else {
            config(&dir)
        });
        if folder_exists {
            fs::create_dir_all(out(&dir).join("position-1-90-degrees")).unwrap();
        }
        let targets = if name == "focus targets" {
            vec![0, 200 * MM]
        } else {
            stack_targets()
        };
        let err = second_axis::run(
            &rec.rig(true),
            Some(&plan),
            &targets,
            &settings(0, 0),
            0,
            &out(&dir),
            Start::Fresh,
            &control(&rec),
            |_| {},
        )
        .unwrap_err();
        let text = err.to_string();
        for word in words {
            assert!(text.contains(word), "{name}: {text}");
        }
        assert!(rec.calls().is_empty(), "{name}: {:?}", rec.calls());
        let expected: &[&str] = if folder_exists {
            &["position-1-90-degrees"]
        } else {
            &[]
        };
        assert_eq!(position_folders(&dir), expected, "{name}");
        if name == "no second axis" {
            assert!(matches!(
                err,
                SecondAxisError::Refused(PlanError::NoSecondAxis)
            ));
        }
    }
}

fn main_pass_indices(folder: &Path) -> Vec<usize> {
    let mut indices: Vec<usize> = log_in(folder)
        .shots
        .iter()
        .filter(|s| s.pass == 0)
        .map(|s| s.index)
        .collect();
    indices.sort();
    indices
}

#[test]
fn second_axis_resume_after_abort() {
    let n = stack_targets().len();
    let p = plan(0, 90, 3);
    for during_second_move in [true, false] {
        let name = if during_second_move {
            "second-axis move"
        } else {
            "focus stack"
        };
        let dir = TempDir::new().unwrap();
        let (_rig, rec) = connected(turntable(&dir, during_second_move.then_some(100)));
        let ctl = control(&rec);
        let _stop_on_panic = StopOnDrop(&ctl);
        let err = if during_second_move {
            thread::scope(|scope| {
                let handle = scope.spawn(|| {
                    run_stacks(
                        &rec,
                        Some(&p),
                        &settings(0, 0),
                        &dir,
                        Start::Fresh,
                        &ctl,
                        |_| {},
                    )
                });
                while !rec
                    .calls()
                    .iter()
                    .any(|(_, c)| *c == Call::SecondMoveStart(90))
                {
                    thread::sleep(Duration::from_millis(1));
                }
                thread::sleep(Duration::from_millis(30));
                ctl.stop().unwrap();
                handle.join().unwrap().unwrap_err()
            })
        } else {
            let mut at = 0;
            run_stacks(
                &rec,
                Some(&p),
                &settings(0, 0),
                &dir,
                Start::Fresh,
                &ctl,
                |e| match e {
                    Event::Position { index, .. } => at = index,
                    Event::Shot { done: 3, .. } if at == 1 => ctl.stop().unwrap(),
                    _ => {}
                },
            )
            .unwrap_err()
        };
        assert!(
            matches!(
                err,
                SecondAxisError::Run(ReshootError::Sequence(SequenceError::Stopped { .. }))
            ),
            "{name}: {err}"
        );
        let calls = rec.calls();
        assert!(
            calls.iter().any(|(_, c)| matches!(c, Call::Stop(_))),
            "{name}: focus axis stopped"
        );
        assert!(
            calls.iter().any(|(_, c)| *c == Call::SecondStop),
            "{name}: second axis stopped"
        );
        if during_second_move {
            assert!(
                calls.iter().any(|(_, c)| *c == Call::SecondMoveEnd(90)),
                "{name}: the move ended"
            );
        }
        let first = out(&dir).join("position-0-0-degrees");
        let first_frames = fs::read_dir(&first).unwrap().count();

        let (_rig, rec) = connected(turntable(&dir, None));
        let stacks = run_stacks(
            &rec,
            Some(&p),
            &settings(0, 0),
            &dir,
            Start::Resume,
            &control(&rec),
            |_| {},
        )
        .unwrap();
        let calls = rec.calls();
        assert_eq!(
            second_moves(&calls),
            [90, 180],
            "{name}: earlier positions are not moved to"
        );
        assert_eq!(
            stacks.iter().map(|s| s.index).collect::<Vec<_>>(),
            [1, 2],
            "{name}"
        );
        let fires = calls.iter().filter(|(_, c)| *c == Call::Fire).count();
        let missing = if during_second_move { n } else { n - 3 };
        assert_eq!(fires, missing + n, "{name}: only the missing frames");
        assert_eq!(
            fs::read_dir(&first).unwrap().count(),
            first_frames,
            "{name}: position 0 untouched"
        );
        for folder in position_folders(&dir) {
            let folder = out(&dir).join(folder);
            assert_eq!(
                main_pass_indices(&folder),
                (0..n).collect::<Vec<_>>(),
                "{name}: {}",
                folder.display()
            );
        }
    }
}

/// Resumes the one unfinished run under `dir` with the values the reader lists.
fn resume_listed(dir: &TempDir) -> (Vec<Stack>, Vec<(Instant, Call)>) {
    let runs = unfinished_runs(dir.path());
    assert_eq!(runs.len(), 1, "{runs:?}");
    let (_rig, rec) = connected(turntable(dir, None));
    let stacks = second_axis::run(
        &rec.rig(true),
        runs[0].plan.as_ref(),
        &runs[0].targets_nm,
        &settings(0, 0),
        0,
        &runs[0].dir,
        Start::Resume,
        &control(&rec),
        |_| {},
    )
    .unwrap();
    (stacks, rec.calls())
}

#[test]
fn second_axis_stop_between_positions_is_unfinished() {
    let n = stack_targets().len();
    let p = plan(0, 90, 3);
    let dir = TempDir::new().unwrap();
    let (_rig, rec) = connected(turntable(&dir, None));
    let ctl = control(&rec);
    let err = run_stacks(
        &rec,
        Some(&p),
        &settings(0, 0),
        &dir,
        Start::Fresh,
        &ctl,
        |e| {
            if matches!(e, Event::Position { index: 2, .. }) {
                ctl.stop().unwrap();
            }
        },
    )
    .unwrap_err();
    assert!(
        matches!(
            err,
            SecondAxisError::Run(ReshootError::Sequence(SequenceError::Stopped { .. }))
        ),
        "{err}"
    );
    assert!(out(&dir).join(PLAN_FILE).is_file(), "the plan record");

    let runs = unfinished_runs(dir.path());
    assert_eq!(runs.len(), 1, "{runs:?}");
    assert_eq!(runs[0].dir, out(&dir));
    assert_eq!(runs[0].plan, Some(p));
    assert_eq!(runs[0].targets_nm, stack_targets());
    assert_eq!((runs[0].done, runs[0].total), (2 * n, 3 * n));

    let (stacks, calls) = resume_listed(&dir);
    assert_eq!(stacks.iter().map(|s| s.index).collect::<Vec<_>>(), [2]);
    assert_eq!(second_moves(&calls), [180]);
    assert_eq!(calls.iter().filter(|(_, c)| *c == Call::Fire).count(), n);
    assert!(unfinished_runs(dir.path()).is_empty());
}

#[test]
fn second_axis_run_stopped_before_its_first_position_resumes_from_the_start() {
    let n = stack_targets().len();
    let dir = TempDir::new().unwrap();
    let (_rig, rec) = connected(turntable(&dir, None));
    let ctl = control(&rec);
    ctl.stop().unwrap();
    let err = run_stacks(
        &rec,
        Some(&plan(0, 90, 2)),
        &settings(0, 0),
        &dir,
        Start::Fresh,
        &ctl,
        |_| {},
    )
    .unwrap_err();
    assert!(
        matches!(
            err,
            SecondAxisError::Run(ReshootError::Sequence(SequenceError::Stopped { .. }))
        ),
        "{err}"
    );
    assert!(position_folders(&dir).is_empty());

    let runs = unfinished_runs(dir.path());
    assert_eq!((runs[0].done, runs[0].total), (0, 2 * n));
    let (stacks, _) = resume_listed(&dir);
    assert_eq!(stacks.iter().map(|s| s.index).collect::<Vec<_>>(), [0, 1]);
    assert!(unfinished_runs(dir.path()).is_empty());
}

#[test]
fn second_axis_absent_plan_is_single_stack() {
    let mut seen = Vec::new();
    for two in [false, true] {
        let dir = TempDir::new().unwrap();
        let (_rig, rec) = connected(if two {
            turntable(&dir, None)
        } else {
            small_config(&dir)
        });
        let stacks = run_stacks(
            &rec,
            None,
            &settings(0, 0),
            &dir,
            Start::Fresh,
            &control(&rec),
            |_| {},
        )
        .unwrap();
        assert_eq!(stacks.len(), 1);
        assert_eq!(stacks[0].second_axis, None);
        assert!(position_folders(&dir).is_empty());
        assert!(
            !rec.calls()
                .iter()
                .any(|(_, c)| matches!(c, Call::SecondMoveStart(_) | Call::SecondStop))
        );
        let text = fs::read_to_string(out(&dir).join(CAPTURE_LOG)).unwrap();
        assert!(!text.contains("second_axis"));
        let mut log = read_log(&dir);
        for shot in &mut log.shots {
            shot.unix_ms = 0;
        }
        let names: Vec<String> = frame_files(&dir)
            .iter()
            .map(|(p, _)| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        seen.push((log, names));
    }
    assert_eq!(seen[0], seen[1]);
}

struct RefusesStop;

impl Axis for RefusesStop {
    fn capabilities(&self) -> AxisCapabilities {
        AxisCapabilities::default()
    }
    fn move_to(&self, _: i64) -> Result<(), CaptureError> {
        Ok(())
    }
    fn position(&self) -> Result<i64, CaptureError> {
        Ok(0)
    }
    fn stop(&self) -> Result<(), CaptureError> {
        Err(CaptureError::new(ErrorKind::NotConnected, "refused"))
    }
}

#[test]
fn second_axis_stop_reaches_every_axis_when_one_refuses() {
    let dir = TempDir::new().unwrap();
    let (_rig, rec) = connected(turntable(&dir, None));
    let rig = Rig {
        axis: Arc::new(RefusesStop),
        ..rec.rig(false)
    };
    let ctl = RunControl::for_rig(&rig);
    let err = ctl.stop().unwrap_err();
    assert_eq!(err.kind, ErrorKind::NotConnected);
    assert!(ctl.is_stopped());
    assert!(rec.calls().iter().any(|(_, c)| *c == Call::SecondStop));
}

#[test]
fn gaps_event_reports_each_pass_before_its_shots_and_once_at_the_end() {
    let dir = TempDir::new().unwrap();
    // Frames defocused from the seventh on, so gaps outlast both passes.
    let (_rig, rec) = connected(skip_config(&dir, Some(7), 1_000));
    let mut events = Vec::new();
    let targets = skipping(&[4], false);
    let ctl = control(&rec);
    let outcome = reshoot_run(&rec, &targets, 2, 0, &dir, false, &ctl, |e| events.push(e)).unwrap();
    let coverage = outcome.coverage.expect("the rig delivers frames");
    assert_eq!(coverage.passes.len(), 2);
    let label = "stops at the retry limit";
    assert_eq!(highest_pass(&dir), 2, "{label}");
    assert!(!coverage.remaining.is_empty(), "{label}");
    for gap in &coverage.remaining {
        let (from, to) = gap.positions_nm.expect("a run gap has rail positions");
        let width = from.abs_diff(to);
        assert!(width > 0 && width < 2 * MM as u64, "{label}: {gap:?}");
    }

    let reports: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            Event::Gaps(report) => Some(report.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(reports.len(), 3, "one per pass and the closing one");
    assert_eq!(reports[..2], coverage.passes[..]);
    let closing = &reports[2];
    assert_eq!(closing.pass, 3);
    assert_eq!(closing.gaps, coverage.remaining);
    assert!(closing.targets_nm.is_empty() && closing.too_narrow.is_empty());

    // Each report stands between the shots of the pass before and its own.
    let mut checks = 0;
    for event in &events {
        match event {
            Event::Gaps(_) => checks += 1,
            Event::Shot { record, .. } => assert_eq!(record.pass, checks, "{record:?}"),
            _ => {}
        }
    }
    assert!(matches!(events.last(), Some(Event::Gaps(_))));
}

#[test]
fn gaps_event_of_a_run_without_a_gap_is_the_closing_one_alone() {
    let dir = TempDir::new().unwrap();
    let (_rig, rec) = connected(config(&dir));
    let mut reports = Vec::new();
    let ctl = control(&rec);
    // Two targets on the same fixture frame leave nothing between them.
    reshoot_run(&rec, &[0, 1_000], 3, 0, &dir, false, &ctl, |e| {
        if let Event::Gaps(report) = e {
            reports.push(report);
        }
    })
    .unwrap();
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].pass, 1);
    assert!(reports[0].gaps.is_empty() && reports[0].targets_nm.is_empty());
}

#[test]
fn single_stack_relocates_frames_into_the_run_folder_once() {
    // The simulator writes into `out`; the run folder is another or that one.
    for folder_name in ["run", "out"] {
        let dir = TempDir::new().unwrap();
        let (_rig, rec) = connected(config(&dir));
        let folder = dir.path().join(folder_name);
        let targets = [0, MM, 2 * MM];
        second_axis::run(
            &rec.rig(true),
            None,
            &targets,
            &settings(0, 0),
            0,
            &folder,
            Start::Fresh,
            &control(&rec),
            |_| {},
        )
        .unwrap_or_else(|e| panic!("{folder_name}: {e}"));

        let log = log_in(&folder);
        let logged: BTreeSet<String> = log.shots.iter().filter_map(|s| s.frame.clone()).collect();
        assert_eq!(logged.len(), targets.len(), "{folder_name}");
        let files = |folder: &Path| -> BTreeSet<String> {
            fs::read_dir(folder)
                .unwrap()
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .filter(|name| name != CAPTURE_LOG)
                .collect()
        };
        // No second copy under a free name, and nothing left behind.
        assert_eq!(files(&folder), logged, "{folder_name}");
        if folder_name == "run" {
            assert!(files(&dir.path().join("out")).is_empty());
        } else {
            assert!(
                logged.iter().all(|name| !name.contains("-1.")),
                "{logged:?}"
            );
        }
    }
}

/// A frame source that notes every fire time and refuses one file per wait.
struct Refusing {
    inner: Arc<dyn FrameSource>,
    fired: Mutex<Vec<SystemTime>>,
    refused: Mutex<Vec<Rejected>>,
    waits: Mutex<u32>,
    fail_from: Option<u32>,
}

impl Refusing {
    fn over(inner: Arc<dyn FrameSource>, fail_from: Option<u32>) -> Arc<Self> {
        Arc::new(Self {
            inner,
            fired: Mutex::default(),
            refused: Mutex::default(),
            waits: Mutex::default(),
            fail_from,
        })
    }

    /// `rig` with this source as its frames.
    fn behind(self: &Arc<Self>, rig: Rig) -> Rig {
        Rig {
            frames: Some(Arc::clone(self) as Arc<dyn FrameSource>),
            ..rig
        }
    }
}

impl FrameSource for Refusing {
    fn capabilities(&self) -> FrameSourceCapabilities {
        self.inner.capabilities()
    }
    fn start(&self) -> Result<(), CaptureError> {
        self.inner.start()
    }
    fn stop(&self) -> Result<(), CaptureError> {
        self.inner.stop()
    }
    fn fired(&self, at: SystemTime) {
        self.fired.lock().unwrap().push(at);
    }
    fn take_rejected(&self) -> Vec<Rejected> {
        std::mem::take(&mut *self.refused.lock().unwrap())
    }
    fn next_frame(&self, timeout: Duration) -> Result<Frame, CaptureError> {
        let mut waits = self.waits.lock().unwrap();
        *waits += 1;
        self.refused.lock().unwrap().push(Rejected {
            path: PathBuf::from(format!("drop/foreign-{waits}.tif")),
            reason: "outside the window".to_string(),
        });
        if self.fail_from.is_some_and(|from| *waits >= from) {
            return Err(CaptureError::new(ErrorKind::NoFrameArrived, "none"));
        }
        self.inner.next_frame(timeout)
    }
}

/// A frame source that refuses a file and holds the frame back until the
/// refusal was reported.
struct Holding {
    inner: Arc<dyn FrameSource>,
    refused: Mutex<Vec<Rejected>>,
    reported: Mutex<mpsc::Receiver<()>>,
}

impl FrameSource for Holding {
    fn capabilities(&self) -> FrameSourceCapabilities {
        self.inner.capabilities()
    }
    fn start(&self) -> Result<(), CaptureError> {
        self.inner.start()
    }
    fn stop(&self) -> Result<(), CaptureError> {
        self.inner.stop()
    }
    fn take_rejected(&self) -> Vec<Rejected> {
        std::mem::take(&mut *self.refused.lock().unwrap())
    }
    fn next_frame(&self, timeout: Duration) -> Result<Frame, CaptureError> {
        self.refused.lock().unwrap().push(Rejected {
            path: PathBuf::from("drop/foreign.tif"),
            reason: "no capture time".to_string(),
        });
        self.reported
            .lock()
            .unwrap()
            .recv_timeout(timeout)
            .map_err(|_| CaptureError::new(ErrorKind::NoFrameArrived, "refusal not reported"))?;
        self.inner.next_frame(timeout)
    }
}

#[test]
fn a_refusal_is_reported_while_the_shot_still_waits_for_its_frame() {
    let targets = positions(0, 300_000, 300_000).unwrap();
    let dir = TempDir::new().unwrap();
    let (_rig, rec) = connected(config(&dir));
    let (report, reported) = mpsc::channel();
    let holding = Arc::new(Holding {
        inner: rec.frames.clone(),
        refused: Mutex::default(),
        reported: Mutex::new(reported),
    });
    let rig = Rig {
        frames: Some(holding as Arc<dyn FrameSource>),
        ..rec.rig(true)
    };
    let mut events = Vec::new();

    run(
        &rig,
        &targets,
        &settings(0, 0),
        &out(&dir),
        false,
        &control(&rec),
        |e| {
            if matches!(e, Event::Rejected(_)) {
                report.send(()).unwrap();
            }
            events.push(e);
        },
    )
    .unwrap();

    assert_eq!(rejected_names(&events).len(), 2, "each refusal once");
}

fn rejected_names(events: &[Event]) -> Vec<String> {
    events
        .iter()
        .filter_map(|event| match event {
            Event::Rejected(r) => Some(r.path.display().to_string()),
            _ => None,
        })
        .collect()
}

#[test]
fn fired_and_rejections_pass_through_wrapped_sources() {
    let targets = positions(0, 600_000, 300_000).unwrap();

    // The sequencer alone.
    let dir = TempDir::new().unwrap();
    let (_rig, rec) = connected(config(&dir));
    let plain = Refusing::over(rec.frames.clone(), None);
    let mut events = Vec::new();
    let before = SystemTime::now();
    run(
        &plain.behind(rec.rig(true)),
        &targets,
        &settings(0, 0),
        &out(&dir),
        false,
        &control(&rec),
        |e| events.push(e),
    )
    .unwrap();
    let stamps = plain.fired.lock().unwrap().clone();
    assert_eq!(stamps.len(), 3);
    assert!(
        stamps
            .iter()
            .all(|t| *t >= before && *t <= SystemTime::now())
    );
    assert!(stamps.windows(2).all(|w| w[0] <= w[1]));
    assert_eq!(rejected_names(&events).len(), 3);

    // Behind the second-axis relocation.
    let dir = TempDir::new().unwrap();
    let (_rig, rec) = connected(turntable(&dir, None));
    let stacked = Refusing::over(rec.frames.clone(), None);
    let mut events = Vec::new();
    second_axis::run(
        &stacked.behind(rec.rig(true)),
        Some(&plan(0, 90, 2)),
        &targets,
        &settings(0, 0),
        0,
        &out(&dir),
        Start::Fresh,
        &control(&rec),
        |e| events.push(e),
    )
    .unwrap();
    assert_eq!(stacked.fired.lock().unwrap().len(), 6);
    assert_eq!(
        rejected_names(&events),
        (1..=6)
            .map(|n| format!("drop/foreign-{n}.tif"))
            .collect::<Vec<_>>()
    );

    // Behind the search's recording.
    let dir = TempDir::new().unwrap();
    let (_rig, rec) = connected(config(&dir));
    let swept = Refusing::over(rec.frames.clone(), None);
    let mut events = Vec::new();
    focusforge_capture::search::run(
        &swept.behind(rec.rig(true)),
        0,
        600_000,
        300_000,
        &settings(0, 0),
        &out(&dir),
        &RunControl::new(rec.axis.clone()),
        |e| events.push(e),
    )
    .unwrap();
    assert_eq!(swept.fired.lock().unwrap().len(), 3);
    assert_eq!(rejected_names(&events).len(), 3);

    // A wait that fails still reports what the source refused meanwhile.
    let dir = TempDir::new().unwrap();
    let (_rig, rec) = connected(config(&dir));
    let failing = Refusing::over(rec.frames.clone(), Some(2));
    let mut events = Vec::new();
    let err = run(
        &failing.behind(rec.rig(true)),
        &targets,
        &settings(0, 0),
        &out(&dir),
        false,
        &control(&rec),
        |e| events.push(e),
    )
    .unwrap_err();
    assert!(matches!(err, SequenceError::Device { .. }), "{err:?}");
    assert_eq!(rejected_names(&events).len(), 2);
}

/// How a [`Losing`] source fails a shot.
#[derive(Clone, Copy)]
enum Loss {
    /// The wait ends with this kind.
    Error(ErrorKind),
    /// The delivered file is gone before anyone can store it.
    Vanished,
}

const MISSED: Loss = Loss::Error(ErrorKind::NoFrameArrived);

/// A frame source that fails shots at chosen rail positions. It takes the
/// frame from the simulator first, so none arrives late.
struct Losing {
    inner: Arc<dyn FrameSource>,
    axis: Arc<dyn Axis>,
    /// Failures left per rail position.
    left: Mutex<BTreeMap<i64, u32>>,
    loss: Loss,
    ties: bool,
}

impl FrameSource for Losing {
    fn capabilities(&self) -> FrameSourceCapabilities {
        self.inner.capabilities()
    }
    fn start(&self) -> Result<(), CaptureError> {
        self.inner.start()
    }
    fn stop(&self) -> Result<(), CaptureError> {
        self.inner.stop()
    }
    fn ties_frames_to_shots(&self) -> bool {
        self.ties
    }
    fn next_frame(&self, timeout: Duration) -> Result<Frame, CaptureError> {
        let frame = self.inner.next_frame(timeout)?;
        let at = self.axis.position()?;
        match self.left.lock().unwrap().get_mut(&at) {
            Some(left) if *left > 0 => *left -= 1,
            _ => return Ok(frame),
        }
        match self.loss {
            Loss::Error(kind) => Err(CaptureError::new(kind, "lost")),
            Loss::Vanished => {
                fs::remove_file(&frame.path).unwrap();
                Ok(frame)
            }
        }
    }
}

/// `rec`'s rig, losing the first `times` shots at each of `positions_nm`.
fn losing(rec: &Recorder, positions_nm: &[i64], times: u32, ties: bool, loss: Loss) -> Rig {
    Rig {
        frames: Some(Arc::new(Losing {
            inner: rec.frames.clone(),
            axis: rec.axis.clone(),
            left: Mutex::new(positions_nm.iter().map(|&nm| (nm, times)).collect()),
            loss,
            ties,
        })),
        ..rec.rig(true)
    }
}

/// A fresh closed-loop run of `rig` into `dir`.
fn closed_run(
    rig: &Rig,
    targets: &[i64],
    passes: u32,
    dir: &TempDir,
    control: &RunControl,
    on_event: impl FnMut(Event),
) -> Result<Outcome, ReshootError> {
    closed_loop::run(
        rig,
        targets,
        &settings(0, 0),
        passes,
        &out(dir),
        false,
        control,
        on_event,
    )
}

#[test]
fn reshoot_reshoots_positions_whose_frame_never_arrived() {
    // Rail positions in mm, in ascending order, whose first shot gets no frame,
    // and the run directions. Position 0 is lost on the first shot ascending and
    // on the last descending; position 7 lost on the last shot ascending covers
    // the high rail edge. Losing every one leaves the first check no frame to score.
    let every = [0, 1, 2, 3, 5, 6, 7];
    let both: &[bool] = &[false, true];
    let cases: [(&[i64], &[bool]); 5] = [
        (&[2], both),
        (&[0], both),
        (&[7], &[false]),
        (&[1, 5, 6], &[true]),
        (&every, &[false]),
    ];
    for (lost, directions) in cases {
        for &descending in directions {
            let case = format!("lost {lost:?}, descending {descending}");
            let dir = TempDir::new().unwrap();
            let (_rig, rec) = connected(skip_config(&dir, None, 1_000));
            let targets = skipping(&[4], descending);
            let mut dropped: Vec<i64> = lost.iter().map(|f| f * MM).collect();
            if descending {
                dropped.reverse();
            }
            let rig = losing(&rec, &dropped, 1, true, MISSED);
            let mut missed = Vec::new();
            let outcome = closed_run(&rig, &targets, 3, &dir, &control(&rec), |e| {
                if let Event::Shot {
                    record,
                    missed: Some(detail),
                    ..
                } = e
                {
                    missed.push((record.target_nm, record.pass, record.frame, detail));
                }
            })
            .unwrap_or_else(|e| panic!("{case}: {e}"));

            let expected: Vec<_> = dropped
                .iter()
                .map(|&at| (at, 0, None, "lost".to_string()))
                .collect();
            assert_eq!(missed, expected, "{case}");
            let log = read_log(&dir);
            let main = log.shots.iter().filter(|s| s.pass == 0).count();
            assert_eq!(main, targets.len(), "{case}: the main pass finished");

            let coverage = outcome.coverage.expect("the rig delivers frames");
            let first = &coverage.passes[0];
            assert_eq!(first.missing_nm, dropped, "{case}");
            let midpoints = first.gaps.iter().filter_map(|gap| gap.positions_nm);
            for at in midpoints
                .map(|(a, b)| (a + b) / 2)
                .chain(dropped.iter().copied())
            {
                assert!(first.targets_nm.contains(&at), "{case}: {at} {first:?}");
            }
            let mut ordered = first.targets_nm.clone();
            ordered.sort_unstable();
            ordered.dedup();
            if descending {
                ordered.reverse();
            }
            assert_eq!(first.targets_nm, ordered, "{case}: run order, no repeats");
            if lost == [2] {
                // The skipped step's gap is shot in the same pass.
                assert!(first.targets_nm.contains(&(4 * MM)), "{case}: {first:?}");
            }
            assert!(coverage.complete(), "{case}: {coverage:?}");
            for &target in &targets {
                assert!(
                    log.shots
                        .iter()
                        .any(|s| s.target_nm == target && s.frame.is_some()),
                    "{case}: {target} has no frame"
                );
            }
        }
    }
}

#[test]
fn reshoot_reports_positions_still_without_a_frame_after_the_last_pass() {
    const LOST: i64 = 900_000;
    for (limit, words) in [
        // Without a pass, the hole the lost frame leaves is a focus gap too.
        (
            0,
            "focus gaps remain and 1 position still without a frame after 0 re-shoot passes",
        ),
        (
            2,
            "1 position still without a frame after 2 re-shoot passes",
        ),
    ] {
        let dir = TempDir::new().unwrap();
        let (_rig, rec) = connected(config(&dir));
        let rig = losing(&rec, &[LOST], u32::MAX, true, MISSED);
        let outcome =
            closed_run(&rig, &stack_targets(), limit, &dir, &control(&rec), |_| {}).unwrap();
        let coverage = outcome.coverage.expect("the rig delivers frames");
        assert_eq!(coverage.passes.len(), limit as usize);
        for pass in &coverage.passes {
            assert!(pass.targets_nm.contains(&LOST), "limit {limit}: {pass:?}");
        }
        assert_eq!(coverage.missing_nm, [LOST], "limit {limit}");
        assert!(!coverage.complete());
        assert_eq!(coverage.verdict(), words);
        let at_lost: Vec<_> = read_log(&dir)
            .shots
            .into_iter()
            .filter(|s| s.target_nm == LOST)
            .map(|s| (s.pass, s.frame))
            .collect();
        let once_per_pass: Vec<_> = (0..=limit).map(|pass| (pass, None)).collect();
        assert_eq!(at_lost, once_per_pass, "limit {limit}");
    }
}

#[test]
fn missed_frame_continues_only_for_sources_that_tie_frames_to_shots() {
    const LOST: i64 = 300_000;
    let targets = positions(0, 600_000, 300_000).unwrap();

    // A source that does not tie, and another error from one that does.
    for (ties, kind) in [
        (false, ErrorKind::NoFrameArrived),
        (true, ErrorKind::TriggerFailed),
    ] {
        let dir = TempDir::new().unwrap();
        let (_rig, rec) = connected(config(&dir));
        let rig = losing(&rec, &[LOST], 1, ties, Loss::Error(kind));
        let err = run(
            &rig,
            &targets,
            &settings(0, 0),
            &out(&dir),
            false,
            &control(&rec),
            |_| {},
        )
        .unwrap_err();
        assert!(
            matches!(&err, SequenceError::Device { source, .. } if source.kind == kind),
            "{err}"
        );
        assert_eq!(read_log(&dir).shots.len(), 1);
    }

    // The sweep pairs frames with targets in order, so it stops on a miss.
    let dir = TempDir::new().unwrap();
    let (_rig, rec) = connected(config(&dir));
    let err = focusforge_capture::search::run(
        &losing(&rec, &[LOST], 1, true, MISSED),
        0,
        600_000,
        300_000,
        &settings(0, 0),
        &out(&dir),
        &RunControl::new(rec.axis.clone()),
        |_| {},
    )
    .unwrap_err();
    assert!(err.to_string().contains("no frame arrived"), "{err}");

    // Behind the second-axis relocation a miss still ends only its shot, and a
    // frame that cannot be moved into its position folder ends the run.
    for (loss, stored) in [(MISSED, true), (Loss::Vanished, false)] {
        let dir = TempDir::new().unwrap();
        let (_rig, rec) = connected(turntable(&dir, None));
        let result = second_axis::run(
            &losing(&rec, &[LOST], 1, true, loss),
            Some(&plan(0, 90, 2)),
            &targets,
            &settings(0, 0),
            0,
            &out(&dir),
            Start::Fresh,
            &control(&rec),
            |_| {},
        );
        match result {
            Ok(stacks) => assert!(stored && stacks.len() == 2),
            Err(err) => assert!(
                !stored && err.to_string().contains("frame not stored"),
                "{err}"
            ),
        }
    }
}

#[test]
fn resumed_run_reshoots_a_logged_shot_without_a_frame() {
    const LOST: i64 = 600_000;
    let dir = TempDir::new().unwrap();
    let (_rig, rec) = connected(config(&dir));
    let rig = losing(&rec, &[LOST], 1, true, MISSED);
    let ctl = control(&rec);
    closed_run(&rig, &stack_targets(), 2, &dir, &ctl, |e| {
        if matches!(
            e,
            Event::Shot {
                missed: Some(_),
                ..
            }
        ) {
            ctl.stop().unwrap();
        }
    })
    .unwrap_err();
    let stopped = read_log(&dir).shots;
    assert_eq!(stopped.len(), 3);
    assert_eq!((stopped[2].target_nm, &stopped[2].frame), (LOST, &None));

    let (_rig, rec) = connected(config(&dir));
    let ctl = control(&rec);
    let outcome = reshoot_run(&rec, &stack_targets(), 2, 0, &dir, true, &ctl, |_| {}).unwrap();
    let coverage = outcome.coverage.expect("the rig delivers frames");
    assert_eq!(coverage.passes[0].missing_nm, [LOST]);
    assert!(coverage.complete(), "{coverage:?}");
    let log = read_log(&dir).shots;
    assert_eq!(log[2], stopped[2], "the frame-less record is kept");
    let last = log.iter().rfind(|s| s.target_nm == LOST).unwrap();
    assert!(last.pass == 1 && last.frame.is_some(), "{last:?}");
}

/// A frame source that signals the start of one wait, can stop the run once
/// that wait has its frame, and notes whether it was stopped before the wait
/// returned.
struct Watched {
    inner: Arc<dyn FrameSource>,
    ties: bool,
    /// The watched wait, counted from 0.
    at: usize,
    started: mpsc::Sender<()>,
    stop_after: Option<Arc<RunControl>>,
    waits: AtomicUsize,
    stops: AtomicUsize,
    stopped_first: AtomicBool,
    delivered: Mutex<Option<PathBuf>>,
}

impl Watched {
    fn new(
        inner: Arc<dyn FrameSource>,
        ties: bool,
        at: usize,
        stop_after: Option<Arc<RunControl>>,
    ) -> (Arc<Self>, mpsc::Receiver<()>) {
        let (started, receiver) = mpsc::channel();
        let watched = Arc::new(Self {
            inner,
            ties,
            at,
            started,
            stop_after,
            waits: AtomicUsize::new(0),
            stops: AtomicUsize::new(0),
            stopped_first: AtomicBool::new(false),
            delivered: Mutex::new(None),
        });
        (watched, receiver)
    }
}

impl FrameSource for Watched {
    fn capabilities(&self) -> FrameSourceCapabilities {
        self.inner.capabilities()
    }
    fn start(&self) -> Result<(), CaptureError> {
        self.inner.start()
    }
    fn stop(&self) -> Result<(), CaptureError> {
        self.stops.fetch_add(1, Ordering::SeqCst);
        self.inner.stop()
    }
    fn ties_frames_to_shots(&self) -> bool {
        self.ties
    }
    fn next_frame(&self, timeout: Duration) -> Result<Frame, CaptureError> {
        let watched = self.waits.fetch_add(1, Ordering::SeqCst) == self.at;
        if watched {
            // Nobody listens in a case that stops from this thread.
            let _ = self.started.send(());
        }
        let result = self.inner.next_frame(timeout);
        if watched {
            self.stopped_first
                .store(self.stops.load(Ordering::SeqCst) > 0, Ordering::SeqCst);
            if let (Ok(frame), Some(control)) = (&result, &self.stop_after) {
                *self.delivered.lock().unwrap() = Some(frame.path.clone());
                control.stop().unwrap();
            }
        }
        result
    }
}

/// A frame timeout no test waits out.
fn patient() -> Settings {
    Settings {
        frame_timeout: Duration::from_secs(60),
        ..settings(0, 0)
    }
}

/// Runs `run` while another thread stops `control` once `started` signals.
fn stop_on_signal<T>(
    control: &RunControl,
    started: mpsc::Receiver<()>,
    run: impl FnOnce() -> T,
) -> T {
    thread::scope(|scope| {
        scope.spawn(move || {
            if started.recv_timeout(Duration::from_secs(30)).is_ok() {
                control.stop().unwrap();
            }
        });
        run()
    })
}

#[test]
fn stop_during_a_frame_wait_ends_the_run() {
    let targets = positions(0, 2 * MM, 250_000).unwrap();
    for (name, k, ties, frame_first) in [
        ("first wait", 0, false, false),
        ("untied source", 4, false, false),
        ("tied source", 4, true, false),
        ("frame before the stop", 4, false, true),
    ] {
        let dir = TempDir::new().unwrap();
        let (sim, rec) = connected(config(&dir));
        let ctl = Arc::new(control(&rec));
        let stop_after = frame_first.then(|| ctl.clone());
        let (watched, started) = Watched::new(rec.frames.clone(), ties, k, stop_after);
        let rig = Rig {
            frames: Some(watched.clone()),
            ..rec.rig(true)
        };
        if !frame_first && k == 0 {
            sim.inject(Fault::Misfire);
        }
        let mut missed = 0;
        let mut go = || {
            run(&rig, &targets, &patient(), &out(&dir), false, &ctl, |e| {
                if let Event::Shot {
                    done,
                    missed: detail,
                    ..
                } = e
                {
                    missed += usize::from(detail.is_some());
                    if !frame_first && done == k {
                        sim.inject(Fault::Misfire);
                    }
                }
            })
        };
        let err = if frame_first {
            go()
        } else {
            stop_on_signal(&ctl, started, go)
        }
        .unwrap_err();

        let logged = if frame_first { k + 1 } else { k };
        assert!(
            matches!(err, SequenceError::Stopped { done, .. } if done == logged),
            "{name}: {err}"
        );
        assert_eq!(missed, 0, "{name}: no shot reported without a frame");
        let log = read_log(&dir);
        let indices: Vec<usize> = log.shots.iter().map(|s| s.index).collect();
        assert_eq!(indices, (0..logged).collect::<Vec<_>>(), "{name}");
        assert!(log.shots.iter().all(|s| s.frame.is_some()), "{name}");
        if frame_first {
            let delivered = watched.delivered.lock().unwrap().clone().expect(name);
            assert_eq!(
                log.shots[k].frame.as_deref(),
                delivered.file_name().and_then(|n| n.to_str()),
                "{name}"
            );
        } else {
            assert!(
                watched.stopped_first.load(Ordering::SeqCst),
                "{name}: the wait returned without a source stop"
            );
            assert_eq!(
                watched.stops.load(Ordering::SeqCst),
                2,
                "{name}: one stop ends the wait, one ends the run"
            );
        }

        let (_sim, rec) = connected(config(&dir));
        let summary = run(
            &rec.rig(true),
            &targets,
            &patient(),
            &out(&dir),
            true,
            &control(&rec),
            |_| {},
        )
        .unwrap();
        assert_eq!(summary.taken, targets.len() - logged, "{name}");
        let log = read_log(&dir);
        let indices: Vec<usize> = log.shots.iter().map(|s| s.index).collect();
        assert_eq!(indices, (0..targets.len()).collect::<Vec<_>>(), "{name}");
        let names: BTreeSet<_> = log.shots.iter().filter_map(|s| s.frame.clone()).collect();
        assert_eq!(names.len(), targets.len(), "{name}: one frame per shot");
    }
}

#[test]
fn stop_during_a_reshoot_frame_wait_ends_the_pass() {
    let dir = TempDir::new().unwrap();
    let targets = skipping(&[4], false);
    let (sim, rec) = connected(skip_config(&dir, Some(7), 1_000));
    let ctl = control(&rec);
    // The main pass takes one wait per target; the next one is pass 1's first.
    let (watched, started) = Watched::new(rec.frames.clone(), false, targets.len(), None);
    let rig = Rig {
        frames: Some(watched.clone()),
        ..rec.rig(true)
    };
    let mut armed = false;
    let result = stop_on_signal(&ctl, started, || {
        closed_loop::run(
            &rig,
            &targets,
            &patient(),
            3,
            &out(&dir),
            false,
            &ctl,
            |e| {
                if matches!(e, Event::Gaps(_)) && !armed {
                    armed = true;
                    sim.inject(Fault::Misfire);
                }
            },
        )
    });
    assert!(
        matches!(
            result,
            Err(ReshootError::Sequence(SequenceError::Stopped {
                done: 0,
                ..
            }))
        ),
        "{result:?}"
    );
    assert!(
        watched.stopped_first.load(Ordering::SeqCst),
        "the wait returned without a source stop"
    );
    let log = read_log(&dir);
    let indices: Vec<usize> = log.shots.iter().map(|s| s.index).collect();
    assert_eq!(indices, (0..targets.len()).collect::<Vec<_>>());
    assert!(
        log.shots.iter().all(|s| s.pass == 0),
        "the awaited pass-1 shot is not logged"
    );
}

/// A frame source whose `start` fails with `kind`, or succeeds without one,
/// counting the calls to `stop`.
struct StartFails {
    inner: Arc<dyn FrameSource>,
    kind: Option<ErrorKind>,
    stops: AtomicUsize,
}

impl FrameSource for StartFails {
    fn capabilities(&self) -> FrameSourceCapabilities {
        self.inner.capabilities()
    }
    fn start(&self) -> Result<(), CaptureError> {
        match self.kind {
            Some(kind) => Err(CaptureError::new(kind, "no camera")),
            None => self.inner.start(),
        }
    }
    fn stop(&self) -> Result<(), CaptureError> {
        self.stops.fetch_add(1, Ordering::SeqCst);
        self.inner.stop()
    }
    fn next_frame(&self, timeout: Duration) -> Result<Frame, CaptureError> {
        self.inner.next_frame(timeout)
    }
}

#[test]
fn a_source_that_cannot_start_ends_runs_and_passes_and_a_started_one_is_stopped() {
    let targets = positions(0, MM, 500_000).unwrap();
    let dir = TempDir::new().unwrap();
    let (sim, recorder) = connected(config(&dir));
    let out = dir.path().join("out");
    let source = |kind| {
        Arc::new(StartFails {
            inner: sim.frame_source(),
            kind,
            stops: AtomicUsize::new(0),
        })
    };
    let rig = |frames: &Arc<StartFails>| Rig {
        frames: Some(frames.clone()),
        ..recorder.rig(false)
    };
    let attempt = |frames: &Arc<StartFails>, folder: &Path, resume| {
        let rig = rig(frames);
        let control = RunControl::for_rig(&rig);
        run(
            &rig,
            &targets,
            &settings(0, 0),
            folder,
            resume,
            &control,
            |_| {},
        )
    };
    let pass = |frames: &Arc<StartFails>| {
        let rig = rig(frames);
        let control = RunControl::for_rig(&rig);
        reshoot(
            &rig,
            &targets,
            1,
            &targets[..2],
            &settings(0, 0),
            &out,
            &control,
            |_| {},
        )
    };

    let working = source(None);
    attempt(&working, &out, false).unwrap();
    assert_eq!(working.stops.load(Ordering::SeqCst), 1);

    for kind in [ErrorKind::NotConnected, ErrorKind::Stopped] {
        let broken = source(Some(kind));
        let fresh = dir.path().join(format!("fresh-{kind:?}"));
        let errors = [
            (attempt(&broken, &fresh, false).unwrap_err(), 0, 3),
            (attempt(&broken, &out, true).unwrap_err(), 3, 3),
            (pass(&broken).unwrap_err(), 0, 2),
        ];
        for (err, done, total) in errors {
            let expected = if kind == ErrorKind::Stopped {
                format!("stopped after {done} of {total} shots")
            } else {
                "frame source: not connected: no camera".to_string()
            };
            assert_eq!(err.to_string(), expected);
        }
        assert_eq!(broken.stops.load(Ordering::SeqCst), 0, "never started");
    }

    sim.inject(Fault::RefuseMove);
    let failing = source(None);
    let err = pass(&failing).unwrap_err();
    assert!(matches!(err, SequenceError::Device { .. }), "{err}");
    assert_eq!(failing.stops.load(Ordering::SeqCst), 1);
}

/// An axis whose run is stopped as each move sets out: after the run's stop
/// check and before the axis takes the command.
struct StoppedAsItMoves {
    axis: Arc<dyn Axis>,
    control: OnceLock<Weak<RunControl>>,
}

impl Axis for StoppedAsItMoves {
    fn capabilities(&self) -> AxisCapabilities {
        self.axis.capabilities()
    }
    fn move_to(&self, target_nm: i64) -> Result<(), CaptureError> {
        if let Some(control) = self.control.get().and_then(Weak::upgrade) {
            control.stop()?;
        }
        self.axis.move_to(target_nm)
    }
    fn position(&self) -> Result<i64, CaptureError> {
        self.axis.position()
    }
    fn stop(&self) -> Result<(), CaptureError> {
        self.axis.stop()
    }
}

#[test]
fn a_stop_between_the_check_and_the_move_command_halts_that_move() {
    for second in [false, true] {
        let dir = TempDir::new().unwrap();
        let mut c = turntable(&dir, Some(18));
        c.axis.speed_range_nm_per_s = Some((MM as u64, MM as u64));
        let (_rig, rec) = connected(c);
        let mut rig = rec.rig(false);
        let moving = if second {
            rig.second_axis.clone().unwrap()
        } else {
            rig.axis.clone()
        };
        let wrapped = Arc::new(StoppedAsItMoves {
            axis: moving.clone(),
            control: OnceLock::new(),
        });
        if second {
            rig.second_axis = Some(wrapped.clone());
        } else {
            rig.axis = wrapped.clone();
        }
        let control = Arc::new(RunControl::for_rig(&rig));
        wrapped.control.set(Arc::downgrade(&control)).unwrap();

        // Either move takes 5 s when it runs whole.
        let target = if second { 90 } else { 5 * MM };
        let stopped = if second {
            matches!(
                second_axis::run(
                    &rig,
                    Some(&plan(target, 90, 2)),
                    &stack_targets(),
                    &settings(0, 0),
                    0,
                    &out(&dir),
                    Start::Fresh,
                    &control,
                    |_| {},
                ),
                Err(SecondAxisError::Run(ReshootError::Sequence(
                    SequenceError::Stopped { done: 0, .. }
                )))
            )
        } else {
            matches!(
                run(
                    &rig,
                    &[target],
                    &settings(0, 0),
                    &out(&dir),
                    false,
                    &control,
                    |_| {},
                ),
                Err(SequenceError::Stopped { done: 0, .. })
            )
        };
        assert!(stopped, "second axis: {second}");
        let at = moving.position().unwrap();
        assert!(
            at < target,
            "second axis: {second}: the whole move ran, to {at}"
        );
    }
}

/// An axis that keeps its stops and reports no travel range.
struct Unreported(std::sync::Arc<dyn focusforge_capture::Axis>);

impl focusforge_capture::Axis for Unreported {
    fn capabilities(&self) -> focusforge_capture::AxisCapabilities {
        focusforge_capture::AxisCapabilities {
            travel_nm: None,
            ..self.0.capabilities()
        }
    }

    fn move_to(&self, target_nm: i64) -> Result<(), focusforge_capture::CaptureError> {
        self.0.move_to(target_nm)
    }

    fn position(&self) -> Result<i64, focusforge_capture::CaptureError> {
        self.0.position()
    }

    fn stop(&self) -> Result<(), focusforge_capture::CaptureError> {
        self.0.stop()
    }
}

// tier: synthetic; layer: core integration
#[test]
fn sequencer_runs_from_a_stop_the_rail_does_not_report() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = config(&dir);
    c.axis.travel_nm = Some((0, 10 * MM));
    let (_rig, mut rec) = connected(c);
    rec.axis = std::sync::Arc::new(Unreported(rec.axis.clone()));

    // The run-up below the low stop is refused; the run starts without it.
    let targets = [0, 100_000];
    run_plain(&rec, false, &targets, &settings(0, 500_000), &dir).expect("the run starts");
    // The record keeps the refused run-up ahead of the two targets.
    assert_eq!(moves(&rec.calls()), [-500_000, 0, 100_000]);

    // A target outside is still refused.
    let outside = [0, -100_000];
    let second = tempfile::tempdir().unwrap();
    let err = run_plain(&rec, false, &outside, &settings(0, 500_000), &second).unwrap_err();
    assert!(
        matches!(&err, SequenceError::Device { source, .. } if source.kind == ErrorKind::OutOfTravel),
        "{err:?}"
    );
}

// tier: synthetic; layer: core integration
#[test]
fn sequencer_shortens_the_run_up_to_the_travel_end() {
    // Each range starts 0.2 mm inside one end, closer than the 0.5 mm run-up.
    for (targets, end) in [
        ([200_000, 300_000], 0),
        ([10 * MM - 200_000, 10 * MM - 300_000], 10 * MM),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let mut c = config(&dir);
        c.axis.travel_nm = Some((0, 10 * MM));
        let (_rig, rec) = connected(c);
        run_plain(&rec, false, &targets, &settings(0, 500_000), &dir).expect("the run starts");
        assert_eq!(moves(&rec.calls()), [end, targets[0], targets[1]]);
    }
}
