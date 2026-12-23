// SPDX-License-Identifier: GPL-3.0-only
//! Runs an ordered list of target positions through an axis, a trigger and an
//! optional frame source: backlash prerun, settle, shot, shot completion and
//! one log record per shot. It uses only the contracts of this crate and the
//! capabilities they report.

use std::collections::BTreeSet;
use std::fs::{File, OpenOptions};
use std::io::{ErrorKind as IoErrorKind, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use focusforge_core::params::{ParamDesc, ParamValue, ParamValues};
use focusforge_core::project::capture_log::{
    self, CAPTURE_LOG, CAPTURE_LOG_VERSION, CaptureLogError, CaptureRecord, ShotRecord,
};
use focusforge_core::project::manifest::SecondAxisValue;
use focusforge_core::step_plan;
use std::sync::LazyLock;

use crate::folder_watch::Rejected;
use crate::reshoot::PassReport;
use crate::{Axis, AxisCapabilities, CaptureError, ErrorKind, Frame, FrameSource, Trigger};

/// The sequencer's settings.
pub static SEQUENCER_PARAMS: LazyLock<Vec<ParamDesc>> = LazyLock::new(|| {
    vec![
        ParamDesc::float(
            "settle_s",
            "Wait before shot (s)",
            "Wait after each move before the trigger fires, so the rig stops vibrating.",
            (0.0, 60.0, 0.1),
            false,
            1.0,
        ),
        ParamDesc::float(
            "prerun_mm",
            "Backlash prerun (mm)",
            "Distance the axis overshoots against the run direction before the first shot, \
             so every shot position is approached from the same side.",
            (0.0, 20.0, 0.1),
            false,
            0.5,
        ),
        ParamDesc::float(
            "post_shot_s",
            "Wait after shot (s)",
            "Wait after the trigger fires when no frame source reports the frame; the axis \
             does not move before it has passed.",
            (0.0, 60.0, 0.1),
            false,
            1.0,
        ),
        ParamDesc::float(
            "frame_timeout_s",
            "Max wait for frame (s)",
            "How long to wait for a frame after the trigger fired before the shot counts as \
             failed.",
            (0.1, 3600.0, 1.0),
            false,
            30.0,
        ),
    ]
});

/// [`SEQUENCER_PARAMS`] as durations and nanometres.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Settings {
    pub settle: Duration,
    pub prerun_nm: u64,
    pub post_shot: Duration,
    pub frame_timeout: Duration,
}

impl Settings {
    /// Reads values resolved against [`SEQUENCER_PARAMS`].
    pub fn from_values(values: &ParamValues) -> Self {
        let number = |id: &str| {
            values
                .get(id)
                .and_then(ParamValue::as_f64)
                .expect("resolved against SEQUENCER_PARAMS")
        };
        Self {
            settle: Duration::from_secs_f64(number("settle_s")),
            prerun_nm: (number("prerun_mm") * 1_000_000.0).round() as u64,
            post_shot: Duration::from_secs_f64(number("post_shot_s")),
            frame_timeout: Duration::from_secs_f64(number("frame_timeout_s")),
        }
    }
}

/// A run refused before any device call.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum InvalidRun {
    #[error("the position list is empty")]
    NoTargets,
    #[error("the step must be positive, got {step_nm} nm")]
    NonPositiveStep { step_nm: i64 },
    #[error("a step of {step_nm} nm is below the axis's minimum step of {min_step_nm} nm")]
    StepBelowMinimum { step_nm: u64, min_step_nm: u64 },
    #[error("target {position_nm} nm is outside the axis travel of {lo_nm} to {hi_nm} nm")]
    TargetOutOfTravel {
        position_nm: i64,
        lo_nm: i64,
        hi_nm: i64,
    },
}

/// The positions from `start_nm` toward `end_nm` in steps of `step_nm`, the
/// last clamped to `end_nm`: [`step_plan::frame_count`] of them, so a run takes
/// the frame count a plan prints. Equal ends give one position.
pub fn positions(start_nm: i64, end_nm: i64, step_nm: i64) -> Result<Vec<i64>, InvalidRun> {
    let step = u64::try_from(step_nm)
        .ok()
        .filter(|&s| s > 0)
        .ok_or(InvalidRun::NonPositiveStep { step_nm })?;
    let range = end_nm.abs_diff(start_nm);
    let sign: i128 = if end_nm >= start_nm { 1 } else { -1 };
    Ok((0..step_plan::frame_count(range, step))
        .map(|i| {
            let offset = (i as u128 * step as u128).min(range as u128);
            (start_nm as i128 + sign * offset as i128) as i64
        })
        .collect())
}

/// Refuses a position list the axis cannot run, from the capabilities it
/// reports. An unreported capability skips its check. The backlash run-up is
/// not checked: a run shortens it to the travel.
pub fn validate(targets: &[i64], caps: &AxisCapabilities) -> Result<(), InvalidRun> {
    if targets.is_empty() {
        return Err(InvalidRun::NoTargets);
    }
    if let Some(min_step_nm) = caps.min_step_nm {
        for pair in targets.windows(2) {
            let step_nm = pair[0].abs_diff(pair[1]);
            if step_nm < min_step_nm {
                return Err(InvalidRun::StepBelowMinimum {
                    step_nm,
                    min_step_nm,
                });
            }
        }
    }
    if let Some((lo_nm, hi_nm)) = caps.travel_nm {
        let outside = |p: i64| p < lo_nm || p > hi_nm;
        if let Some(&position_nm) = targets.iter().find(|&&t| outside(t)) {
            return Err(InvalidRun::TargetOutOfTravel {
                position_nm,
                lo_nm,
                hi_nm,
            });
        }
    }
    Ok(())
}

/// Sign of the run: descending when the last target lies below the first.
pub(crate) fn direction(first: i64, last: i64) -> i64 {
    if last < first { -1 } else { 1 }
}

fn prerun_point(target: i64, dir: i64, prerun_nm: u64) -> i64 {
    target.saturating_sub(dir.saturating_mul(prerun_nm as i64))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Flow {
    Running,
    Paused,
    Stopped,
}

/// What pause, resume and stop act on, from any thread. A stopped control
/// stays stopped.
pub struct RunControl {
    axes: Vec<Arc<dyn Axis>>,
    flow: Mutex<Flow>,
    changed: Condvar,
}

impl RunControl {
    pub fn new(axis: Arc<dyn Axis>) -> Self {
        Self::over(vec![axis])
    }

    /// A control that halts every axis of `rig`.
    pub fn for_rig(rig: &Rig) -> Self {
        Self::over(
            std::iter::once(&rig.axis)
                .chain(&rig.second_axis)
                .cloned()
                .collect(),
        )
    }

    /// A control that halts every axis in `axes`.
    pub fn over(axes: Vec<Arc<dyn Axis>>) -> Self {
        Self {
            axes,
            flow: Mutex::new(Flow::Running),
            changed: Condvar::new(),
        }
    }

    fn flow(&self) -> MutexGuard<'_, Flow> {
        self.flow.lock().expect("run control is never poisoned")
    }

    fn set(&self, from: Flow, to: Flow) {
        let mut flow = self.flow();
        if *flow == from {
            *flow = to;
            self.changed.notify_all();
        }
    }

    /// Takes effect at the next shot boundary.
    pub fn pause(&self) {
        self.set(Flow::Running, Flow::Paused);
    }

    pub fn resume(&self) {
        self.set(Flow::Paused, Flow::Running);
    }

    pub fn toggle_pause(&self) {
        let paused = *self.flow() == Flow::Paused;
        if paused {
            self.resume();
        } else {
            self.pause();
        }
    }

    /// Ends the run and halts every axis from the calling thread, so a blocked
    /// move ends at once; a run waiting for a frame ends that wait too. Every
    /// axis is asked even when one refuses; the first refusal is returned, and
    /// the run is stopped either way.
    pub fn stop(&self) -> Result<(), CaptureError> {
        {
            let mut flow = self.flow();
            *flow = Flow::Stopped;
            self.changed.notify_all();
        }
        let stopped: Vec<_> = self.axes.iter().map(|axis| axis.stop()).collect();
        stopped.into_iter().collect()
    }

    pub fn is_stopped(&self) -> bool {
        *self.flow() == Flow::Stopped
    }

    pub(crate) fn is_paused(&self) -> bool {
        *self.flow() == Flow::Paused
    }

    /// Blocks while paused, after calling `on_pause`; true if it was paused.
    /// The flow is read once, so no pause blocks unannounced.
    pub(crate) fn wait_while_paused(&self, on_pause: impl FnOnce()) -> bool {
        if !self.is_paused() {
            return false;
        }
        on_pause();
        drop(
            self.changed
                .wait_while(self.flow(), |f| *f == Flow::Paused)
                .expect("run control is never poisoned"),
        );
        true
    }

    /// Sleeps until `deadline`; false when a stop ended the wait early.
    pub(crate) fn wait_until(&self, deadline: Instant) -> bool {
        let mut flow = self.flow();
        loop {
            if *flow == Flow::Stopped {
                return false;
            }
            let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                return true;
            };
            flow = self
                .changed
                .wait_timeout(flow, left)
                .expect("run control is never poisoned")
                .0;
        }
    }
}

/// The devices of a run.
#[derive(Clone)]
pub struct Rig {
    pub axis: Arc<dyn Axis>,
    /// Present when the backend reports a second axis.
    pub second_axis: Option<Arc<dyn Axis>>,
    pub trigger: Arc<dyn Trigger>,
    pub frames: Option<Arc<dyn FrameSource>>,
}

/// Progress, in the order it happens.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// A pause took effect; the run waits before the next move.
    Paused,
    Resumed,
    /// The second axis starts toward position `index` of `count`, at `value`
    /// in `unit`.
    Position {
        index: usize,
        count: usize,
        value: i64,
        unit: String,
    },
    /// A shot is logged. `done` counts all logged shots, `total` the targets.
    Shot {
        done: usize,
        total: usize,
        record: ShotRecord,
        /// The frame source's detail when no frame arrived for this shot.
        missed: Option<String>,
    },
    /// A frame of a coverage check or a sweep was scored: `done` of the `total`
    /// frames that check scores.
    Scored {
        done: usize,
        total: usize,
    },
    /// A coverage check ended: the gaps it found and the targets of the pass
    /// that follows, which are empty after the last check.
    Gaps(PassReport),
    /// The frame source refused a file; it is neither logged nor stacked.
    Rejected(Rejected),
}

/// A finished run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Summary {
    /// Shots taken by this call; a resume counts only the missing ones.
    pub taken: usize,
    pub total: usize,
    pub log: PathBuf,
}

#[derive(Debug, thiserror::Error)]
pub enum SequenceError {
    #[error(transparent)]
    Invalid(#[from] InvalidRun),
    #[error("{}: a capture log already exists; resume it or use another folder", .0.display())]
    LogExists(PathBuf),
    #[error("{}: there is no capture log to resume", .0.display())]
    NoLog(PathBuf),
    #[error("{}: the log was written for a different position list", .0.display())]
    LogMismatch(PathBuf),
    #[error(transparent)]
    Log(#[from] CaptureLogError),
    #[error("{}: {source}", path.display())]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    /// An axis, trigger or frame source call failed; `kind` names why.
    #[error("{during}: {source}")]
    Device {
        during: &'static str,
        #[source]
        source: CaptureError,
    },
    #[error("stopped after {done} of {total} shots")]
    Stopped { done: usize, total: usize },
}

fn append(file: &mut File, path: &Path, record: &CaptureRecord) -> Result<(), SequenceError> {
    let mut line = serde_json::to_string(record).expect("a log record serializes");
    line.push('\n');
    file.write_all(line.as_bytes())
        .and_then(|()| file.flush())
        .map_err(|source| SequenceError::Io {
            path: path.to_path_buf(),
            source,
        })
}

/// How a run treats a folder that holds an earlier run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Start {
    /// A new run; a folder that holds a log is refused.
    Fresh,
    /// Continue the log in the folder.
    Resume,
}

/// Opens the log for appending: a fresh run writes the `run` record, a
/// resume checks the targets and drops a torn last line. Returns the
/// main-pass indices already shot.
fn open_log(
    path: &Path,
    targets: &[i64],
    resume: bool,
) -> Result<(File, BTreeSet<usize>), SequenceError> {
    let io = |source| SequenceError::Io {
        path: path.to_path_buf(),
        source,
    };
    if resume {
        if !path.exists() {
            return Err(SequenceError::NoLog(path.to_path_buf()));
        }
        let log = capture_log::read(path)?;
        let main = || log.shots.iter().filter(|s| s.pass == 0);
        let consistent =
            log.targets_nm == targets && main().all(|s| targets.get(s.index) == Some(&s.target_nm));
        if !consistent {
            return Err(SequenceError::LogMismatch(path.to_path_buf()));
        }
        // Not append mode: cutting the torn tail needs write-data access, which
        // an append-only handle lacks on Windows.
        let mut file = OpenOptions::new().write(true).open(path).map_err(io)?;
        file.set_len(log.intact_len).map_err(io)?;
        file.seek(SeekFrom::Start(log.intact_len)).map_err(io)?;
        Ok((file, main().map(|s| s.index).collect()))
    } else {
        let mut file = OpenOptions::new()
            .create_new(true)
            .append(true)
            .open(path)
            .map_err(|e| {
                if e.kind() == IoErrorKind::AlreadyExists {
                    SequenceError::LogExists(path.to_path_buf())
                } else {
                    io(e)
                }
            })?;
        append(
            &mut file,
            path,
            &CaptureRecord::Run {
                version: CAPTURE_LOG_VERSION,
                targets_nm: targets.to_vec(),
            },
        )?;
        Ok((file, BTreeSet::new()))
    }
}

/// Runs `targets` in order, skipping the shots a resumed log already holds.
///
/// The backlash prerun precedes the first pending shot, every shot after a
/// pause and any move against the run direction; an axis that reports
/// `backlash_nm` gets none. A stop during a frame wait ends the wait: the
/// awaited shot is not logged and a resume shoots it again. A frame that
/// already arrived is logged first.
pub fn run(
    rig: &Rig,
    targets: &[i64],
    settings: &Settings,
    out_dir: &Path,
    resume: bool,
    control: &RunControl,
    mut on_event: impl FnMut(Event),
) -> Result<Summary, SequenceError> {
    let caps = rig.axis.capabilities();
    validate(targets, &caps)?;
    std::fs::create_dir_all(out_dir).map_err(|source| SequenceError::Io {
        path: out_dir.to_path_buf(),
        source,
    })?;
    let log_path = out_dir.join(CAPTURE_LOG);
    let (mut log, done) = open_log(&log_path, targets, resume)?;
    let dir = direction(targets[0], targets[targets.len() - 1]);
    let result = shoot(
        rig,
        &caps,
        (targets, 0, dir),
        settings,
        (&mut log, &log_path),
        done,
        control,
        &mut on_event,
    );
    result.map(|taken| Summary {
        taken,
        total: targets.len(),
        log: log_path,
    })
}

/// Shoots `pass_targets` as re-shoot pass `pass` into the log of the run over
/// `targets`, and returns the shots taken.
///
/// The prerun and every move follow the run's own direction, taken from
/// `targets`, whatever order `pass_targets` is in. `Event::Shot` counts
/// within the pass. The log must exist and match `targets`.
#[allow(clippy::too_many_arguments)]
pub fn reshoot(
    rig: &Rig,
    targets: &[i64],
    pass: u32,
    pass_targets: &[i64],
    settings: &Settings,
    out_dir: &Path,
    control: &RunControl,
    mut on_event: impl FnMut(Event),
) -> Result<usize, SequenceError> {
    let caps = rig.axis.capabilities();
    validate(pass_targets, &caps)?;
    let log_path = out_dir.join(CAPTURE_LOG);
    let (mut log, _) = open_log(&log_path, targets, true)?;
    let dir = direction(targets[0], targets[targets.len() - 1]);
    shoot(
        rig,
        &caps,
        (pass_targets, pass, dir),
        settings,
        (&mut log, &log_path),
        BTreeSet::new(),
        control,
        &mut on_event,
    )
}

fn device(
    during: &'static str,
    source: CaptureError,
    done: &BTreeSet<usize>,
    total: usize,
) -> SequenceError {
    if source.kind == ErrorKind::Stopped {
        SequenceError::Stopped {
            done: done.len(),
            total,
        }
    } else {
        SequenceError::Device { during, source }
    }
}

/// How long a move may run under a halt before its axis is stopped again.
const HALT_POLL: Duration = Duration::from_millis(100);

/// Moves `axis` to `target_nm` unless `halted` reads true. Whoever raises the
/// halt also stops the axis, but a stop that reaches an axis before the move
/// command does is lost, so a move that goes on under a halt is stopped again.
pub(crate) fn move_unless_halted(
    axis: &dyn Axis,
    target_nm: i64,
    halted: impl Fn() -> bool,
) -> Result<(), CaptureError> {
    if halted() {
        return Err(CaptureError::new(
            ErrorKind::Stopped,
            "the move was stopped",
        ));
    }
    thread::scope(|scope| {
        let (done, finished) = mpsc::channel::<()>();
        let moving = scope.spawn(move || {
            // Dropped when the move ends, which wakes the loop below.
            let _done = done;
            axis.move_to(target_nm)
        });
        let mut seen = false;
        while finished.recv_timeout(HALT_POLL) == Err(RecvTimeoutError::Timeout) {
            // The first stop gets one poll to end the move.
            if halted() && std::mem::replace(&mut seen, true) {
                // A refused stop leaves the move to end by itself.
                let _ = axis.stop();
            }
        }
        moving
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
    })
}

/// How often a frame source is asked for refused files while a shot waits.
const REJECTION_POLL: Duration = Duration::from_millis(200);

/// [`FrameSource::next_frame`], on a thread of its own so that the files the
/// source refuses reach `on_rejected` while the wait goes on, and the source is
/// stopped once `stopped` reads true. A frame that already arrived is still
/// returned.
pub(crate) fn await_frame(
    frames: &dyn FrameSource,
    timeout: Duration,
    stopped: impl Fn() -> bool,
    mut on_rejected: impl FnMut(Rejected),
) -> Result<Frame, CaptureError> {
    let mut report = || {
        for rejected in frames.take_rejected() {
            on_rejected(rejected);
        }
    };
    let mut asked = false;
    let arrived = thread::scope(|scope| {
        let (done, finished) = mpsc::channel::<()>();
        let wait = scope.spawn(move || {
            // Dropped when the wait ends, which wakes the loop below.
            let _done = done;
            frames.next_frame(timeout)
        });
        while finished.recv_timeout(REJECTION_POLL) == Err(RecvTimeoutError::Timeout) {
            report();
            if !asked && stopped() {
                asked = true;
                // A source that cannot stop leaves the wait to its timeout.
                let _ = frames.stop();
            }
        }
        wait.join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
    });
    report();
    arrived
}

/// Starts the frame source, shoots the targets not in `done` and stops the
/// source again however the shots ended.
#[allow(clippy::too_many_arguments)]
fn shoot(
    rig: &Rig,
    caps: &AxisCapabilities,
    shots: (&[i64], u32, i64),
    settings: &Settings,
    log: (&mut File, &Path),
    done: BTreeSet<usize>,
    control: &RunControl,
    on_event: &mut impl FnMut(Event),
) -> Result<usize, SequenceError> {
    if let Some(frames) = &rig.frames {
        frames
            .start()
            .map_err(|e| device("frame source", e, &done, shots.0.len()))?;
    }
    let result = shot_loop(rig, caps, shots, settings, log, done, control, on_event);
    if let Some(frames) = &rig.frames {
        // The shots are over; a source that cannot stop has nothing left to deliver.
        let _ = frames.stop();
    }
    result
}

#[allow(clippy::too_many_arguments)]
fn shot_loop(
    rig: &Rig,
    caps: &AxisCapabilities,
    (targets, pass, dir): (&[i64], u32, i64),
    settings: &Settings,
    (log, log_path): (&mut File, &Path),
    mut done: BTreeSet<usize>,
    control: &RunControl,
    on_event: &mut impl FnMut(Event),
) -> Result<usize, SequenceError> {
    let total = targets.len();
    let min_interval = rig.trigger.capabilities().min_interval;
    let mut taken = 0;
    let mut at: Option<i64> = None;
    let mut forced = true;
    let mut last_fire: Option<Instant> = None;
    for (index, &target) in targets.iter().enumerate() {
        if done.contains(&index) {
            continue;
        }
        let paused = control.wait_while_paused(|| on_event(Event::Paused));
        if control.is_stopped() {
            return Err(SequenceError::Stopped {
                done: done.len(),
                total,
            });
        }
        if paused {
            forced = true;
            on_event(Event::Resumed);
        }
        let against =
            at.is_some_and(|p| (i128::from(target) - i128::from(p)) * i128::from(dir) < 0);
        if caps.backlash_nm.is_none() && settings.prerun_nm > 0 && (forced || against) {
            let mut back = prerun_point(target, dir, settings.prerun_nm);
            // As long a run-up as the travel leaves room for.
            if let Some((lo, hi)) = caps.travel_nm {
                back = back.clamp(lo, hi);
            }
            match move_unless_halted(rig.axis.as_ref(), back, || control.is_stopped()) {
                // A rail that reports no travel refuses a run-up past its stop
                // only here: the run goes straight to the start.
                Err(e) if e.kind == ErrorKind::OutOfTravel => {}
                moved => moved.map_err(|e| device("axis move", e, &done, total))?,
            }
        }
        forced = false;
        move_unless_halted(rig.axis.as_ref(), target, || control.is_stopped())
            .map_err(|e| device("axis move", e, &done, total))?;
        at = Some(target);
        let mut ready = Instant::now() + settings.settle;
        if let (Some(interval), Some(fired)) = (min_interval, last_fire) {
            ready = ready.max(fired + interval);
        }
        if !control.wait_until(ready) {
            return Err(SequenceError::Stopped {
                done: done.len(),
                total,
            });
        }
        last_fire = Some(Instant::now());
        let stamp = SystemTime::now();
        rig.trigger
            .fire()
            .map_err(|e| device("trigger", e, &done, total))?;
        let (frame, missed) = match &rig.frames {
            Some(frames) => {
                frames.fired(stamp);
                match await_frame(
                    frames.as_ref(),
                    settings.frame_timeout,
                    || control.is_stopped(),
                    |rejected| on_event(Event::Rejected(rejected)),
                ) {
                    Ok(frame) => (Some(frame), None),
                    Err(e)
                        if e.kind == ErrorKind::NoFrameArrived && frames.ties_frames_to_shots() =>
                    {
                        (None, Some(e.detail))
                    }
                    Err(e) => return Err(device("frame source", e, &done, total)),
                }
            }
            None => {
                control.wait_until(Instant::now() + settings.post_shot);
                (None, None)
            }
        };
        let reported_nm = rig
            .axis
            .position()
            .map_err(|e| device("axis position", e, &done, total))?;
        let second_axis = rig
            .second_axis
            .as_ref()
            .map(|axis| {
                axis.position().map(|value| SecondAxisValue {
                    value,
                    unit: axis.capabilities().unit.name().to_string(),
                })
            })
            .transpose()
            .map_err(|e| device("second axis position", e, &done, total))?;
        let record = ShotRecord {
            index,
            pass,
            target_nm: target,
            reported_nm,
            provenance: caps.provenance,
            unix_ms: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_millis() as u64),
            frame: frame.and_then(|f| f.path.file_name().map(|n| n.to_string_lossy().into_owned())),
            second_axis,
        };
        append(log, log_path, &CaptureRecord::Shot(record.clone()))?;
        done.insert(index);
        taken += 1;
        on_event(Event::Shot {
            done: done.len(),
            total,
            record,
            missed,
        });
    }
    Ok(taken)
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::os::fd::AsRawFd;

    const O_APPEND: u32 = 0o2000;

    fn open_flags(file: &File) -> u32 {
        let info = std::fs::read_to_string(format!("/proc/self/fdinfo/{}", file.as_raw_fd()))
            .expect("the open descriptor has an fdinfo entry");
        let flags = info
            .lines()
            .find_map(|line| line.strip_prefix("flags:"))
            .expect("fdinfo has a flags line");
        u32::from_str_radix(flags.trim(), 8).expect("fdinfo flags are octal")
    }

    #[test]
    fn resumed_log_is_cut_and_not_append_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("capture.jsonl");
        let targets = [0, 100_000];
        drop(open_log(&path, &targets, false).unwrap());
        let intact = std::fs::metadata(&path).unwrap().len();

        for tail in ["", "{\"record\":\"sho"] {
            let mut bytes = std::fs::read(&path).unwrap();
            bytes.truncate(intact as usize);
            bytes.extend_from_slice(tail.as_bytes());
            std::fs::write(&path, bytes).unwrap();

            let (mut file, done) = open_log(&path, &targets, true).unwrap();
            assert!(done.is_empty());
            assert_eq!(
                std::fs::metadata(&path).unwrap().len(),
                intact,
                "tail {tail:?}"
            );
            assert_eq!(file.stream_position().unwrap(), intact, "tail {tail:?}");
            assert_eq!(open_flags(&file) & O_APPEND, 0, "tail {tail:?}");
        }
    }
}
