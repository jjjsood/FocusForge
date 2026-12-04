// SPDX-License-Identifier: GPL-3.0-or-later
//! An outer loop over a second axis: one complete focus stack per position,
//! each in its own folder of the capture folder with its own log. The loop
//! touches the second axis only through the [`Axis`] contract and the
//! capabilities it reports.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::ErrorKind as IoErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant, SystemTime};

use focusforge_core::params::{ParamDesc, ParamKind, ParamValue, ParamValues};
use focusforge_core::project::capture_log::CAPTURE_LOG;
use serde::{Deserialize, Serialize};

use crate::folder_watch::Rejected;
use crate::reshoot::{self, Outcome, ReshootError};
use crate::run_folder::{self, PLAN_FILE};
use crate::sequencer::{self, Event, InvalidRun, Rig, RunControl, SequenceError, Settings, Start};
use crate::{
    Axis, AxisCapabilities, CaptureError, ErrorKind, Frame, FrameSource, FrameSourceCapabilities,
};

/// Id of the first position.
pub const START_ID: &str = "second_axis_start";
/// Id of the distance between positions.
pub const STEP_ID: &str = "second_axis_step";
/// Id of the position count; 0 means no second axis.
pub const COUNT_ID: &str = "second_axis_count";

/// Bound of start and step; the queried travel of the axis is checked at run time.
const VALUE_BOUND: i64 = 1_000_000_000_000;

fn int(id: &str, label: &str, help: &str, (min, max): (i64, i64)) -> ParamDesc {
    ParamDesc {
        id: id.to_string(),
        label: label.to_string(),
        help: help.to_string(),
        kind: ParamKind::Int { min, max },
        default: ParamValue::Int(0),
        advanced: false,
        auto: None,
        host_default: None,
        stack_max: None,
    }
}

/// The second-axis plan's settings.
pub static SECOND_AXIS_PARAMS: LazyLock<Vec<ParamDesc>> = LazyLock::new(|| {
    vec![
        int(
            START_ID,
            "Start",
            "Where the second axis stands for the first focus stack, in the second axis's own \
             unit, as the backend reports it (e.g. degrees for a turntable).",
            (-VALUE_BOUND, VALUE_BOUND),
        ),
        int(
            STEP_ID,
            "Step",
            "Distance the second axis moves between focus stacks, in the second axis's own \
             unit, as the backend reports it (e.g. degrees for a turntable).",
            (-VALUE_BOUND, VALUE_BOUND),
        ),
        int(
            COUNT_ID,
            "Stacks",
            "How many focus stacks the run shoots, one per second-axis position, each in its \
             own folder. 0 shoots one stack and leaves the second axis alone.",
            (0, 10_000),
        ),
    ]
});

/// The positions of the second axis: `count` of them, from `start`, `step` apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Plan {
    pub start: i64,
    pub step: i64,
    pub count: u32,
}

impl Plan {
    /// The plan in values resolved against [`SECOND_AXIS_PARAMS`]; `None` for
    /// a count of 0.
    pub fn from_values(values: &ParamValues) -> Option<Self> {
        let number = |id: &str| {
            values
                .get(id)
                .and_then(ParamValue::as_i64)
                .expect("resolved against SECOND_AXIS_PARAMS")
        };
        let count = u32::try_from(number(COUNT_ID)).expect("the count is bounded to 0..=10000");
        (count > 0).then(|| Self {
            start: number(START_ID),
            step: number(STEP_ID),
            count,
        })
    }

    /// The second axis's value at position `index`.
    pub fn value(&self, index: usize) -> i64 {
        self.start
            .saturating_add(self.step.saturating_mul(index as i64))
    }
}

/// A plan refused before any device call.
#[derive(Debug, thiserror::Error)]
pub enum PlanError {
    #[error("the backend has no second axis")]
    NoSecondAxis,
    #[error("second axis position {value} {unit} is outside its travel of {lo} to {hi} {unit}")]
    OutOfTravel {
        value: i64,
        lo: i64,
        hi: i64,
        unit: String,
    },
    #[error(
        "a second axis step of {step} {unit} is below the axis's minimum step of {min_step} {unit}"
    )]
    StepBelowMinimum {
        step: u64,
        min_step: u64,
        unit: String,
    },
    #[error("the second axis step must not be 0 for {count} positions")]
    ZeroStep { count: u32 },
    #[error(transparent)]
    Focus(#[from] InvalidRun),
    #[error("{}: this position's folder already exists; resume it or use another folder", .0.display())]
    FolderExists(PathBuf),
}

#[derive(Debug, thiserror::Error)]
pub enum SecondAxisError {
    #[error(transparent)]
    Refused(#[from] PlanError),
    #[error(transparent)]
    Run(#[from] ReshootError),
}

impl From<SequenceError> for SecondAxisError {
    fn from(err: SequenceError) -> Self {
        Self::Run(err.into())
    }
}

/// One finished focus stack.
#[derive(Debug)]
pub struct Stack {
    /// Position index; 0 for the single stack of a run without a plan.
    pub index: usize,
    /// The second axis's value; `None` without a plan.
    pub second_axis: Option<i64>,
    /// Where the stack's frames and log are.
    pub folder: PathBuf,
    pub outcome: Outcome,
}

/// Start of every position folder's name.
pub(crate) const POSITION_PREFIX: &str = "position-";

/// Name of the folder of position `index` of `count`; the index is padded so
/// names sort in run order.
pub fn folder_name(index: usize, count: u32, value: i64, unit: &str) -> String {
    let width = count.to_string().len();
    let unit: String = unit.chars().filter(|c| c.is_alphanumeric()).collect();
    format!("{POSITION_PREFIX}{index:0width$}-{value}-{unit}")
}

/// A frame source that moves every frame it delivers into `folder`.
struct Relocating {
    inner: Arc<dyn FrameSource>,
    folder: PathBuf,
}

impl FrameSource for Relocating {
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
        let frame = self.inner.next_frame(timeout)?;
        let path = relocate(&frame.path, &self.folder).map_err(|e| {
            CaptureError::new(
                ErrorKind::FrameNotStored,
                format!("{}: {e}", frame.path.display()),
            )
        })?;
        Ok(Frame { path, ..frame })
    }

    fn ties_frames_to_shots(&self) -> bool {
        self.inner.ties_frames_to_shots()
    }

    fn fired(&self, at: SystemTime) {
        self.inner.fired(at);
    }

    fn set_clock_offset(&self, seconds: f64) {
        self.inner.set_clock_offset(seconds);
    }

    fn take_rejected(&self) -> Vec<Rejected> {
        self.inner.take_rejected()
    }
}

/// `rig` with every frame it delivers moved into `folder`.
fn delivering_into(rig: &Rig, folder: &Path) -> Rig {
    Rig {
        frames: rig.frames.as_ref().map(|inner| {
            Arc::new(Relocating {
                inner: Arc::clone(inner),
                folder: folder.to_path_buf(),
            }) as Arc<dyn FrameSource>
        }),
        ..rig.clone()
    }
}

/// Moves `from` into `folder` under a free name and returns the new path; a
/// file that already lies there stays and keeps its path.
fn relocate(from: &Path, folder: &Path) -> std::io::Result<PathBuf> {
    let name = from.file_name().expect("a frame path names a file");
    let own = folder.join(name);
    // Canonical paths, since a source may spell the folder differently.
    if own.exists() && fs::canonicalize(&own)? == fs::canonicalize(from)? {
        return Ok(from.to_path_buf());
    }
    let to = free_name(folder, name);
    match fs::rename(from, &to) {
        Err(e) if e.kind() == IoErrorKind::CrossesDevices => {
            fs::copy(from, &to)?;
            fs::remove_file(from)?;
        }
        moved => moved?,
    }
    Ok(to)
}

/// `name` in `folder`, or the first `<stem>-<n>.<ext>` that is free.
pub fn free_name(folder: &Path, name: &OsStr) -> PathBuf {
    let plain = folder.join(name);
    if !plain.exists() {
        return plain;
    }
    let path = Path::new(name);
    let stem = path.file_stem().unwrap_or(name);
    (1..)
        .map(|n| {
            let mut numbered = OsString::from(stem);
            numbered.push(format!("-{n}"));
            if let Some(extension) = path.extension() {
                numbered.push(".");
                numbered.push(extension);
            }
            folder.join(numbered)
        })
        .find(|candidate| !candidate.exists())
        .expect("an unbounded range has a free name")
}

/// A plan that passed [`check`].
struct Checked {
    axis: Arc<dyn Axis>,
    unit: String,
    /// One per position, in run order.
    folders: Vec<PathBuf>,
}

/// Refuses `plan` against the limits the second axis reports in `caps`; `None`
/// is a backend without a second axis. An unreported limit skips its check.
pub fn check_plan(plan: &Plan, caps: Option<&AxisCapabilities>) -> Result<(), PlanError> {
    let caps = caps.ok_or(PlanError::NoSecondAxis)?;
    let unit = || caps.unit.name().to_string();
    if plan.count > 1 {
        if plan.step == 0 {
            return Err(PlanError::ZeroStep { count: plan.count });
        }
        if let Some(min_step) = caps.min_step_nm.filter(|&m| plan.step.unsigned_abs() < m) {
            return Err(PlanError::StepBelowMinimum {
                step: plan.step.unsigned_abs(),
                min_step,
                unit: unit(),
            });
        }
    }
    if let Some((lo, hi)) = caps.travel_nm
        && let Some(value) = (0..plan.count as usize)
            .map(|i| plan.value(i))
            .find(|&v| v < lo || v > hi)
    {
        return Err(PlanError::OutOfTravel {
            value,
            lo,
            hi,
            unit: unit(),
        });
    }
    Ok(())
}

/// Refuses `plan` against the second axis's reported limits and the focus
/// targets.
fn check(
    rig: &Rig,
    plan: &Plan,
    targets: &[i64],
    settings: &Settings,
    out_dir: &Path,
    resume: bool,
) -> Result<Checked, PlanError> {
    let caps = rig.second_axis.as_ref().map(|axis| axis.capabilities());
    check_plan(plan, caps.as_ref())?;
    let (axis, caps) = rig
        .second_axis
        .clone()
        .zip(caps)
        .expect("check_plan refuses a rig without a second axis");
    let unit = caps.unit.name().to_string();
    sequencer::validate(targets, &rig.axis.capabilities(), settings.prerun_nm)?;
    let folders: Vec<PathBuf> = (0..plan.count as usize)
        .map(|i| out_dir.join(folder_name(i, plan.count, plan.value(i), &unit)))
        .collect();
    if !resume && let Some(existing) = folders.iter().find(|f| f.exists()) {
        return Err(PlanError::FolderExists(existing.clone()));
    }
    Ok(Checked {
        axis,
        unit,
        folders,
    })
}

/// Runs the focus stack over `targets` once into `out_dir`, the second axis left
/// alone, or, with a `plan`, once per second-axis position in its own folder of
/// `out_dir`: the axis moves, settles for `settings.settle`, and [`reshoot::run`]
/// shoots the stack with its own log; it never moves inside a stack. Every
/// frame ends up in its stack's folder. A fresh run with a plan records the plan
/// and targets in [`PLAN_FILE`]. A resume skips, without moving to them, the
/// positions before the last folder that exists and continues that one from its
/// log; with no position folder it starts at the first.
#[allow(clippy::too_many_arguments)]
pub fn run(
    rig: &Rig,
    plan: Option<&Plan>,
    targets: &[i64],
    settings: &Settings,
    passes: u32,
    out_dir: &Path,
    start: Start,
    control: &RunControl,
    mut on_event: impl FnMut(Event),
) -> Result<Vec<Stack>, SecondAxisError> {
    let resume = start == Start::Resume;
    let Some(plan) = plan else {
        let single = Rig {
            second_axis: None,
            ..delivering_into(rig, out_dir)
        };
        let outcome = reshoot::run(
            &single, targets, settings, passes, out_dir, resume, control, on_event,
        )?;
        return Ok(vec![Stack {
            index: 0,
            second_axis: None,
            folder: out_dir.to_path_buf(),
            outcome,
        }]);
    };
    let Checked {
        axis,
        unit,
        folders,
    } = check(rig, plan, targets, settings, out_dir, resume)?;
    let first = if resume {
        folders.iter().rposition(|f| f.exists()).unwrap_or(0)
    } else {
        fs::create_dir_all(out_dir)
            .and_then(|()| run_folder::write_plan(out_dir, plan, targets))
            .map_err(|source| SequenceError::Io {
                path: out_dir.join(PLAN_FILE),
                source,
            })?;
        0
    };
    let count = folders.len();
    let stopped = |index: usize| SequenceError::Stopped {
        done: index * targets.len(),
        total: count * targets.len(),
    };
    let mut stacks = Vec::new();
    for (index, folder) in folders.iter().enumerate().skip(first) {
        let announced = control.is_paused();
        if announced {
            on_event(Event::Paused);
        }
        let paused = control.wait_while_paused() || announced;
        if control.is_stopped() {
            return Err(stopped(index).into());
        }
        if paused {
            on_event(Event::Resumed);
        }
        let value = plan.value(index);
        on_event(Event::Position {
            index,
            count,
            value,
            unit: unit.clone(),
        });
        fs::create_dir_all(folder).map_err(|source| SequenceError::Io {
            path: folder.clone(),
            source,
        })?;
        axis.move_to(value).map_err(|source| match source.kind {
            ErrorKind::Stopped => stopped(index),
            _ => SequenceError::Device {
                during: "second axis move",
                source,
            },
        })?;
        if !control.wait_until(Instant::now() + settings.settle) {
            return Err(stopped(index).into());
        }
        let continuing = resume && index == first && folder.join(CAPTURE_LOG).is_file();
        let outcome = reshoot::run(
            &delivering_into(rig, folder),
            targets,
            settings,
            passes,
            folder,
            continuing,
            control,
            &mut on_event,
        )?;
        stacks.push(Stack {
            index,
            second_axis: Some(value),
            folder: folder.clone(),
            outcome,
        });
    }
    Ok(stacks)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A source that notes the clock offsets it is told.
    #[derive(Default)]
    struct Noting(std::sync::Mutex<Vec<f64>>);

    impl FrameSource for Noting {
        fn capabilities(&self) -> FrameSourceCapabilities {
            FrameSourceCapabilities::default()
        }
        fn start(&self) -> Result<(), CaptureError> {
            Ok(())
        }
        fn stop(&self) -> Result<(), CaptureError> {
            Ok(())
        }
        fn next_frame(&self, _: Duration) -> Result<Frame, CaptureError> {
            Err(CaptureError::new(ErrorKind::NoFrameArrived, "none"))
        }
        fn set_clock_offset(&self, seconds: f64) {
            self.0.lock().unwrap().push(seconds);
        }
    }

    #[test]
    fn relocating_forwards_a_clock_offset() {
        let inner = Arc::new(Noting::default());
        let relocating = Relocating {
            inner: inner.clone(),
            folder: PathBuf::new(),
        };
        relocating.set_clock_offset(12.5);
        assert_eq!(*inner.0.lock().unwrap(), [12.5]);
    }

    #[test]
    fn second_axis_params_are_paramdesc() {
        let ids: Vec<&str> = SECOND_AXIS_PARAMS.iter().map(|d| d.id.as_str()).collect();
        assert_eq!(ids, [START_ID, STEP_ID, COUNT_ID]);
        for desc in SECOND_AXIS_PARAMS.iter() {
            assert!(matches!(desc.kind, ParamKind::Int { .. }), "{}", desc.id);
            assert_eq!(desc.default, ParamValue::Int(0), "{}", desc.id);
        }
        for desc in &SECOND_AXIS_PARAMS[..2] {
            assert!(
                desc.help
                    .contains("in the second axis's own unit, as the backend reports it"),
                "{}",
                desc.help
            );
        }
        assert!(matches!(
            SECOND_AXIS_PARAMS[2].kind,
            ParamKind::Int {
                min: 0,
                max: 10_000
            }
        ));
    }

    #[test]
    fn plan_from_values_is_none_for_a_count_of_zero() {
        let mut values = ParamValues::new();
        values.insert(START_ID.to_string(), ParamValue::Int(10));
        values.insert(STEP_ID.to_string(), ParamValue::Int(-5));
        values.insert(COUNT_ID.to_string(), ParamValue::Int(0));
        assert_eq!(Plan::from_values(&values), None);
        values.insert(COUNT_ID.to_string(), ParamValue::Int(4));
        assert_eq!(
            Plan::from_values(&values),
            Some(Plan {
                start: 10,
                step: -5,
                count: 4
            })
        );
    }

    #[test]
    fn folder_names_pad_the_index_to_the_count_and_keep_letters_of_the_unit() {
        assert_eq!(folder_name(3, 12, 90, "degrees"), "position-03-90-degrees");
        assert_eq!(folder_name(0, 3, -45, "nm"), "position-0--45-nm");
        assert_eq!(folder_name(1, 3, 5, "deg/s"), "position-1-5-degs");
    }

    #[test]
    fn a_taken_frame_name_gets_a_numbered_suffix() {
        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("src");
        let folder = dir.path().join("position");
        fs::create_dir_all(&from).unwrap();
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("frame-0000.tif"), b"old").unwrap();
        fs::write(from.join("frame-0000.tif"), b"new").unwrap();
        let moved = relocate(&from.join("frame-0000.tif"), &folder).unwrap();
        assert_eq!(moved, folder.join("frame-0000-1.tif"));
        assert_eq!(fs::read(&moved).unwrap(), b"new");
        assert_eq!(fs::read(folder.join("frame-0000.tif")).unwrap(), b"old");
        assert!(!from.join("frame-0000.tif").exists());
    }

    fn turntable() -> AxisCapabilities {
        AxisCapabilities {
            unit: crate::AxisUnit::Named("degrees".to_string()),
            min_step_nm: Some(5),
            travel_nm: Some((0, 360)),
            ..AxisCapabilities::default()
        }
    }

    fn checked(start: i64, step: i64, count: u32) -> Result<(), PlanError> {
        check_plan(&Plan { start, step, count }, Some(&turntable()))
    }

    #[test]
    fn check_plan_refuses_a_backend_without_a_second_axis() {
        let plan = Plan {
            start: 0,
            step: 90,
            count: 4,
        };
        assert!(matches!(
            check_plan(&plan, None),
            Err(PlanError::NoSecondAxis)
        ));
    }

    #[test]
    fn check_plan_refuses_a_zero_step_only_for_two_or_more_positions() {
        assert!(matches!(
            checked(0, 0, 2),
            Err(PlanError::ZeroStep { count: 2 })
        ));
        checked(90, 0, 1).expect("one position needs no step");
    }

    #[test]
    fn check_plan_refuses_a_step_below_the_minimum_in_either_direction() {
        for step in [4, -4] {
            assert!(
                matches!(
                    checked(180, step, 2),
                    Err(PlanError::StepBelowMinimum {
                        step: 4,
                        min_step: 5,
                        ref unit,
                    }) if unit == "degrees"
                ),
                "{step}"
            );
        }
        checked(180, -5, 2).expect("the minimum step passes");
    }

    #[test]
    fn check_plan_names_the_first_position_outside_the_travel() {
        for (start, step, outside) in [(40, 60, 400), (100, -60, -20)] {
            assert!(
                matches!(
                    checked(start, step, 7),
                    Err(PlanError::OutOfTravel {
                        value,
                        lo: 0,
                        hi: 360,
                        ref unit,
                    }) if value == outside && unit == "degrees"
                ),
                "{start} by {step}"
            );
        }
    }

    #[test]
    fn check_plan_passes_a_plan_inside_the_travel_and_skips_unreported_limits() {
        checked(0, 90, 5).expect("both ends of the travel are inside it");
        checked(360, -90, 5).expect("downwards too");
        let silent = AxisCapabilities::default();
        let plan = Plan {
            start: -1000,
            step: 1,
            count: 3,
        };
        check_plan(&plan, Some(&silent)).expect("an unreported limit skips its check");
    }
}
