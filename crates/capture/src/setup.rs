// SPDX-License-Identifier: GPL-3.0-only
//! Rig setup through the contracts only: a connection test that ends in one
//! named [`Outcome`], and jogging inside the axis's reported travel.

use std::fmt;
use std::sync::LazyLock;
use std::time::{Duration, SystemTime};

use focusforge_core::params::{ParamDesc, ParamValue, ParamValues};

use crate::folder_watch::Rejected;
use crate::sequencer::{Rig, await_frame, move_unless_halted};
use crate::{Axis, AxisCapabilities, CaptureError, ErrorKind};

/// Distance the connection test moves the axis.
const TEST_MOVE_NM: i64 = 1_000_000;

/// How a connection test ended; the ids are stable and printed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Ok,
    /// The profile names a backend this binary was built without.
    BackendNotAvailable,
    DeviceNotFound,
    DeviceNotResponding,
    /// The axis read back a position other than the commanded one, or refused the move.
    AxisDidNotMove,
    TriggerFailed,
    NoFrameArrived,
    /// The trigger cannot fire, or a step failed because the backend reports no
    /// such capability.
    CapabilityMissing,
    DriverProtocolError,
    /// The test was stopped before it finished.
    Stopped,
}

impl Outcome {
    /// Every outcome, in the order the documentation lists them.
    pub const ALL: [Outcome; 10] = [
        Outcome::Ok,
        Outcome::BackendNotAvailable,
        Outcome::DeviceNotFound,
        Outcome::DeviceNotResponding,
        Outcome::AxisDidNotMove,
        Outcome::TriggerFailed,
        Outcome::NoFrameArrived,
        Outcome::CapabilityMissing,
        Outcome::DriverProtocolError,
        Outcome::Stopped,
    ];

    pub fn id(self) -> &'static str {
        match self {
            Outcome::Ok => "ok",
            Outcome::BackendNotAvailable => "backend-not-available",
            Outcome::DeviceNotFound => "device-not-found",
            Outcome::DeviceNotResponding => "device-not-responding",
            Outcome::AxisDidNotMove => "axis-did-not-move",
            Outcome::TriggerFailed => "trigger-failed",
            Outcome::NoFrameArrived => "no-frame-arrived",
            Outcome::CapabilityMissing => "capability-missing",
            Outcome::DriverProtocolError => "driver-protocol-error",
            Outcome::Stopped => "stopped",
        }
    }

    /// The outcome of a failure while connecting: a device that is not there
    /// is `device-not-found`, anything else as after connecting.
    pub fn from_connect_error(kind: ErrorKind) -> Outcome {
        match kind {
            ErrorKind::NotConnected => Outcome::DeviceNotFound,
            other => Outcome::from_error(other),
        }
    }

    /// The outcome of a failed call on a connected device.
    pub fn from_error(kind: ErrorKind) -> Outcome {
        match kind {
            ErrorKind::NotConnected | ErrorKind::Timeout => Outcome::DeviceNotResponding,
            ErrorKind::Stopped => Outcome::Stopped,
            ErrorKind::RefusedMove | ErrorKind::OutOfTravel => Outcome::AxisDidNotMove,
            ErrorKind::TriggerFailed => Outcome::TriggerFailed,
            ErrorKind::NoFrameArrived | ErrorKind::FrameNotStored => Outcome::NoFrameArrived,
            ErrorKind::Unsupported => Outcome::CapabilityMissing,
            ErrorKind::Protocol => Outcome::DriverProtocolError,
        }
    }
}

impl fmt::Display for Outcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.id())
    }
}

/// What became of one step of the connection test.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StepStatus {
    Passed(String),
    Failed {
        outcome: Outcome,
        detail: String,
    },
    /// The step was skipped, with the reason. A rig without a frame source
    /// still passes; a trigger that cannot fire does not.
    NotChecked(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Step {
    pub name: &'static str,
    pub status: StepStatus,
}

impl fmt::Display for Step {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.status {
            StepStatus::Passed(detail) => write!(f, "{}: ok, {detail}", self.name),
            StepStatus::Failed { outcome, detail } => {
                write!(f, "{}: failed ({outcome}), {detail}", self.name)
            }
            StepStatus::NotChecked(why) => write!(f, "{}: not checked: {why}", self.name),
        }
    }
}

/// A finished test in words: what the test ended as, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verdict {
    pub headline: String,
    pub reason: Option<String>,
}

impl fmt::Display for Verdict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.reason {
            Some(reason) => write!(f, "{}: {reason}", self.headline),
            None => f.write_str(&self.headline),
        }
    }
}

/// The words for a test that ended `outcome` after `steps`.
pub fn verdict(steps: &[Step], outcome: Outcome) -> Verdict {
    let say = |headline: &str, reason: Option<&str>| Verdict {
        headline: headline.to_string(),
        reason: reason.map(str::to_string),
    };
    let unchecked = |name| {
        steps.iter().find_map(|s| match &s.status {
            StepStatus::NotChecked(why) if s.name == name => Some(why.as_str()),
            _ => None,
        })
    };
    match outcome {
        Outcome::Ok if unchecked("frame").is_some() => say(
            "Passed, frame not checked",
            Some("this rig has no frame source"),
        ),
        Outcome::Ok => say("Passed", None),
        Outcome::Stopped => say("Test stopped", None),
        _ => {
            let failed = steps.iter().find_map(|s| match &s.status {
                StepStatus::Failed { detail, .. } => Some((s.name, detail.as_str())),
                _ => None,
            });
            if let Some((name, detail)) = failed {
                return say(&format!("Failed at {name}"), Some(detail));
            }
            if let Some(why) = unchecked("fire") {
                return say("Trigger cannot fire", Some(why));
            }
            let id = outcome.id().replace('-', " ");
            let mut chars = id.chars();
            let first = chars.next().map(|c| c.to_ascii_uppercase());
            say(&first.into_iter().chain(chars).collect::<String>(), None)
        }
    }
}

/// The steps that ran and the one outcome they add up to.
#[derive(Debug, Clone, PartialEq)]
pub struct TestReport {
    pub steps: Vec<Step>,
    pub outcome: Outcome,
    /// Where the axis was before the test; `None` when it could not be read.
    pub start_nm: Option<i64>,
    /// Where the test commanded the axis.
    pub target_nm: Option<i64>,
    /// The camera's clock minus this computer's, from the test shot's capture
    /// time; `None` when the frame carried none.
    pub clock_offset_s: Option<f64>,
    /// The files the frame source refused while the test waited for its frame.
    pub rejected: Vec<Rejected>,
}

struct Recorder<F> {
    steps: Vec<Step>,
    clock_offset_s: Option<f64>,
    rejected: Vec<Rejected>,
    /// A step ended stopped.
    stopped: bool,
    on_step: F,
}

impl<F: FnMut(&Step)> Recorder<F> {
    fn push(&mut self, name: &'static str, status: StepStatus) {
        let step = Step { name, status };
        (self.on_step)(&step);
        self.steps.push(step);
    }

    fn fail(&mut self, name: &'static str, err: &CaptureError) {
        self.stopped |= err.kind == ErrorKind::Stopped;
        self.push(
            name,
            StepStatus::Failed {
                outcome: Outcome::from_error(err.kind),
                detail: err.to_string(),
            },
        );
    }
}

/// Read-back tolerance: the reported resolution rounded up to nanometres,
/// else the minimum step, else exact.
fn tolerance_nm(caps: &AxisCapabilities) -> u64 {
    caps.resolution_pm
        .map(|pm| pm.div_ceil(1000))
        .or(caps.min_step_nm)
        .unwrap_or(0)
}

/// The names of the connection test's steps, in the order they run.
pub const STEP_NAMES: [&str; 6] = [
    "capabilities",
    "move",
    "read-back",
    "fire",
    "frame",
    "return",
];

/// Moves the axis 1 mm (down when the travel has no room above), reads the
/// position back, fires the trigger and waits up to `frame_timeout` for one
/// frame, then returns the axis to where it started. The return is attempted
/// after every failed step once the start was read, except after a step that
/// ended stopped: no move follows a stop. `on_step` sees each step as it
/// finishes.
///
/// `halted` serves a caller that stops the axis from another thread: no step
/// after `capabilities` starts once it reads true, a halt during the frame wait
/// ends that wait, and the report then ends [`Outcome::Stopped`] unless a step
/// failed with another outcome.
pub fn connection_test(
    rig: &Rig,
    frame_timeout: Duration,
    halted: impl Fn() -> bool,
    on_step: impl FnMut(&Step),
) -> TestReport {
    let mut rec = Recorder {
        steps: Vec::new(),
        clock_offset_s: None,
        rejected: Vec::new(),
        stopped: false,
        on_step,
    };
    let axis_caps = rig.axis.capabilities();
    let trigger_caps = rig.trigger.capabilities();
    let frame_caps = rig.frames.as_ref().map(|f| f.capabilities());
    rec.push(
        "capabilities",
        StepStatus::Passed(format!(
            "travel {}, trigger {}, frame source {}",
            axis_caps.travel_nm.map_or_else(
                || "not reported".to_string(),
                |(lo, hi)| format!("{lo} to {hi} nm")
            ),
            if trigger_caps.exposure_end_known {
                "reports exposure end"
            } else {
                "request only"
            },
            if frame_caps.is_some() {
                "present"
            } else {
                "absent"
            },
        )),
    );

    let mut start_nm = None;
    let mut target_nm = None;
    match rig.axis.position() {
        Err(err) => rec.fail("move", &err),
        Ok(start) => {
            start_nm = Some(start);
            let target = match axis_caps.travel_nm {
                Some((_, hi)) if start + TEST_MOVE_NM > hi => start - TEST_MOVE_NM,
                _ => start + TEST_MOVE_NM,
            };
            target_nm = Some(target);
            if halted() {
                let err = CaptureError::new(ErrorKind::Stopped, "the test was stopped");
                rec.fail("move", &err);
            } else {
                drive(
                    rig,
                    &mut rec,
                    &axis_caps,
                    start,
                    target,
                    frame_timeout,
                    &halted,
                );
            }
        }
    }

    if let Some(start) = start_nm.filter(|_| !rec.stopped && !halted()) {
        let returned = move_unless_halted(rig.axis.as_ref(), start, &halted)
            .and_then(|()| rig.axis.position())
            .map(|at| (at, tolerance_nm(&axis_caps)));
        match returned {
            Ok((at, tol)) if at.abs_diff(start) <= tol => {
                rec.push("return", StepStatus::Passed(format!("axis at {at} nm")));
            }
            Ok((at, _)) => rec.push(
                "return",
                StepStatus::Failed {
                    outcome: Outcome::AxisDidNotMove,
                    detail: format!("axis at {at} nm, expected {start} nm"),
                },
            ),
            Err(err) => rec.fail("return", &err),
        }
    }
    if let Some(frames) = &rig.frames {
        // Best effort: the test is over, a stop that fails changes no result.
        let _ = frames.stop();
    }

    let outcome = rec
        .steps
        .iter()
        .find_map(|s| match &s.status {
            StepStatus::Failed { outcome, .. } => Some(*outcome),
            _ => None,
        })
        .or_else(|| halted().then_some(Outcome::Stopped))
        .or_else(|| {
            rec.steps
                .iter()
                .any(|s| s.name == "fire" && matches!(s.status, StepStatus::NotChecked(_)))
                .then_some(Outcome::CapabilityMissing)
        })
        .unwrap_or(Outcome::Ok);
    TestReport {
        steps: rec.steps,
        outcome,
        start_nm,
        target_nm,
        clock_offset_s: rec.clock_offset_s,
        rejected: rec.rejected,
    }
}

/// The move, read-back, fire and frame steps; ends at the first failure, or
/// before the next step once `halted` reads true.
fn drive<F: FnMut(&Step)>(
    rig: &Rig,
    rec: &mut Recorder<F>,
    axis_caps: &AxisCapabilities,
    start: i64,
    target: i64,
    frame_timeout: Duration,
    halted: &impl Fn() -> bool,
) {
    if let Err(err) = move_unless_halted(rig.axis.as_ref(), target, halted) {
        return rec.fail("move", &err);
    }
    rec.push(
        "move",
        StepStatus::Passed(format!("commanded {target} nm from {start} nm")),
    );
    if halted() {
        return;
    }
    match rig.axis.position() {
        Err(err) => return rec.fail("read-back", &err),
        Ok(at) if at.abs_diff(target) > tolerance_nm(axis_caps) => {
            return rec.push(
                "read-back",
                StepStatus::Failed {
                    outcome: Outcome::AxisDidNotMove,
                    detail: format!("axis reads {at} nm after a move to {target} nm"),
                },
            );
        }
        Ok(at) => rec.push("read-back", StepStatus::Passed(format!("axis at {at} nm"))),
    }
    if halted() {
        return;
    }

    // Started before the fire so the frame it makes is not missed.
    if let Some(frames) = &rig.frames
        && let Err(err) = frames.start()
    {
        return rec.fail("frame", &err);
    }
    let stamp = SystemTime::now();
    match rig.trigger.fire() {
        Ok(()) => rec.push("fire", StepStatus::Passed("trigger fired".into())),
        Err(err) if err.kind == ErrorKind::Unsupported => {
            rec.push("fire", StepStatus::NotChecked(err.detail));
            return rec.push(
                "frame",
                StepStatus::NotChecked("the trigger could not fire".into()),
            );
        }
        Err(err) => return rec.fail("fire", &err),
    }
    if halted() {
        return;
    }
    let Some(frames) = &rig.frames else {
        return rec.push("frame", StepStatus::NotChecked("no frame source".into()));
    };
    let arrived = await_frame(frames.as_ref(), frame_timeout, halted, |rejected| {
        rec.rejected.push(rejected);
    });
    match arrived {
        Ok(frame) => {
            let mut detail = format!("received {}", frame.path.display());
            if let Some(at) = frame.captured_at {
                let offset = match at.duration_since(stamp) {
                    Ok(ahead) => ahead.as_secs_f64(),
                    Err(behind) => -behind.duration().as_secs_f64(),
                };
                detail.push_str(&format!("; camera clock {offset:+.3} s from this computer"));
                rec.clock_offset_s = Some(offset);
            } else if let Some(note) = frames.untimed_frame_note() {
                detail.push_str("; ");
                detail.push_str(note);
            }
            rec.push("frame", StepStatus::Passed(detail));
        }
        Err(err) => rec.fail("frame", &err),
    }
}

/// The jog settings: a coarse and a fine step, in micrometres.
pub static JOG_PARAMS: LazyLock<Vec<ParamDesc>> = LazyLock::new(|| {
    vec![
        ParamDesc::float(
            "jog_step_um",
            "Coarse step (µm)",
            "Distance of one step of a jog.",
            (1.0, 10_000.0, 1.0),
            true,
            100.0,
        ),
        ParamDesc::float(
            "fine_jog_step_um",
            "Fine step (µm)",
            "Distance of one step of a fine jog, for the last few micrometres. A step below \
             the axis's minimum step is raised to it.",
            (0.1, 100.0, 0.1),
            true,
            2.0,
        ),
    ]
});

/// The step in nanometres from values merged over [`JOG_PARAMS`]; a key the
/// values omit takes its default.
pub fn jog_step_nm(values: &ParamValues, fine: bool) -> u64 {
    let id = if fine {
        "fine_jog_step_um"
    } else {
        "jog_step_um"
    };
    let um = values
        .get(id)
        .and_then(ParamValue::as_f64)
        .or_else(|| {
            JOG_PARAMS
                .iter()
                .find(|d| d.id == id)
                .and_then(|d| d.default.as_f64())
        })
        .expect("jog parameters declare a numeric default");
    (um * 1000.0).round() as u64
}

/// A finished jog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Jogged {
    pub from_nm: i64,
    pub to_nm: i64,
    /// The step used, after the minimum-step clamp.
    pub step_nm: u64,
    /// Whether the requested step was below the axis's minimum step.
    pub raised: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum JogError {
    #[error("a jog to {target_nm} nm would leave the axis travel of {lo_nm} to {hi_nm} nm")]
    OutOfTravel {
        target_nm: i64,
        lo_nm: i64,
        hi_nm: i64,
    },
    #[error(transparent)]
    Axis(#[from] CaptureError),
}

/// Moves the axis by `steps` (signed) of `step_nm`, the step raised to the
/// axis's minimum step when below it. A target outside the reported travel is
/// refused before any move. Positions are read back from the axis. `halted`
/// serves a caller that stops the axis from another thread: a move it halts
/// ends stopped.
pub fn jog(
    axis: &dyn Axis,
    steps: i64,
    step_nm: u64,
    halted: impl Fn() -> bool,
) -> Result<Jogged, JogError> {
    let caps = axis.capabilities();
    let effective = caps.min_step_nm.map_or(step_nm, |min| step_nm.max(min));
    let from_nm = axis.position()?;
    let step = i64::try_from(effective).unwrap_or(i64::MAX);
    let target_nm = from_nm.saturating_add(step.saturating_mul(steps));
    check_travel(&caps, target_nm)?;
    move_unless_halted(axis, target_nm, halted)?;
    Ok(Jogged {
        from_nm,
        to_nm: axis.position()?,
        step_nm: effective,
        raised: effective != step_nm,
    })
}

/// Moves the axis to `target_nm` and returns the position read back. A target
/// outside the reported travel is refused before any move. `halted` is as for
/// [`jog`].
pub fn go_to(axis: &dyn Axis, target_nm: i64, halted: impl Fn() -> bool) -> Result<i64, JogError> {
    check_travel(&axis.capabilities(), target_nm)?;
    move_unless_halted(axis, target_nm, halted)?;
    Ok(axis.position()?)
}

fn check_travel(caps: &AxisCapabilities, target_nm: i64) -> Result<(), JogError> {
    match caps.travel_nm {
        Some((lo_nm, hi_nm)) if target_nm < lo_nm || target_nm > hi_nm => {
            Err(JogError::OutOfTravel {
                target_nm,
                lo_nm,
                hi_nm,
            })
        }
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::path::Path;
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::simulator::{SimulatorConfig, connect};

    #[test]
    fn step_names_list_every_step_a_passing_test_runs_in_order() {
        let frames = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/mantis-512/frames");
        let out = tempfile::tempdir().unwrap();
        let sim = connect(SimulatorConfig::new(frames, out.path().to_path_buf()))
            .expect("the simulator connects");
        let rig = Rig {
            axis: sim.axis(),
            second_axis: None,
            trigger: sim.trigger(),
            frames: Some(sim.frame_source()),
        };
        let report = connection_test(&rig, Duration::from_secs(5), || false, |_| {});
        assert_eq!(report.outcome, Outcome::Ok, "{:?}", report.steps);
        let names: Vec<&str> = report.steps.iter().map(|s| s.name).collect();
        assert_eq!(names, STEP_NAMES);
    }

    const MM: i64 = 1_000_000;

    fn sim_axis(travel_nm: Option<(i64, i64)>) -> (tempfile::TempDir, Arc<dyn Axis>) {
        let frames = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/mantis-512/frames");
        let out = tempfile::tempdir().unwrap();
        let mut config = SimulatorConfig::new(frames, out.path().to_path_buf());
        config.axis.travel_nm = travel_nm;
        let sim = connect(config).expect("the simulator connects");
        (out, sim.axis())
    }

    #[test]
    fn go_to_reaches_a_target_inside_the_travel() {
        let (_out, axis) = sim_axis(Some((-MM, MM)));
        assert_eq!(go_to(&*axis, -MM / 2, || false).unwrap(), -MM / 2);
        assert_eq!(axis.position().unwrap(), -MM / 2);
        assert_eq!(
            go_to(&*axis, MM, || false).unwrap(),
            MM,
            "the top end is inside"
        );
    }

    #[test]
    fn go_to_refuses_a_target_outside_the_travel_without_moving() {
        let (_out, axis) = sim_axis(Some((-MM, MM)));
        axis.move_to(MM / 4).unwrap();
        assert_eq!(
            go_to(&*axis, MM + 1, || false),
            Err(JogError::OutOfTravel {
                target_nm: MM + 1,
                lo_nm: -MM,
                hi_nm: MM,
            })
        );
        assert!(matches!(
            go_to(&*axis, -2 * MM, || false),
            Err(JogError::OutOfTravel { target_nm, .. }) if target_nm == -2 * MM
        ));
        assert_eq!(axis.position().unwrap(), MM / 4, "no move was issued");
    }

    #[test]
    fn go_to_moves_anywhere_when_the_travel_is_not_reported() {
        let (_out, axis) = sim_axis(None);
        assert_eq!(go_to(&*axis, 500 * MM, || false).unwrap(), 500 * MM);
        assert_eq!(go_to(&*axis, -500 * MM, || false).unwrap(), -500 * MM);
    }

    /// An axis that notes each commanded target; with `ends` every move fails
    /// with that error.
    struct NotedAxis {
        inner: Arc<dyn Axis>,
        ends: Option<ErrorKind>,
        targets: Mutex<Vec<i64>>,
    }

    impl Axis for NotedAxis {
        fn capabilities(&self) -> AxisCapabilities {
            self.inner.capabilities()
        }

        fn move_to(&self, target_nm: i64) -> Result<(), CaptureError> {
            self.targets.lock().unwrap().push(target_nm);
            if let Some(kind) = self.ends {
                return Err(CaptureError::new(kind, "scripted"));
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

    #[test]
    fn outcome_from_every_error_kind() {
        use ErrorKind as E;
        use Outcome as O;
        // The kind, its outcome after connecting and while connecting.
        let table = [
            (E::NotConnected, O::DeviceNotResponding, O::DeviceNotFound),
            (E::Timeout, O::DeviceNotResponding, O::DeviceNotResponding),
            (E::RefusedMove, O::AxisDidNotMove, O::AxisDidNotMove),
            (E::OutOfTravel, O::AxisDidNotMove, O::AxisDidNotMove),
            (E::TriggerFailed, O::TriggerFailed, O::TriggerFailed),
            (E::NoFrameArrived, O::NoFrameArrived, O::NoFrameArrived),
            (E::Stopped, O::Stopped, O::Stopped),
            (E::Unsupported, O::CapabilityMissing, O::CapabilityMissing),
            (E::Protocol, O::DriverProtocolError, O::DriverProtocolError),
        ];
        for (kind, connected, connecting) in table {
            assert_eq!(Outcome::from_error(kind), connected, "{kind:?}");
            assert_eq!(
                Outcome::from_connect_error(kind),
                connecting,
                "{kind:?} while connecting"
            );
        }
        assert_eq!(Outcome::Stopped.id(), "stopped");
        assert!(Outcome::ALL.contains(&Outcome::Stopped));
        let ids: std::collections::HashSet<_> = Outcome::ALL.iter().map(|o| o.id()).collect();
        assert_eq!(ids.len(), 10);
    }

    #[test]
    fn connection_test_halted_after_each_step_ends_stopped() {
        use Outcome::{AxisDidNotMove, Stopped};
        struct Case {
            name: &'static str,
            move_ends: Option<ErrorKind>,
            frame_source: bool,
            halt_after: Option<&'static str>,
            /// The recorded steps are `STEP_NAMES` up to this many.
            steps: usize,
            failed: Option<(&'static str, Outcome)>,
            targets: &'static [i64],
            outcome: Outcome,
        }
        let halted_after = |name, steps| Case {
            name,
            move_ends: None,
            frame_source: true,
            halt_after: Some(name),
            steps,
            failed: None,
            targets: &[MM],
            outcome: Stopped,
        };
        let cases = [
            Case {
                name: "a move ends stopped",
                move_ends: Some(ErrorKind::Stopped),
                halt_after: None,
                failed: Some(("move", Stopped)),
                ..halted_after("move", 2)
            },
            Case {
                failed: Some(("move", Stopped)),
                targets: &[],
                ..halted_after("capabilities", 2)
            },
            halted_after("move", 2),
            halted_after("read-back", 3),
            halted_after("fire", 4),
            halted_after("frame", 5),
            Case {
                name: "no frame source, halted after fire",
                frame_source: false,
                ..halted_after("fire", 4)
            },
            Case {
                name: "a halt beats a step that was not checked",
                frame_source: false,
                ..halted_after("frame", 5)
            },
            Case {
                name: "a refused move before the halt",
                move_ends: Some(ErrorKind::RefusedMove),
                failed: Some(("move", AxisDidNotMove)),
                outcome: AxisDidNotMove,
                ..halted_after("move", 2)
            },
        ];
        for case in cases {
            let name = case.name;
            let frames =
                Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/mantis-64/frames");
            let out = tempfile::tempdir().unwrap();
            let sim = connect(SimulatorConfig::new(frames, out.path().to_path_buf()))
                .expect("the simulator connects");
            let axis = Arc::new(NotedAxis {
                inner: sim.axis(),
                ends: case.move_ends,
                targets: Mutex::default(),
            });
            let rig = Rig {
                axis: Arc::clone(&axis) as Arc<dyn Axis>,
                second_axis: None,
                trigger: sim.trigger(),
                frames: case.frame_source.then(|| sim.frame_source()),
            };
            let halted = Cell::new(false);
            let report = connection_test(
                &rig,
                Duration::from_secs(5),
                || halted.get(),
                |step| halted.set(halted.get() || Some(step.name) == case.halt_after),
            );
            let names: Vec<&str> = report.steps.iter().map(|s| s.name).collect();
            assert_eq!(names, STEP_NAMES[..case.steps], "{name}");
            let failed: Vec<(&str, Outcome)> = report
                .steps
                .iter()
                .filter_map(|s| match &s.status {
                    StepStatus::Failed { outcome, .. } => Some((s.name, *outcome)),
                    _ => None,
                })
                .collect();
            assert_eq!(failed, Vec::from_iter(case.failed), "{name}");
            assert_eq!(*axis.targets.lock().unwrap(), case.targets, "{name}");
            assert_eq!(report.outcome, case.outcome, "{name}");
        }
    }
}
