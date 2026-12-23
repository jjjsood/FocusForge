// SPDX-License-Identifier: GPL-3.0-only
//! The connection test and jogging against the simulated rig and wrapped
//! axes and triggers.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::Duration;

use focusforge_capture::sequencer::Rig;
use focusforge_capture::setup::{
    JOG_PARAMS, JogError, Outcome, Step, StepStatus, TestReport, connection_test, go_to, jog,
    jog_step_nm, verdict,
};
use focusforge_capture::simulator::{Fault, SimulatedRig, SimulatorConfig, connect};
use focusforge_capture::{
    Axis, AxisCapabilities, CaptureError, ErrorKind, Frame, FrameSource, FrameSourceCapabilities,
    Trigger, TriggerCapabilities,
};
use focusforge_core::params::ParamValue;
use tempfile::TempDir;

const MM: i64 = 1_000_000;
const TIMEOUT: Duration = Duration::from_millis(150);

fn frames_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/mantis-512/frames")
}

fn config(capture: &TempDir, exposure_end_known: bool) -> SimulatorConfig {
    let mut c = SimulatorConfig::new(frames_dir(), capture.path().join("capture"));
    c.axis = AxisCapabilities {
        min_step_nm: Some(1_000),
        travel_nm: Some((0, 5 * MM)),
        ..AxisCapabilities::default()
    };
    c.trigger = TriggerCapabilities {
        min_interval: None,
        exposure_end_known,
    };
    c.frame_source = FrameSourceCapabilities {
        reports_capture_time: true,
        can_request_capture: true,
    };
    c
}

fn rig_of(sim: &SimulatedRig) -> Rig {
    Rig {
        axis: sim.axis(),
        second_axis: None,
        trigger: sim.trigger(),
        frames: Some(sim.frame_source()),
    }
}

fn run(rig: &Rig) -> TestReport {
    connection_test(rig, TIMEOUT, || false, |_| {})
}

fn status<'a>(report: &'a TestReport, name: &str) -> &'a StepStatus {
    &report
        .steps
        .iter()
        .find(|s| s.name == name)
        .unwrap_or_else(|| panic!("no step {name}: {:?}", report.steps))
        .status
}

/// The simulator's frames with every capture time moved by `shift_s` seconds.
struct SkewedClock {
    inner: Arc<dyn FrameSource>,
    shift_s: i64,
}

impl FrameSource for SkewedClock {
    fn capabilities(&self) -> FrameSourceCapabilities {
        self.inner.capabilities()
    }
    fn start(&self) -> Result<(), CaptureError> {
        self.inner.start()
    }
    fn stop(&self) -> Result<(), CaptureError> {
        self.inner.stop()
    }
    fn next_frame(&self, timeout: Duration) -> Result<Frame, CaptureError> {
        let mut frame = self.inner.next_frame(timeout)?;
        let shift = Duration::from_secs(self.shift_s.unsigned_abs());
        frame.captured_at = frame.captured_at.map(|at| {
            if self.shift_s < 0 {
                at - shift
            } else {
                at + shift
            }
        });
        Ok(frame)
    }
}

#[test]
fn connection_test_measures_the_camera_clock_offset() {
    for shift_s in [3600i64, -3600] {
        let dir = TempDir::new().unwrap();
        let sim = connect(config(&dir, false)).unwrap();
        let mut rig = rig_of(&sim);
        rig.frames = Some(Arc::new(SkewedClock {
            inner: sim.frame_source(),
            shift_s,
        }));
        let report = run(&rig);
        assert_eq!(report.outcome, Outcome::Ok, "{:?}", report.steps);
        let offset = report.clock_offset_s.expect("the frame carries a time");
        assert!((offset - shift_s as f64).abs() < 2.0, "{shift_s}: {offset}");
        let StepStatus::Passed(detail) = status(&report, "frame") else {
            panic!("{:?}", report.steps);
        };
        assert!(
            detail.ends_with(&format!("camera clock {offset:+.3} s from this computer")),
            "{detail}"
        );
    }

    // A source that reports no capture time keeps the plain detail.
    let dir = TempDir::new().unwrap();
    let mut plain = config(&dir, false);
    plain.frame_source.reports_capture_time = false;
    let sim = connect(plain).unwrap();
    let report = run(&rig_of(&sim));
    assert_eq!(report.clock_offset_s, None);
    let StepStatus::Passed(detail) = status(&report, "frame") else {
        panic!("{:?}", report.steps);
    };
    assert!(
        detail.starts_with("received ") && !detail.contains("clock"),
        "{detail}"
    );
}

#[test]
fn connection_test_ok_on_simulator() {
    let dir = TempDir::new().unwrap();
    let sim = connect(config(&dir, false)).unwrap();
    let rig = rig_of(&sim);
    let mut seen = Vec::new();
    let report = connection_test(&rig, TIMEOUT, || false, |step| seen.push(step.name));
    assert_eq!(report.outcome, Outcome::Ok, "{:?}", report.steps);
    let names: Vec<_> = report.steps.iter().map(|s| s.name).collect();
    assert_eq!(
        names,
        [
            "capabilities",
            "move",
            "read-back",
            "fire",
            "frame",
            "return"
        ]
    );
    assert_eq!(seen, names, "every step is reported as it finishes");
    assert!(
        report
            .steps
            .iter()
            .all(|s| matches!(s.status, StepStatus::Passed(_)))
    );
    assert_eq!(report.target_nm, Some(report.start_nm.unwrap() + MM));
    assert_eq!(rig.axis.position().unwrap(), report.start_nm.unwrap());
}

#[test]
fn connection_test_named_outcome_per_fault() {
    // A missing frames folder fails at connect.
    let dir = TempDir::new().unwrap();
    let mut missing = config(&dir, false);
    missing.frames_dir = dir.path().join("absent");
    let err = connect(missing).expect_err("no frames folder");
    assert_eq!(
        Outcome::from_connect_error(err.kind),
        Outcome::DeviceNotFound
    );

    let cases = [
        (Fault::Disconnect, false, Outcome::DeviceNotResponding),
        (Fault::StuckAxis, false, Outcome::AxisDidNotMove),
        (Fault::RefuseMove, false, Outcome::AxisDidNotMove),
        (Fault::Misfire, true, Outcome::TriggerFailed),
        (Fault::Misfire, false, Outcome::NoFrameArrived),
    ];
    for (fault, exposure_end_known, expected) in cases {
        let dir = TempDir::new().unwrap();
        let sim = connect(config(&dir, exposure_end_known)).unwrap();
        let rig = rig_of(&sim);
        rig.axis.move_to(2 * MM).unwrap();
        sim.inject(fault);
        let report = run(&rig);
        assert_eq!(report.outcome, expected, "{fault:?}: {:?}", report.steps);
        if fault != Fault::Disconnect {
            assert_eq!(
                rig.axis.position().unwrap(),
                2 * MM,
                "{fault:?}: the axis returns to its start"
            );
            assert!(matches!(status(&report, "return"), StepStatus::Passed(_)));
        }
    }
}

/// A frame source that signals the start of a wait and notes whether it was
/// stopped before the wait returned.
struct Watched {
    inner: Arc<dyn FrameSource>,
    started: mpsc::Sender<()>,
    stops: AtomicUsize,
    stopped_first: AtomicBool,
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
    fn next_frame(&self, timeout: Duration) -> Result<Frame, CaptureError> {
        let _ = self.started.send(());
        let result = self.inner.next_frame(timeout);
        self.stopped_first
            .store(self.stops.load(Ordering::SeqCst) > 0, Ordering::SeqCst);
        result
    }
}

#[test]
fn stop_during_the_test_frame_wait_ends_the_test() {
    let dir = TempDir::new().unwrap();
    let sim = connect(config(&dir, false)).unwrap();
    let (started, waiting) = mpsc::channel();
    let watched = Arc::new(Watched {
        inner: sim.frame_source(),
        started,
        stops: AtomicUsize::new(0),
        stopped_first: AtomicBool::new(false),
    });
    let mut rig = rig_of(&sim);
    rig.frames = Some(watched.clone());
    sim.inject(Fault::Misfire);

    let halted = AtomicBool::new(false);
    let report = thread::scope(|scope| {
        let flag = &halted;
        scope.spawn(move || {
            if waiting.recv_timeout(Duration::from_secs(30)).is_ok() {
                flag.store(true, Ordering::SeqCst);
            }
        });
        connection_test(
            &rig,
            // No test waits this out.
            Duration::from_secs(60),
            || halted.load(Ordering::SeqCst),
            |_| {},
        )
    });

    assert_eq!(report.outcome, Outcome::Stopped, "{:?}", report.steps);
    assert!(
        matches!(
            status(&report, "frame"),
            StepStatus::Failed {
                outcome: Outcome::Stopped,
                ..
            }
        ),
        "{:?}",
        report.steps
    );
    assert!(
        watched.stopped_first.load(Ordering::SeqCst),
        "the wait returned without a source stop"
    );
    assert!(
        report.steps.iter().all(|s| s.name != "return"),
        "no move follows a stop: {:?}",
        report.steps
    );
}

/// Moves to the target `error_nm` away from it.
struct Sloppy {
    inner: Arc<dyn Axis>,
    error_nm: i64,
    caps: AxisCapabilities,
}

impl Axis for Sloppy {
    fn capabilities(&self) -> AxisCapabilities {
        self.caps.clone()
    }
    fn move_to(&self, target_nm: i64) -> Result<(), CaptureError> {
        self.inner.move_to(target_nm + self.error_nm)
    }
    fn position(&self) -> Result<i64, CaptureError> {
        self.inner.position()
    }
    fn stop(&self) -> Result<(), CaptureError> {
        self.inner.stop()
    }
}

/// Follows the first move and ignores every later one.
struct StuckAfterFirstMove {
    inner: Arc<dyn Axis>,
    moved: AtomicBool,
}

impl Axis for StuckAfterFirstMove {
    fn capabilities(&self) -> AxisCapabilities {
        self.inner.capabilities()
    }
    fn move_to(&self, target_nm: i64) -> Result<(), CaptureError> {
        if self.moved.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        self.inner.move_to(target_nm)
    }
    fn position(&self) -> Result<i64, CaptureError> {
        self.inner.position()
    }
    fn stop(&self) -> Result<(), CaptureError> {
        self.inner.stop()
    }
}

struct NoTrigger;

impl Trigger for NoTrigger {
    fn capabilities(&self) -> TriggerCapabilities {
        TriggerCapabilities::default()
    }
    fn fire(&self) -> Result<(), CaptureError> {
        Err(CaptureError::new(
            ErrorKind::Unsupported,
            "no trigger wired",
        ))
    }
}

#[test]
fn connection_test_respects_capabilities() {
    // At the top of the travel the test moves down.
    let dir = TempDir::new().unwrap();
    let sim = connect(config(&dir, false)).unwrap();
    let rig = rig_of(&sim);
    rig.axis.move_to(5 * MM).unwrap();
    let report = run(&rig);
    assert_eq!(report.outcome, Outcome::Ok);
    assert_eq!(report.target_nm, Some(4 * MM));

    // No travel reported: up.
    let dir = TempDir::new().unwrap();
    let mut c = config(&dir, false);
    c.axis.travel_nm = None;
    let sim = connect(c).unwrap();
    let report = run(&rig_of(&sim));
    assert_eq!(report.target_nm, Some(MM));

    // A trigger that cannot fire leaves the fire and frame steps unchecked,
    // with or without a frame source.
    for frames in [true, false] {
        let dir = TempDir::new().unwrap();
        let sim = connect(config(&dir, false)).unwrap();
        let mut rig = rig_of(&sim);
        rig.trigger = Arc::new(NoTrigger);
        if !frames {
            rig.frames = None;
        }
        let report = run(&rig);
        assert_eq!(
            status(&report, "fire"),
            &StepStatus::NotChecked("no trigger wired".into())
        );
        assert_eq!(
            status(&report, "frame"),
            &StepStatus::NotChecked("the trigger could not fire".into())
        );
        assert_eq!(report.outcome, Outcome::CapabilityMissing);
        assert_eq!(
            verdict(&report.steps, report.outcome).to_string(),
            "Trigger cannot fire: no trigger wired"
        );
    }

    // No frame source: the frame step is unchecked and the test still passes.
    let dir = TempDir::new().unwrap();
    let sim = connect(config(&dir, false)).unwrap();
    let mut rig = rig_of(&sim);
    rig.frames = None;
    let report = run(&rig);
    assert!(matches!(status(&report, "fire"), StepStatus::Passed(_)));
    assert_eq!(
        status(&report, "frame"),
        &StepStatus::NotChecked("no frame source".into())
    );
    assert_eq!(report.outcome, Outcome::Ok);
    assert_eq!(
        verdict(&report.steps, report.outcome).to_string(),
        "Passed, frame not checked: this rig has no frame source"
    );

    // A failed step decides the outcome before an unchecked one.
    let dir = TempDir::new().unwrap();
    let sim = connect(config(&dir, false)).unwrap();
    let mut rig = rig_of(&sim);
    rig.frames = None;
    rig.axis = Arc::new(StuckAfterFirstMove {
        inner: sim.axis(),
        moved: AtomicBool::new(false),
    });
    let report = run(&rig);
    assert_eq!(
        status(&report, "frame"),
        &StepStatus::NotChecked("no frame source".into())
    );
    assert!(matches!(
        status(&report, "return"),
        StepStatus::Failed { .. }
    ));
    assert_eq!(report.outcome, Outcome::AxisDidNotMove);
    assert!(
        verdict(&report.steps, report.outcome)
            .to_string()
            .starts_with("Failed at return: ")
    );

    // A read-back off by the reported resolution passes; by more it fails.
    for (error_nm, expected) in [(5, Outcome::Ok), (6, Outcome::AxisDidNotMove)] {
        let dir = TempDir::new().unwrap();
        let sim = connect(config(&dir, false)).unwrap();
        let mut rig = rig_of(&sim);
        let caps = AxisCapabilities {
            resolution_pm: Some(5_000),
            ..sim.axis().capabilities()
        };
        rig.axis = Arc::new(Sloppy {
            inner: sim.axis(),
            error_nm,
            caps,
        });
        assert_eq!(run(&rig).outcome, expected, "error {error_nm} nm");
    }
}

fn step(name: &'static str, status: StepStatus) -> Step {
    Step { name, status }
}

#[test]
fn verdict_is_words_for_every_outcome() {
    let passed = |name| step(name, StepStatus::Passed("fine".into()));
    for outcome in Outcome::ALL {
        let failed = |name| {
            step(
                name,
                StepStatus::Failed {
                    outcome,
                    detail: format!("{name} broke"),
                },
            )
        };
        let v = verdict(&[passed("capabilities"), failed("read-back")], outcome);
        let text = v.to_string();
        assert!(!v.headline.is_empty(), "{outcome}");
        assert_ne!(v.headline, outcome.id(), "{outcome}");
        match outcome {
            Outcome::Ok => assert_eq!(text, "Passed"),
            Outcome::Stopped => assert_eq!(text, "Test stopped"),
            _ => {
                assert!(text.contains("read-back"), "{outcome}: {text}");
                assert!(text.contains("read-back broke"), "{outcome}: {text}");
                // A failure the caller reports before any step ran.
                let text = verdict(&[failed("connect")], outcome).to_string();
                assert!(text.contains("connect broke"), "{outcome}: {text}");
            }
        }

        // No failed step: still words, never the bare id.
        let bare = verdict(&[passed("capabilities")], outcome);
        assert!(!bare.headline.is_empty(), "{outcome}");
        assert!(
            outcome == Outcome::Ok || bare.headline != outcome.id(),
            "{outcome}"
        );
    }
}

#[test]
fn jog_steps_fine_and_limits() {
    let defaults: Vec<_> = JOG_PARAMS
        .iter()
        .map(|d| (d.id.as_str(), &d.default))
        .collect();
    assert_eq!(
        defaults,
        [
            ("jog_step_um", &ParamValue::Float(100.0)),
            ("fine_jog_step_um", &ParamValue::Float(2.0)),
        ]
    );

    let dir = TempDir::new().unwrap();
    let mut c = config(&dir, false);
    c.axis.travel_nm = Some((0, 10 * MM));
    c.axis.min_step_nm = Some(5_000);
    let sim = connect(c).unwrap();
    let axis = sim.axis();
    axis.move_to(5 * MM).unwrap();

    let moved = jog(&*axis, 3, 100_000, || false).unwrap();
    assert_eq!((moved.from_nm, moved.to_nm), (5 * MM, 5 * MM + 300_000));
    assert!(!moved.raised);

    let moved = jog(&*axis, -4, 100_000, || false).unwrap();
    assert_eq!(moved.to_nm, 5 * MM - 100_000);
    assert_eq!(axis.position().unwrap(), moved.to_nm);

    // The fine step of 2 um is below the minimum step of 5 um.
    let moved = jog(&*axis, 3, 2_000, || false).unwrap();
    assert!(moved.raised);
    assert_eq!(moved.step_nm, 5_000);
    assert_eq!(moved.to_nm - moved.from_nm, 15_000);

    let before = axis.position().unwrap();
    let err = jog(&*axis, 1000, 100_000, || false).expect_err("past the top");
    assert!(matches!(
        err,
        JogError::OutOfTravel { lo_nm: 0, hi_nm, .. } if hi_nm == 10 * MM
    ));
    assert_eq!(axis.position().unwrap(), before, "no move was issued");
    assert!(matches!(
        jog(&*axis, -1000, 100_000, || false),
        Err(JogError::OutOfTravel { .. })
    ));
}

#[test]
fn jog_step_reads_the_coarse_and_fine_values() {
    let values = [("jog_step_um".to_string(), ParamValue::Float(250.0))].into();
    assert_eq!(jog_step_nm(&values, false), 250_000);
    assert_eq!(jog_step_nm(&values, true), 2_000);
}

/// An axis halted as each move sets out: the halt and its stop land after the
/// caller's check and before the axis takes the command.
struct HaltedAsItMoves {
    inner: Arc<dyn Axis>,
    halted: AtomicBool,
}

impl Axis for HaltedAsItMoves {
    fn capabilities(&self) -> AxisCapabilities {
        self.inner.capabilities()
    }
    fn move_to(&self, target_nm: i64) -> Result<(), CaptureError> {
        self.halted.store(true, Ordering::SeqCst);
        self.inner.stop()?;
        self.inner.move_to(target_nm)
    }
    fn position(&self) -> Result<i64, CaptureError> {
        self.inner.position()
    }
    fn stop(&self) -> Result<(), CaptureError> {
        self.inner.stop()
    }
}

#[test]
fn a_halt_between_the_check_and_the_move_command_halts_that_move() {
    for case in ["connection test", "jog", "go-to"] {
        let dir = TempDir::new().unwrap();
        let mut c = config(&dir, false);
        c.axis.travel_nm = Some((0, 10 * MM));
        // Every move below takes over 5 s when it runs whole.
        c.axis.speed_range_nm_per_s = Some((100_000, 100_000));
        let sim = connect(c).unwrap();
        let axis = Arc::new(HaltedAsItMoves {
            inner: sim.axis(),
            halted: AtomicBool::new(false),
        });
        let halted = || axis.halted.load(Ordering::SeqCst);
        let stopped = |err| matches!(err, JogError::Axis(e) if e.kind == ErrorKind::Stopped);
        match case {
            "connection test" => {
                let mut rig = rig_of(&sim);
                rig.axis = axis.clone();
                let report = connection_test(&rig, TIMEOUT, halted, |_| {});
                assert_eq!(report.outcome, Outcome::Stopped, "{case}");
            }
            "jog" => {
                let err = jog(&*axis, 1, MM.unsigned_abs(), halted).expect_err(case);
                assert!(stopped(err), "{case}");
            }
            _ => {
                let err = go_to(&*axis, MM, halted).expect_err(case);
                assert!(stopped(err), "{case}");
            }
        }
        let at = axis.position().unwrap();
        assert!(at < MM, "{case}: the whole move ran, to {at} nm");
    }
}
