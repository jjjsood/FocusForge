// SPDX-License-Identifier: GPL-3.0-only

//! The Live stack tab's capture rig: the saved profiles of the configuration
//! folder, the chosen one, and a worker thread that opens, tests and closes
//! the rig so no device call runs on the UI thread.
//!
//! The one module in this crate allowed to name `focusforge_capture_backends`.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use focusforge_capture::folder_watch::Rejected;
use focusforge_capture::profile::{self, Part, Profile};
use focusforge_capture::reshoot::{self, PassReport, ReshootError};
use focusforge_capture::search::{self, SearchError, SearchReport};
use focusforge_capture::second_axis::{self, Plan, SecondAxisError, Stack};
use focusforge_capture::sequencer::{
    self, Rig, RunControl, SEQUENCER_PARAMS, SequenceError, Settings, Start,
};
use focusforge_capture::setup::{self, JOG_PARAMS, JogError, Outcome, Step, StepStatus};
use focusforge_capture::{Axis, AxisCapabilities, CaptureError, ErrorKind, Provenance};
use focusforge_capture_backends::{
    DeviceList, FoundDevice, KindSettings, OpenContext, OpenError, check_part, check_settings,
    compiled_backends, compiled_parts, describe, list_devices, rig, serves_as_trigger,
};
use focusforge_core::host;
use focusforge_core::params::{self, ParamDesc, ParamKind, ParamValue, ParamValues};
use focusforge_core::project::capture_log::{self, CAPTURE_LOG, ShotRecord};
use focusforge_core::step_plan::frame_count;

use crate::calculator::decimal_point;
use crate::param_texts;
use crate::settings_panel::violation_text;
use crate::texts::{Text, TextKey};

/// An open that failed, as the window shows it.
#[derive(Debug, Clone, PartialEq)]
struct OpenFailure {
    /// The connection test's outcome for this failure; `None` for a refusal
    /// (a bad setting, an unconfirmed driver), which no device caused.
    pub outcome: Option<Outcome>,
    pub message: String,
    /// The driver and its blake3 hash when the failure is an unconfirmed driver.
    pub driver: Option<(PathBuf, String)>,
}

impl OpenFailure {
    fn from_error(err: &OpenError) -> Self {
        let driver = match err {
            OpenError::UnconfirmedDriver { path, hash } => Some((path.clone(), hash.clone())),
            _ => None,
        };
        Self {
            outcome: rig::connect_outcome(err),
            message: err.to_string(),
            driver,
        }
    }
}

/// The rig's state as the header shows it.
#[derive(Debug, Clone, PartialEq)]
pub enum RigStatus {
    /// No profile chosen.
    NoneChosen,
    NotConnected,
    Connecting,
    Connected,
    /// The last open, move or test lost the rig, or its driver was declined.
    Failed {
        cause: FailureCause,
        message: String,
    },
    /// The profile's driver waits for the user's confirmation.
    DriverUnconfirmed {
        path: PathBuf,
        hash: String,
    },
}

/// What a failed rig is down to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureCause {
    /// How the open, the move or the test ended.
    Outcome(Outcome),
    /// The open was refused with no device to blame.
    CouldNotConnect,
    /// The user left the profile's driver unconfirmed.
    DriverNotConfirmed,
}

impl FailureCause {
    /// The header's title, and the whole sentence that says why Start capture
    /// is greyed.
    pub(crate) fn keys(self) -> (TextKey, TextKey) {
        use TextKey as K;
        match self {
            Self::Outcome(outcome) => match outcome {
                // `Ok` is no failure, so no rig fails with it.
                Outcome::Ok => Self::CouldNotConnect.keys(),
                Outcome::BackendNotAvailable => (K::CauseNotInVersion, K::StartNotInVersion),
                Outcome::DeviceNotFound => (K::CauseDeviceNotFound, K::StartDeviceNotFound),
                Outcome::DeviceNotResponding => {
                    (K::CauseDeviceNotResponding, K::StartDeviceNotResponding)
                }
                Outcome::AxisDidNotMove => (K::CauseRailDidNotMove, K::StartRailDidNotMove),
                Outcome::TriggerFailed => (K::CauseTriggerFailed, K::StartTriggerFailed),
                Outcome::NoFrameArrived => (K::CauseNoFrameArrived, K::StartNoFrameArrived),
                Outcome::CapabilityMissing => (K::CauseNotSupported, K::StartNotSupported),
                Outcome::DriverProtocolError => (K::CauseDriverError, K::StartDriverError),
                Outcome::Stopped => (K::CauseStopped, K::StartStopped),
            },
            Self::CouldNotConnect => (K::CauseCouldNotConnect, K::StartCouldNotConnect),
            Self::DriverNotConfirmed => (K::CauseDriverNotConfirmed, K::StartDriverNotConfirmed),
        }
    }
}

/// The rig header and its popover, as the window draws them.
#[derive(Debug, Clone, PartialEq)]
pub struct RigHeaderView {
    /// The status dot: `connected`, `not-connected` or `error`.
    pub dot: &'static str,
    pub name: Text,
    pub status: Text,
    pub failed: bool,
    /// The header button's label: connect, or disconnect while connected.
    pub action: Text,
    pub action_enabled: bool,
    pub chosen: bool,
    pub connected: bool,
    pub backend: String,
    /// Empty unless the last open failed.
    pub error_title: Text,
    pub error_message: String,
    /// Each saved profile with its dot and whether it is the chosen one.
    pub profiles: Vec<(String, &'static str, bool)>,
    pub test_enabled: bool,
    /// Whether a configuration folder is known, so New profile can save.
    pub can_create: bool,
    /// A capture holds the rail, so no other profile can be chosen or removed.
    pub locked: bool,
    /// The driver's path while it waits for confirmation.
    pub driver: Option<String>,
}

/// `words` with its first letter in upper case: `Device not found`.
#[cfg(test)]
pub(crate) fn sentence(words: &str) -> String {
    let mut chars = words.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(chars).collect()
    })
}

/// The readable name of part `id`: the window's words where the name is not a
/// product name, else `name` as it is.
fn kind_text(id: &str, name: &str) -> Text {
    match id {
        "process" => Text::new(TextKey::RigKindProcess),
        "folder" => Text::new(TextKey::RigKindFolder),
        _ => Text::plain(name),
    }
}

/// The keys of a connection test step's name and of the verdict naming it as
/// the failed step; `None` for an id the window has no words for.
fn step_keys(id: &str) -> Option<(TextKey, TextKey)> {
    Some(match id {
        "connect" => (TextKey::StepConnect, TextKey::FailedAtConnect),
        "capabilities" => (TextKey::StepRailInfo, TextKey::FailedAtRailInfo),
        "move" => (TextKey::StepMove, TextKey::FailedAtMove),
        "read-back" => (TextKey::StepPositionCheck, TextKey::FailedAtPositionCheck),
        "fire" => (TextKey::Trigger, TextKey::FailedAtTrigger),
        "frame" => (TextKey::StepFrame, TextKey::FailedAtFrame),
        "return" => (TextKey::StepReturn, TextKey::FailedAtReturn),
        _ => return None,
    })
}

/// A step's name as the window shows it; an unknown id as it is.
fn step_name(id: &str) -> Text {
    step_keys(id).map_or_else(|| Text::plain(id), |(name, _)| Text::new(name))
}

/// A missed position's detail, where the rail is and then where it should be
/// in nanometres, in millimetres; any other detail as it is.
fn rail_missed(detail: &str) -> Text {
    let nm: Vec<i64> = detail
        .split(|c: char| !(c.is_ascii_digit() || c == '-'))
        .filter_map(|word| word.parse().ok())
        .collect();
    match nm[..] {
        [at, expected] => Text::new(TextKey::RailMissed)
            .value(millimetres(at))
            .value(millimetres(expected)),
        _ => Text::plain(detail),
    }
}

/// One run of the connection test, as its modal lists it.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct TestRun {
    pub steps: Vec<Step>,
    /// `None` while the test runs.
    pub outcome: Option<Outcome>,
    /// The open error when the rig refused to open, with no step run.
    pub refusal: Option<String>,
    /// Why the camera time measured by the test shot was not saved.
    time_not_saved: Option<String>,
}

/// One row of the connection test modal.
#[derive(Debug, Clone, PartialEq)]
pub struct TestRowView {
    /// `pending`, `running`, `passed`, `failed` or `not-checked`.
    pub state: &'static str,
    pub name: Text,
    pub detail: Text,
}

impl TestRun {
    pub fn running(&self) -> bool {
        self.outcome.is_none() && self.refusal.is_none()
    }

    /// A row per step in [`setup::STEP_NAMES`] order, after any step outside
    /// that list (a failed connect). A step not yet reported is pending; while
    /// the test runs, the first of them is running.
    pub fn rows(&self) -> Vec<TestRowView> {
        let row = |step: &Step| {
            let (state, detail) = match &step.status {
                // A passed step shows nothing but an arrived frame; the CLI
                // prints what each step measured.
                StepStatus::Passed(_) if step.name == "frame" => (
                    "passed",
                    match &self.time_not_saved {
                        Some(cause) => Text::new(TextKey::FrameArrivedTimeNotSaved).value(cause),
                        None => Text::new(TextKey::FrameArrived),
                    },
                ),
                StepStatus::Passed(_) => ("passed", Text::plain("")),
                StepStatus::Failed {
                    outcome: Outcome::AxisDidNotMove,
                    detail,
                } if matches!(step.name, "read-back" | "return") => ("failed", rail_missed(detail)),
                StepStatus::Failed { detail, .. } => ("failed", Text::plain(detail)),
                StepStatus::NotChecked(why) if why == "no frame source" => {
                    ("not-checked", Text::new(TextKey::StepSkippedNoFrames))
                }
                StepStatus::NotChecked(why) => {
                    ("not-checked", Text::new(TextKey::StepSkipped).value(why))
                }
            };
            TestRowView {
                state,
                name: step_name(step.name),
                detail,
            }
        };
        let mut rows: Vec<TestRowView> = self
            .steps
            .iter()
            .filter(|step| !setup::STEP_NAMES.contains(&step.name))
            .map(row)
            .collect();
        let mut running = self.running();
        for name in setup::STEP_NAMES {
            match self.steps.iter().find(|step| step.name == name) {
                Some(step) => rows.push(row(step)),
                None => {
                    rows.push(TestRowView {
                        state: if running { "running" } else { "pending" },
                        name: step_name(name),
                        detail: Text::plain(""),
                    });
                    running = false;
                }
            }
        }
        rows
    }

    /// The band's words: what [`setup::verdict`] heads the test with, the
    /// reason being in the step row; empty while the test runs.
    pub(crate) fn verdict(&self) -> Text {
        let Some(outcome) = self.outcome else {
            return Text::plain("");
        };
        let unchecked = |name| {
            self.steps
                .iter()
                .any(|s| s.name == name && matches!(s.status, StepStatus::NotChecked(_)))
        };
        let failed = self
            .steps
            .iter()
            .find(|s| matches!(s.status, StepStatus::Failed { .. }))
            .map(|s| s.name);
        Text::new(match (outcome, failed) {
            (Outcome::Ok, _) if unchecked("frame") => TextKey::TestPassedFrameUnchecked,
            (Outcome::Ok, _) => TextKey::TestPassed,
            (Outcome::Stopped, _) => TextKey::TestStopped,
            (_, Some(name)) => {
                return step_keys(name).map_or_else(
                    || Text::new(TextKey::FailedAt).value(name),
                    |(_, failed_at)| Text::new(failed_at),
                );
            }
            _ if unchecked("fire") => TextKey::TestTriggerCannotFire,
            (Outcome::BackendNotAvailable, None) => TextKey::TestBackendNotAvailable,
            (Outcome::DeviceNotFound, None) => TextKey::CauseDeviceNotFound,
            (Outcome::DeviceNotResponding, None) => TextKey::CauseDeviceNotResponding,
            (Outcome::AxisDidNotMove, None) => TextKey::TestAxisDidNotMove,
            (Outcome::TriggerFailed, None) => TextKey::CauseTriggerFailed,
            (Outcome::NoFrameArrived, None) => TextKey::CauseNoFrameArrived,
            (Outcome::CapabilityMissing, None) => TextKey::TestCapabilityMissing,
            (Outcome::DriverProtocolError, None) => TextKey::TestDriverProtocolError,
        })
    }

    /// The outcome's tone: `success` for ok, `warning` for a stopped run or a
    /// capability the rig lacks, `failure` otherwise; empty while the test runs.
    pub fn outcome_tone(&self) -> &'static str {
        match self.outcome {
            None => "",
            Some(Outcome::Ok) => "success",
            Some(Outcome::CapabilityMissing | Outcome::Stopped) => "warning",
            Some(_) => "failure",
        }
    }
}

/// A command that opens a rig carries `left`, raised once the user leaves the
/// profile it opens.
enum Command {
    Open {
        profile: Profile,
        left: Arc<AtomicBool>,
    },
    Test {
        /// The saved profile's name, where a measured clock offset is kept.
        name: String,
        profile: Profile,
        frame_timeout: Duration,
        /// Raised to stop this run, queued or running.
        stop: Arc<AtomicBool>,
        left: Arc<AtomicBool>,
    },
    #[cfg_attr(not(feature = "capture-process"), allow(dead_code))]
    Confirm {
        profile: Profile,
        path: PathBuf,
        hash: String,
        left: Arc<AtomicBool>,
    },
    /// Closes the open rig. Carries the session's own handles to it, so the
    /// last holder of the rail lets go on the worker's thread.
    Close(Vec<Arc<dyn Axis>>),
    /// Moves the open axis by `steps` of `step_nm`; `stop` stops it.
    Jog {
        steps: i64,
        step_nm: u64,
        stop: Arc<AtomicBool>,
    },
    /// Moves the open axis to a position; `stop` stops it.
    GoTo(i64, Arc<AtomicBool>),
    /// Sweeps the open rig for the capture range; `control` stops it.
    Search {
        from_nm: i64,
        to_nm: i64,
        step_nm: i64,
        settings: Settings,
        control: Arc<RunControl>,
    },
    /// Runs a capture into `out_dir` on the open rig; `control` pauses and
    /// stops it.
    Capture {
        plan: Option<Plan>,
        targets: Vec<i64>,
        settings: Settings,
        passes: u32,
        out_dir: PathBuf,
        start: Start,
        control: Arc<RunControl>,
    },
}

enum Event {
    /// The rig opened; carries what its axis reports, a handle to stop it,
    /// the position read after the open, whether it has a frame source, what
    /// its second axis reports and a handle to stop that one.
    ///
    /// Both answers to a connect return its `left` flag; `test` marks the
    /// connect inside a connection test.
    Opened {
        caps: AxisCapabilities,
        axis: Arc<dyn Axis>,
        position_nm: Option<i64>,
        frame_source: bool,
        second_axis: Option<Box<AxisCapabilities>>,
        second_axis_handle: Option<Arc<dyn Axis>>,
        left: Arc<AtomicBool>,
        test: bool,
    },
    /// A move ended; the position is read back after every outcome.
    Moved {
        position_nm: Option<i64>,
        raised_to_nm: Option<u64>,
        error: Option<JogError>,
    },
    /// One shot of the running sweep, with the position the axis reported.
    Swept {
        done: usize,
        total: usize,
        position_nm: i64,
    },
    /// `done` frames of the sweep are scored.
    SweepScored {
        done: usize,
    },
    /// The sweep ended; the position is read back after every outcome.
    Searched {
        result: Result<SearchReport, SearchError>,
        position_nm: Option<i64>,
    },
    /// Progress of the running capture.
    Run(sequencer::Event),
    /// The capture ended; the position is read back after every outcome.
    RunEnded {
        result: Result<Vec<Stack>, SecondAxisError>,
        position_nm: Option<i64>,
    },
    OpenFailed {
        failure: OpenFailure,
        left: Arc<AtomicBool>,
        test: bool,
    },
    Step(Step),
    /// The connection test measured the camera's clock offset and tried to keep
    /// it in the saved profile `name`.
    OffsetStored {
        name: String,
        offset: f64,
        error: Option<String>,
    },
    /// The connection test ended; the position is read back after its moves.
    Tested {
        outcome: Outcome,
        position_nm: Option<i64>,
    },
    Closed,
}

impl Event {
    fn opened(rig: &Rig, left: Arc<AtomicBool>, test: bool) -> Self {
        Self::Opened {
            caps: rig.axis.capabilities(),
            axis: Arc::clone(&rig.axis),
            position_nm: rig.axis.position().ok(),
            frame_source: rig.frames.is_some(),
            second_axis: rig
                .second_axis
                .as_ref()
                .map(|axis| Box::new(axis.capabilities())),
            second_axis_handle: rig.second_axis.clone(),
            left,
            test,
        }
    }

    fn open_failed(err: &OpenError, left: Arc<AtomicBool>, test: bool) -> Self {
        Self::OpenFailed {
            failure: OpenFailure::from_error(err),
            left,
            test,
        }
    }
}

/// The worker thread that owns the open rig.
struct Worker {
    commands: mpsc::Sender<Command>,
    /// In a `Mutex` so the controller holding it stays `Sync`.
    events: Mutex<mpsc::Receiver<Event>>,
    /// The folder the open rig writes into; closing the rig removes it.
    scratch: PathBuf,
    /// Raised at shutdown: the worker then opens no rig and starts no move.
    halt: Arc<AtomicBool>,
}

impl Worker {
    fn spawn(config_dir: Option<PathBuf>) -> Self {
        let (commands, inbox) = mpsc::channel();
        let (outbox, events) = mpsc::channel();
        let scratch = scratch_dir();
        let out = scratch.clone();
        let halt = Arc::new(AtomicBool::new(false));
        let halted = Arc::clone(&halt);
        thread::Builder::new()
            .name("rig".to_string())
            .spawn(move || {
                run(config_dir.as_deref(), &out, &halted, &inbox, &|event| {
                    // The session is gone when the window closed; nothing is
                    // left to tell.
                    let _ = outbox.send(event);
                });
            })
            .expect("the rig worker thread spawns");
        Self {
            commands,
            events: Mutex::new(events),
            scratch,
            halt,
        }
    }
}

/// Shots the connection test fires land here, never in the output folder;
/// one folder per worker, so closing one rig never removes another's shots.
fn scratch_dir() -> PathBuf {
    static WORKERS: AtomicUsize = AtomicUsize::new(0);
    let n = WORKERS.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("focusforge-rig-{}-{n}", std::process::id()))
}

fn open(profile: &Profile, config_dir: Option<&Path>, out: &Path) -> Result<Rig, OpenError> {
    let drivers = rig::drivers_list(config_dir);
    let ctx = OpenContext {
        out_dir: out,
        span_nm: None,
        confirmed_drivers: drivers.as_deref(),
    };
    rig::open_rig(
        &profile.backend,
        &profile.backend_settings,
        profile.trigger.as_ref(),
        profile.frames.as_ref(),
        &ctx,
    )
}

fn run(
    config_dir: Option<&Path>,
    out: &Path,
    halt: &AtomicBool,
    inbox: &mpsc::Receiver<Command>,
    send: &dyn Fn(Event),
) {
    let mut open_rig: Option<Rig> = None;
    let halted = || halt.load(Ordering::SeqCst);
    let connect = |profile: &Profile, left: Arc<AtomicBool>, test, open_rig: &mut Option<Rig>| {
        // Opening can move a rail: a controller may home as it connects.
        if halted() {
            send(Event::Closed);
            return false;
        }
        if left.load(Ordering::SeqCst) {
            // A test is answered by its own end, a plain connect as closed.
            send(if test {
                Event::Tested {
                    outcome: Outcome::Stopped,
                    position_nm: None,
                }
            } else {
                Event::Closed
            });
            return false;
        }
        // The old rail is let go before a new one is searched for.
        drop(open_rig.take());
        match open(profile, config_dir, out) {
            Ok(rig) => {
                send(Event::opened(&rig, left, test));
                *open_rig = Some(rig);
                true
            }
            Err(err) => {
                send(Event::open_failed(&err, left, test));
                false
            }
        }
    };
    for command in inbox {
        match command {
            Command::Open { profile, left } => {
                connect(&profile, left, false, &mut open_rig);
            }
            Command::Test {
                name,
                profile,
                frame_timeout,
                stop,
                left,
            } => {
                let opened_here = open_rig.is_none();
                if opened_here {
                    if !connect(&profile, Arc::clone(&left), true, &mut open_rig) {
                        continue;
                    }
                    // A rig opened for a profile left meanwhile is closed, not
                    // moved.
                    if left.load(Ordering::SeqCst) {
                        send(Event::Tested {
                            outcome: Outcome::Stopped,
                            position_nm: open_rig.as_ref().and_then(|rig| rig.axis.position().ok()),
                        });
                        continue;
                    }
                }
                let rig = open_rig.as_ref().expect("the rig opened above");
                // A rig this test opened gets no further move once its profile
                // is left.
                let stopped = || {
                    halted()
                        || stop.load(Ordering::SeqCst)
                        || (opened_here && left.load(Ordering::SeqCst))
                };
                let report = setup::connection_test(rig, frame_timeout, stopped, |step| {
                    send(Event::Step(step.clone()))
                });
                if let Some(offset) = report.clock_offset_s.filter(|_| {
                    report.outcome == Outcome::Ok
                        && profile
                            .frames
                            .as_ref()
                            .is_some_and(|f| f.backend == "folder")
                }) {
                    let offset = (offset * 1000.0).round() / 1000.0;
                    if let Some(frames) = &rig.frames {
                        frames.set_clock_offset(offset);
                    }
                    let dir = rig::profile_dir(config_dir)
                        .expect("a chosen profile was loaded from the profile folder");
                    let saved = profile::set_frames_setting(
                        &dir,
                        &name,
                        "clock_offset_s",
                        toml::Value::Float(offset),
                    )
                    .map_err(|err| err.to_string());
                    send(Event::OffsetStored {
                        name,
                        offset,
                        error: saved.err(),
                    });
                }
                send(Event::Tested {
                    outcome: report.outcome,
                    position_nm: rig.axis.position().ok(),
                });
            }
            #[cfg(feature = "capture-process")]
            Command::Confirm {
                profile,
                path,
                hash,
                left,
            } => {
                let drivers = rig::drivers_list(config_dir);
                let ctx = OpenContext {
                    out_dir: out,
                    span_nm: None,
                    confirmed_drivers: drivers.as_deref(),
                };
                match rig::confirm_driver(&ctx, path, hash) {
                    Ok(()) => {
                        connect(&profile, left, false, &mut open_rig);
                    }
                    Err(err) => send(Event::open_failed(&err, left, false)),
                }
            }
            #[cfg(not(feature = "capture-process"))]
            Command::Confirm { .. } => {}
            Command::Close(handles) => {
                drop(handles);
                open_rig = None;
                let _ = std::fs::remove_dir_all(out);
                send(Event::Closed);
            }
            Command::Jog {
                steps,
                step_nm,
                stop,
            } => {
                let stopped = || halted() || stop.load(Ordering::SeqCst);
                send(move_axis(open_rig.as_ref(), halted(), |axis| {
                    setup::jog(axis, steps, step_nm, stopped).map(|j| j.raised.then_some(j.step_nm))
                }));
            }
            Command::GoTo(target_nm, stop) => {
                let stopped = || halted() || stop.load(Ordering::SeqCst);
                send(move_axis(open_rig.as_ref(), halted(), |axis| {
                    setup::go_to(axis, target_nm, stopped).map(|_| None)
                }));
            }
            Command::Search {
                from_nm,
                to_nm,
                step_nm,
                settings,
                control,
            } => {
                // A rig closed meanwhile sweeps nothing.
                let Some(rig) = open_rig.as_ref() else {
                    send(Event::Searched {
                        result: Err(SearchError::NoFrameSource),
                        position_nm: None,
                    });
                    continue;
                };
                let folder = (1..)
                    .map(|n| out.join(format!("search-{n}")))
                    .find(|folder| !folder.exists())
                    .expect("an unbounded range has a free number");
                let result = search::run(
                    rig,
                    from_nm,
                    to_nm,
                    step_nm,
                    &settings,
                    &folder,
                    &control,
                    |event| match event {
                        sequencer::Event::Shot {
                            done,
                            total,
                            record,
                            ..
                        } => send(Event::Swept {
                            done,
                            total,
                            position_nm: record.reported_nm,
                        }),
                        sequencer::Event::Scored { done, .. } => send(Event::SweepScored { done }),
                        _ => {}
                    },
                );
                send(Event::Searched {
                    result,
                    position_nm: rig.axis.position().ok(),
                });
            }
            Command::Capture {
                plan,
                targets,
                settings,
                passes,
                out_dir,
                start,
                control,
            } => {
                // A rig closed meanwhile captures nothing.
                let Some(rig) = open_rig.as_ref() else {
                    let stopped = SequenceError::Stopped {
                        done: 0,
                        total: targets.len(),
                    };
                    send(Event::RunEnded {
                        result: Err(stopped.into()),
                        position_nm: None,
                    });
                    continue;
                };
                let result = second_axis::run(
                    rig,
                    plan.as_ref(),
                    &targets,
                    &settings,
                    passes,
                    &out_dir,
                    start,
                    &control,
                    |event| send(Event::Run(event)),
                );
                send(Event::RunEnded {
                    result,
                    position_nm: rig.axis.position().ok(),
                });
            }
        }
    }
}

/// The shots logged in `out_dir` and in each folder directly under it, by
/// folder; a log that does not read holds none.
fn logged_stacks(out_dir: &Path) -> HashMap<PathBuf, Vec<ShotRecord>> {
    let under = std::fs::read_dir(out_dir).into_iter().flatten().flatten();
    std::iter::once(out_dir.to_path_buf())
        .chain(under.map(|entry| entry.path()))
        .filter_map(|folder| {
            let log = capture_log::read(&folder.join(CAPTURE_LOG)).ok()?;
            Some((folder, log.shots))
        })
        .collect()
}

/// Stops `control`'s run from a short-lived thread, since stopping an axis can
/// block.
fn spawn_stop(control: &Arc<RunControl>) {
    let control = Arc::clone(control);
    thread::spawn(move || {
        // A failed stop shows as the run's own error.
        let _ = control.stop();
    });
}

/// Stops `axis` from a short-lived thread, as [`spawn_stop`] stops a run.
fn spawn_axis_stop(axis: &Arc<dyn Axis>) {
    let axis = Arc::clone(axis);
    thread::spawn(move || {
        // A failed stop shows as the error of the move or test it ends.
        let _ = axis.stop();
    });
}

/// Runs one move on the open rig and reports it; a rig closed meanwhile or a
/// halted worker moves nothing.
fn move_axis(
    rig: Option<&Rig>,
    halted: bool,
    motion: impl FnOnce(&dyn Axis) -> Result<Option<u64>, JogError>,
) -> Event {
    let Some(rig) = rig.filter(|_| !halted) else {
        return Event::Moved {
            position_nm: None,
            raised_to_nm: None,
            error: None,
        };
    };
    let (raised_to_nm, error) = match motion(&*rig.axis) {
        Ok(raised) => (raised, None),
        Err(err) => (None, Some(err)),
    };
    Event::Moved {
        position_nm: rig.axis.position().ok(),
        raised_to_nm,
        error,
    }
}

/// The frame timeout the connection test waits: the profile's, beaten by a
/// value the user typed into `over`.
fn frame_timeout(profile: &Profile, over: ParamValues) -> Duration {
    let schema: Vec<ParamDesc> = SEQUENCER_PARAMS
        .iter()
        .filter(|desc| desc.id == "frame_timeout_s")
        .cloned()
        .collect();
    let values = profile::layer_mechanics(Some(profile), &schema, over)
        .expect("a loaded profile and the typed TIMING values are validated against this schema");
    let seconds = values
        .get("frame_timeout_s")
        .unwrap_or(&schema[0].default)
        .as_f64()
        .expect("the frame timeout is a float parameter");
    Duration::from_secs_f64(seconds)
}

/// The mechanics parameters the editor's MOVEMENT group shows, in order.
const MOTION_IDS: [&str; 3] = ["prerun_mm", "jog_step_um", "fine_jog_step_um"];

/// One of the editor's three columns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Column {
    Rail,
    Trigger,
    Frames,
}

impl Column {
    pub const ALL: [Column; 3] = [Column::Rail, Column::Trigger, Column::Frames];

    /// The column a callback names: `backend`, `trigger` or `frames`.
    pub fn named(name: &str) -> Option<Self> {
        match name {
            "backend" => Some(Column::Rail),
            "trigger" => Some(Column::Trigger),
            "frames" => Some(Column::Frames),
            _ => None,
        }
    }

    fn index(self) -> usize {
        self as usize
    }

    /// The profile field a column fills, which callbacks and views name it by.
    pub(crate) fn field(self) -> &'static str {
        match self {
            Column::Rail => "backend",
            Column::Trigger => "trigger",
            Column::Frames => "frames",
        }
    }
}

/// Which heading a field sits under.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Group {
    /// The rail's mechanics, whichever backend.
    Mechanics,
    /// The kind's own settings.
    Kind,
    /// A rail backend's trigger settings, shown in the Trigger column while it
    /// names the rail's own trigger.
    RailTrigger,
    /// The settings both camera parts take.
    Shared,
}

/// The control a field is drawn with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Control {
    Segmented,
    Toggle,
    Field,
}

/// One typed setting of the editor.
#[derive(Debug, Clone, PartialEq)]
pub struct ParamField {
    /// The English label without its ` (unit)` suffix.
    pub label: String,
    pub text: String,
    /// The refusal under the field: its own text's, else the backend's.
    pub error: Option<Text>,
    pub group: Group,
    /// An added or stored key the kind keeps out of its first view, which the
    /// user can take away again.
    pub removable: bool,
    desc: ParamDesc,
    /// The value typed, once valid; `None` keeps the stored one.
    typed: Option<ParamValue>,
    /// The stored value while the field is unedited.
    stored: Option<toml::Value>,
    parse_error: Option<Text>,
    /// A device setting's Auto switch: `Some(true)` leaves the key out for the
    /// backend to pick, `None` has no switch.
    auto: Option<bool>,
    /// The last device search's answer, or its error in words.
    found: Option<Result<DeviceList, String>>,
}

// The window words a search's outcome briefly; `capture devices` and the log
// keep the backend's own text.
// ponytail: told apart by the backend's wording; a typed reason on the listing
// if a third case needs it.
fn short_reason(key: &str, reason: &str) -> TextKey {
    if reason.starts_with("several controllers") {
        TextKey::SearchSeveralRails
    } else if reason.starts_with("the search was stopped") {
        TextKey::SearchStopped
    } else if key == "device" {
        TextKey::SearchNoRailSwitchOn
    } else {
        TextKey::SearchNoRailPlugIn
    }
}

fn short_error(error: &str) -> TextKey {
    if error.contains("no Bluetooth adapter") {
        TextKey::SearchNoBluetooth
    } else {
        TextKey::SearchFailed
    }
}

/// One key/value row of a settings table.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct SettingRow {
    pub key: String,
    pub text: String,
    /// Added in this editor, so its key is still typed.
    pub added: bool,
    /// The backend's refusal of the row.
    pub error: Option<String>,
    /// The stored value while the row's text is unedited.
    stored: Option<toml::Value>,
}

/// `label`, a wording of `english`, with its unit split off: where `english`
/// ends in ` (unit)`, the last parenthesised part of `label`.
pub(crate) fn split_unit(label: &str, english: &str) -> (String, String) {
    english
        .ends_with(')')
        .then(|| label.rsplit_once(" ("))
        .flatten()
        .and_then(|(name, rest)| {
            let (unit, tail) = rest.split_once(')')?;
            Some((format!("{name}{tail}"), unit.to_string()))
        })
        .unwrap_or_else(|| (label.to_string(), String::new()))
}

pub(crate) fn param_text(value: &ParamValue) -> String {
    match value {
        ParamValue::Int(i) => i.to_string(),
        ParamValue::Float(f) => f.to_string(),
        ParamValue::Bool(b) => b.to_string(),
        ParamValue::Enum(s) | ParamValue::Text(s) => s.clone(),
    }
}

fn toml_text(value: &toml::Value) -> String {
    match value {
        toml::Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

/// The settings value a typed one writes; an empty text leaves its key out.
fn toml_of(value: &ParamValue) -> Option<toml::Value> {
    match value {
        ParamValue::Int(i) => Some(toml::Value::Integer(*i)),
        ParamValue::Float(f) => Some(toml::Value::Float(*f)),
        ParamValue::Bool(b) => Some(toml::Value::Boolean(*b)),
        ParamValue::Enum(s) | ParamValue::Text(s) => {
            (!s.is_empty()).then(|| toml::Value::String(s.clone()))
        }
    }
}

impl ParamField {
    fn new(desc: ParamDesc, group: Group) -> Self {
        let (label, _) = split_unit(&desc.label, &desc.label);
        let auto = matches!(desc.kind, ParamKind::Device { auto: true }).then_some(true);
        Self {
            label,
            text: param_text(&desc.default),
            error: None,
            group,
            removable: false,
            desc,
            typed: None,
            stored: None,
            parse_error: None,
            auto,
            found: None,
        }
    }

    /// The field of a free row whose key the kind describes.
    fn from_row(desc: ParamDesc, group: Group, row: SettingRow) -> Self {
        let mut field = Self::new(desc, group);
        field.removable = field.desc.advanced;
        if let Some(value) = row.stored {
            field.text = toml_text(&value);
            field.stored = Some(value);
        } else if !row.text.is_empty() {
            field.edit(&row.text);
        }
        // A key that is there names its device.
        field.auto = field.auto.map(|_| false);
        field
    }

    /// Takes the description a re-described kind gives the field; an untouched
    /// field follows the new default.
    fn rebase(&mut self, desc: ParamDesc, group: Group) {
        if self.typed.is_none() && self.stored.is_none() {
            self.text = param_text(&desc.default);
        }
        self.desc = desc;
        self.group = group;
    }

    pub fn id(&self) -> &str {
        &self.desc.id
    }

    /// The declared label, unit and all.
    pub(crate) fn english_label(&self) -> &str {
        &self.desc.label
    }

    /// A value the profile cannot do without: a required text, or a device
    /// the user took off Auto.
    pub fn required(&self) -> bool {
        self.desc.kind.is_required_text() || self.auto == Some(false)
    }

    /// A required text left empty.
    pub fn missing(&self) -> bool {
        self.required() && self.text.trim().is_empty()
    }

    pub fn control(&self) -> Control {
        match self.desc.kind {
            ParamKind::Enum { .. } => Control::Segmented,
            ParamKind::Bool => Control::Toggle,
            _ => Control::Field,
        }
    }

    /// Whether the field holds a folder path, which a chooser can fill.
    pub fn folder(&self) -> bool {
        matches!(self.desc.kind, ParamKind::Folder { .. })
    }

    /// Whether the field names a device, which a search can fill.
    pub fn searchable(&self) -> bool {
        matches!(self.desc.kind, ParamKind::Device { .. })
    }

    /// The backend's own words for the setting.
    pub fn help(&self) -> &str {
        &self.desc.help
    }

    /// The Auto switch of a device field: `Some(true)` while the backend
    /// picks the device, `None` for a field with no switch.
    pub fn auto(&self) -> Option<bool> {
        self.auto
    }

    /// The last search's answer for the field.
    pub fn found(&self) -> Option<&Result<DeviceList, String>> {
        self.found.as_ref()
    }

    /// What a field on Auto reads: the device the listing marks, else
    /// `Automatic`.
    pub fn automatic_text(&self) -> Text {
        let marked = match &self.found {
            Some(Ok(list)) => list.devices.iter().find(|device| device.automatic),
            _ => None,
        };
        marked.map_or_else(
            || Text::new(TextKey::DeviceAutomatic),
            |device| Text::new(TextKey::DeviceAutomaticValue).value(&device.value),
        )
    }

    /// The line under a device field and whether it reports a failure: that
    /// the search failed; that it found nothing; or, on Auto, why no device is
    /// the automatic one.
    pub fn device_note(&self) -> Option<(Text, bool)> {
        let list = match self.found.as_ref()? {
            Ok(list) => list,
            Err(error) => return Some((Text::new(short_error(error)), true)),
        };
        if !list.devices.is_empty() && self.auto != Some(true) {
            return None;
        }
        match &list.reason {
            Some(reason) => Some((Text::new(short_reason(self.id(), reason)), false)),
            None => list
                .devices
                .is_empty()
                .then(|| (Text::new(TextKey::SearchNoDevice), false)),
        }
    }

    /// An Enum field's variants as (id, label).
    pub fn segments(&self) -> Vec<(String, String)> {
        match &self.desc.kind {
            ParamKind::Enum { variants } => variants
                .iter()
                .map(|v| (v.id.clone(), v.label.clone()))
                .collect(),
            _ => Vec::new(),
        }
    }

    fn edit(&mut self, text: &str) {
        self.text = text.to_string();
        self.parse_error = None;
        let typed = match self.desc.kind {
            ParamKind::Int { .. } | ParamKind::Float { .. } => decimal_point(text),
            _ => text.to_string(),
        };
        match ParamValue::parse(&self.desc, &typed) {
            Ok(value) => self.typed = Some(value),
            Err(err) => {
                let violations = err.into_violations();
                let violation = violations
                    .first()
                    .expect("ParamValue::parse returns exactly one violation");
                self.parse_error = Some(violation_text(violation));
            }
        }
        self.error = self.parse_error.clone();
    }

    /// What the field writes into its settings table; `None` leaves the key
    /// out, as a field on Auto does whatever text it holds.
    fn value(&self) -> Option<toml::Value> {
        if self.auto == Some(true) {
            return None;
        }
        match (&self.typed, &self.stored) {
            (Some(typed), _) => toml_of(typed),
            (None, stored) => stored.clone(),
        }
    }
}

fn setting_rows(table: &toml::Table) -> Vec<SettingRow> {
    table
        .iter()
        .map(|(key, value)| SettingRow {
            key: key.clone(),
            text: toml_text(value),
            stored: Some(value.clone()),
            ..SettingRow::default()
        })
        .collect()
}

impl SettingRow {
    fn value(&self) -> toml::Value {
        self.stored
            .clone()
            .unwrap_or_else(|| profile::setting_value(&self.text))
    }
}

/// Millimetres with a typographic minus: `−10`, `0.5`.
pub(crate) fn millimetres(nm: i64) -> String {
    (nm as f64 / 1e6).to_string().replace('-', "\u{2212}")
}

/// The rows that have a key, as a settings table.
fn settings_table(rows: &[SettingRow]) -> toml::Table {
    rows.iter()
        .filter(|row| !row.key.is_empty())
        .map(|row| (row.key.clone(), row.value()))
        .collect()
}

/// What a kind describes for `column`, with the group each row sits under.
fn described_rows(column: Column, kind: &KindSettings) -> Vec<(ParamDesc, Group)> {
    let tagged = |rows: &[ParamDesc], group| {
        rows.iter()
            .map(|row| (row.clone(), group))
            .collect::<Vec<_>>()
    };
    [
        tagged(&kind.shared, Group::Shared),
        tagged(&kind.settings, Group::Kind),
        tagged(
            &kind.trigger,
            if column == Column::Rail {
                Group::RailTrigger
            } else {
                Group::Kind
            },
        ),
    ]
    .concat()
}

/// The description of `kind` as `column` offers it; a rail backend is no part.
fn describe_kind(column: Column, kind: &str, table: &toml::Table) -> Option<KindSettings> {
    if column != Column::Rail && !compiled_parts().contains(&kind) {
        return None;
    }
    describe(kind, table)
}

/// One column's kind with its settings.
#[derive(Debug, Clone, PartialEq, Default)]
struct Store {
    /// `None` is the rail's own, for the Trigger and Frames columns.
    kind: Option<String>,
    /// The kind's readable name.
    name: String,
    fields: Vec<ParamField>,
    /// Device fields the kind stopped describing (the other transport's),
    /// kept with their Auto state and text for when it describes them again.
    parked: Vec<ParamField>,
    /// Keys the kind does not describe, and keys being typed.
    rows: Vec<SettingRow>,
    /// The refusal under the kind menu.
    error: Option<Text>,
}

impl Store {
    fn new(kind: Option<&str>, table: &toml::Table) -> Self {
        Self {
            kind: kind.map(str::to_string),
            rows: setting_rows(table),
            ..Self::default()
        }
    }

    fn kind_text(&self) -> Text {
        kind_text(self.kind.as_deref().unwrap_or_default(), &self.name)
    }

    fn table(&self) -> toml::Table {
        let mut table = settings_table(&self.rows);
        for field in &self.fields {
            if let Some(value) = field.value() {
                table.insert(field.id().to_string(), value);
            }
        }
        table
    }

    /// Describes the kind again from the current table: rows follow the values
    /// that select them, a free row naming a described key becomes its field,
    /// and typed text stays for every id still described. Returns what the
    /// description could not read.
    fn refresh(&mut self, column: Column) -> Option<String> {
        let Some(kind) = self.kind.clone() else {
            self.name = String::new();
            self.fields.clear();
            return None;
        };
        let Some(description) = describe_kind(column, &kind, &self.table()) else {
            self.name = kind;
            self.fields.clear();
            return None;
        };
        self.name = description.name.clone();
        let described = described_rows(column, &description);
        let mut old = std::mem::take(&mut self.fields);
        let mut at = 0;
        while at < self.rows.len() {
            let taken = described.iter().find(|(desc, _)| {
                desc.id == self.rows[at].key && !old.iter().any(|field| field.id() == desc.id)
            });
            match taken {
                Some((desc, group)) => {
                    let row = self.rows.remove(at);
                    old.push(ParamField::from_row(desc.clone(), *group, row));
                }
                None => at += 1,
            }
        }
        let parked = &mut self.parked;
        self.fields = described
            .into_iter()
            .filter_map(
                |(desc, group)| match old.iter().position(|field| field.id() == desc.id) {
                    Some(at) => {
                        let mut field = old.swap_remove(at);
                        let keep = !desc.advanced || field.required() || field.removable;
                        field.rebase(desc, group);
                        keep.then_some(field)
                    }
                    None => match parked.iter().position(|field| field.id() == desc.id) {
                        Some(at) => {
                            let mut field = parked.swap_remove(at);
                            field.rebase(desc, group);
                            Some(field)
                        }
                        None => (!desc.advanced).then(|| ParamField::new(desc, group)),
                    },
                },
            )
            .collect();
        self.parked.extend(old.into_iter().filter_map(|mut field| {
            field.found = None;
            field.auto.is_some().then_some(field)
        }));
        description.problem.map(|problem| problem.to_string())
    }
}

/// The profile editor of the Rig settings overlay, over a saved profile or a
/// new one. Nothing in it opens a device.
#[derive(Debug, Clone, PartialEq)]
pub struct RigEditor {
    /// The saved profile being edited; `None` for a new one.
    original: Option<String>,
    pub name: String,
    /// The refusal under the name field.
    pub name_error: Option<Text>,
    draft: Profile,
    mechanics: Vec<ParamField>,
    /// The Rail, Trigger and Frames columns.
    columns: [Store; 3],
    /// The last Save or Delete error.
    pub save_error: Option<Text>,
    /// The saved profiles, whose names another may not take.
    taken: Vec<String>,
}

impl RigEditor {
    fn open(original: Option<String>, draft: Profile, taken: Vec<String>) -> Self {
        let schema = profile::mechanics_schema();
        let mechanics = MOTION_IDS
            .iter()
            .map(|id| {
                let desc = schema
                    .iter()
                    .find(|desc| desc.id == *id)
                    .expect("the MOTION ids are mechanics parameters")
                    .clone();
                let mut field = ParamField::new(desc, Group::Mechanics);
                if let Some(value) = draft.mechanics.get(*id) {
                    field.text = value
                        .as_f64()
                        .expect("the MOTION parameters are floats")
                        .to_string();
                }
                field
            })
            .collect();
        let part = |part: &Option<Part>| {
            part.as_ref().map_or_else(Store::default, |p| {
                Store::new(Some(&p.backend), &p.settings)
            })
        };
        let rail = Store::new(
            Some(draft.backend.as_str()).filter(|kind| !kind.is_empty()),
            &draft.backend_settings,
        );
        let columns = [rail, part(&draft.trigger), part(&draft.frames)];
        let mut editor = Self {
            name: original.clone().unwrap_or_default(),
            original,
            name_error: None,
            draft,
            mechanics,
            columns,
            save_error: None,
            taken,
        };
        editor.settle();
        editor
    }

    pub fn is_new(&self) -> bool {
        self.original.is_none()
    }

    /// The kind column `column` names; `None` is the rail's own, or no rail
    /// backend yet.
    pub fn kind(&self, column: Column) -> Option<&str> {
        self.columns[column.index()].kind.as_deref()
    }

    /// The kind's readable name, or "From the rail" for a part column.
    pub fn kind_name(&self, column: Column) -> Text {
        match (&self.columns[column.index()], column) {
            (store, _) if store.kind.is_some() => store.kind_text(),
            (_, Column::Rail) => Text::plain(""),
            _ => Text::new(TextKey::RigOwnPart),
        }
    }

    /// The refusal under the column's kind menu.
    pub fn kind_error(&self, column: Column) -> Option<&Text> {
        self.columns[column.index()].error.as_ref()
    }

    /// The kinds the column's menu offers as (id, readable name); the empty id
    /// is the rail's own. The Trigger column leaves out a kind that only
    /// delivers frames.
    pub fn kind_choices(column: Column) -> Vec<(String, Text)> {
        let kinds = if column == Column::Rail {
            compiled_backends()
        } else {
            compiled_parts()
        };
        let own = (column != Column::Rail).then(|| (String::new(), Text::new(TextKey::RigOwnPart)));
        own.into_iter()
            .chain(
                kinds
                    .iter()
                    .filter(|id| column != Column::Trigger || serves_as_trigger(id))
                    .map(|id| {
                        let name = describe(id, &toml::Table::new())
                            .map_or_else(|| id.to_string(), |kind| kind.name);
                        (id.to_string(), kind_text(id, &name))
                    }),
            )
            .collect()
    }

    /// Frames name the trigger's kind, so one session serves both and the
    /// trigger's settings are the frames' too.
    pub fn linked(&self) -> bool {
        self.columns[2].kind.is_some() && self.columns[2].kind == self.columns[1].kind
    }

    /// The fields the column shows, in order.
    pub fn fields(&self, column: Column) -> Vec<&ParamField> {
        let [rail, trigger, frames] = &self.columns;
        match column {
            Column::Rail => self
                .mechanics
                .iter()
                .filter(|_| rail.kind.is_some())
                .chain(rail.fields.iter().filter(|f| f.group != Group::RailTrigger))
                .collect(),
            Column::Trigger if trigger.kind.is_none() => rail
                .fields
                .iter()
                .filter(|f| f.group == Group::RailTrigger)
                .collect(),
            Column::Trigger => trigger.fields.iter().collect(),
            Column::Frames if self.linked() => Vec::new(),
            Column::Frames => frames.fields.iter().collect(),
        }
    }

    /// The free rows the column shows.
    pub fn rows(&self, column: Column) -> &[SettingRow] {
        if self.takes_rows(column) {
            &self.columns[column.index()].rows
        } else {
            &[]
        }
    }

    /// Whether the column takes "Add setting": it names a kind this build can
    /// describe, and is not the frames linked to the trigger.
    pub fn takes_rows(&self, column: Column) -> bool {
        let store = &self.columns[column.index()];
        let usable = match (&store.kind, column) {
            (None, _) => false,
            (Some(_), Column::Rail) => true,
            (Some(kind), _) => compiled_parts().contains(&kind.as_str()),
        };
        usable && !(column == Column::Frames && self.linked())
    }

    /// The store whose fields the column shows.
    fn field_owner(&self, column: Column) -> Option<usize> {
        match column {
            Column::Rail => Some(0),
            Column::Trigger => Some(if self.columns[1].kind.is_none() { 0 } else { 1 }),
            Column::Frames => (!self.linked()).then_some(2),
        }
    }

    /// The text-lookup schema declaring `field`, which `column` shows.
    pub(crate) fn schema_of(&self, column: Column, field: &ParamField) -> String {
        if field.group == Group::Mechanics {
            return param_texts::CAPTURE_MECHANICS.to_string();
        }
        let kind = self
            .field_owner(column)
            .and_then(|owner| self.columns[owner].kind.as_deref())
            .expect("a column showing a kind's field names that kind");
        param_texts::capture_backend(kind)
    }

    fn field_mut(&mut self, column: Column, id: &str) -> Option<&mut ParamField> {
        if column == Column::Rail
            && let Some(at) = self.mechanics.iter().position(|f| f.id() == id)
        {
            return self.mechanics.get_mut(at);
        }
        let owner = self.field_owner(column)?;
        self.columns[owner].fields.iter_mut().find(|f| f.id() == id)
    }

    /// Whether every earlier column has its kind and no empty required value;
    /// the rail's own trigger and frames count as filled.
    pub fn column_enabled(&self, column: Column) -> bool {
        let filled = |earlier| !self.fields(earlier).iter().any(|f| f.missing());
        match column {
            Column::Rail => true,
            Column::Trigger => self.columns[0].kind.is_some() && filled(Column::Rail),
            Column::Frames => self.column_enabled(Column::Trigger) && filled(Column::Trigger),
        }
    }

    /// The label of the first empty required value, in column order.
    pub fn first_missing(&self) -> Option<Text> {
        if self.columns[0].kind.is_none() {
            return Some(Text::new(TextKey::Rail));
        }
        Column::ALL.into_iter().find_map(|column| {
            self.fields(column)
                .into_iter()
                .find(|field| field.missing())
                .map(|field| {
                    Text::new(TextKey::Plain).param(
                        self.schema_of(column, field),
                        field.id(),
                        &field.label,
                    )
                })
        })
    }

    /// What the footer asks for while Save waits: the name, then the first
    /// empty required value.
    pub fn fill_in(&self) -> Option<Text> {
        if self.name.is_empty() {
            return Some(Text::new(TextKey::ProfileNameMissing));
        }
        let missing = self.first_missing()?;
        // A value is a plain string, so the worded "Rail" has a key of its own.
        Some(if missing.key == TextKey::Rail {
            Text::new(TextKey::RailMissing)
        } else {
            Text {
                key: TextKey::ValueMissing,
                ..missing
            }
        })
    }

    /// The heading above a group of the column's fields.
    pub fn heading(&self, column: Column, group: Group) -> Text {
        match group {
            Group::Mechanics => Text::new(TextKey::RigHeadingMovement),
            Group::Shared => Text::new(TextKey::RigHeadingCamera),
            Group::Kind => self.columns[column.index()].kind_text(),
            Group::RailTrigger if self.columns[0].kind.as_deref() == Some("process") => {
                Text::new(TextKey::RigHeadingProcessTrigger)
            }
            Group::RailTrigger => {
                Text::new(TextKey::RigHeadingTrigger).value(&self.columns[0].name)
            }
        }
    }

    fn refused(&self) -> bool {
        self.mechanics.iter().any(|f| f.error.is_some())
            || self.columns.iter().any(|store| {
                store.error.is_some()
                    || store.fields.iter().any(|f| f.error.is_some())
                    || store.rows.iter().any(|r| r.error.is_some())
            })
    }

    pub fn can_save(&self) -> bool {
        !self.name.is_empty()
            && self.name_error.is_none()
            && self.first_missing().is_none()
            && !self.refused()
    }

    /// The profile's name; a saved profile may take another, never one that is
    /// taken.
    pub fn edit_name(&mut self, text: &str) {
        self.name = text.to_string();
        self.name_error = match profile::path(Path::new(""), text) {
            // The only refusal of a path.
            Err(_) => Some(Text::new(TextKey::ProfileNameInvalid).value(text)),
            Ok(_)
                if self.original.as_deref() != Some(text)
                    && self.taken.iter().any(|name| name == text) =>
            {
                Some(Text::new(TextKey::ProfileNameUsed))
            }
            Ok(_) => None,
        };
    }

    /// Chooses the column's kind, `None` being the rail's own; the previous
    /// kind's values are dropped.
    pub fn choose_kind(&mut self, column: Column, id: Option<&str>) {
        let id = id.filter(|id| !id.is_empty());
        if (column == Column::Rail && id.is_none()) || self.kind(column) == id {
            return;
        }
        self.columns[column.index()] = Store::new(id, &toml::Table::new());
        // Another trigger takes the rail's trigger rows off the screen, where
        // a refused one would hold Save unseen.
        if column == Column::Trigger && id.is_some() {
            let rail = &mut self.columns[Column::Rail.index()];
            rail.fields
                .retain(|f| f.group != Group::RailTrigger || f.error.is_none());
        }
        self.settle();
    }

    /// Types into a field; a device field on Auto goes off it, so a typed
    /// value is always the one written.
    pub fn edit_field(&mut self, column: Column, id: &str, text: &str) {
        let Some(field) = self.field_mut(column, id) else {
            return;
        };
        if field.auto == Some(true) {
            field.auto = Some(false);
        }
        field.edit(text);
        self.settle();
    }

    /// Turns the Auto switch of device field `id`; a field with no switch is
    /// left alone. The text typed before stays, and the last answer is
    /// dropped as the listing changes.
    pub fn set_auto(&mut self, column: Column, id: &str, on: bool) {
        let Some(field) = self
            .field_mut(column, id)
            .filter(|field| field.auto.is_some())
        else {
            return;
        };
        field.auto = Some(on);
        field.found = None;
        self.settle();
    }

    /// The kind id and setting key a search of the shown device field `id`
    /// lists; `None` when no such field is shown.
    pub fn device_target(&self, column: Column, id: &str) -> Option<(String, String)> {
        self.fields(column)
            .into_iter()
            .find(|field| field.id() == id && field.searchable())?;
        let kind = self.columns[self.field_owner(column)?].kind.clone()?;
        Some((kind, id.to_string()))
    }

    /// Fills the device field `id` with a chosen device, as typing it does.
    /// Any other field is left alone.
    pub fn choose_device(&mut self, column: Column, id: &str, value: &str) {
        if self.device_target(column, id).is_some() {
            self.edit_field(column, id, value);
        }
    }

    /// Stores a search's answer on the device field `id`; false, and the
    /// answer dropped, when no such field is shown any more.
    pub fn set_found(
        &mut self,
        column: Column,
        id: &str,
        found: Option<Result<DeviceList, String>>,
    ) -> bool {
        if self.device_target(column, id).is_none() {
            return false;
        }
        self.field_mut(column, id)
            .expect("a shown device field exists")
            .found = found;
        true
    }

    /// The shown field on Auto that no search has answered for yet.
    fn unlisted_auto_field(&self) -> Option<(Column, String)> {
        Column::ALL.into_iter().find_map(|column| {
            self.fields(column)
                .into_iter()
                .find(|field| field.auto == Some(true) && field.found.is_none())
                .map(|field| (column, field.id().to_string()))
        })
    }

    /// Where a folder chooser for the field starts: its text as a path. `None`
    /// when the field is not a folder field.
    pub fn folder_start(&self, column: Column, id: &str) -> Option<PathBuf> {
        self.fields(column)
            .into_iter()
            .find(|field| field.id() == id && field.folder())
            .map(|field| PathBuf::from(&field.text))
    }

    /// Fills the folder field `id` with a chosen folder, as typing its path
    /// does. Any other field is left alone.
    pub fn choose_folder(&mut self, column: Column, id: &str, folder: &Path) {
        if self.folder_start(column, id).is_some() {
            self.edit_field(column, id, &folder.display().to_string());
        }
    }

    /// Takes an added or stored key the kind keeps out of its first view off
    /// the profile.
    pub fn remove_field(&mut self, column: Column, id: &str) {
        let Some(owner) = self.field_owner(column) else {
            return;
        };
        self.columns[owner]
            .fields
            .retain(|f| f.id() != id || !f.removable);
        self.settle();
    }

    pub fn add_row(&mut self, column: Column) {
        if self.takes_rows(column) {
            self.columns[column.index()].rows.push(SettingRow {
                added: true,
                ..SettingRow::default()
            });
        }
    }

    pub fn edit_row(&mut self, column: Column, index: usize, key: &str, text: &str) {
        if !self.takes_rows(column) {
            return;
        }
        let Some(row) = self.columns[column.index()].rows.get_mut(index) else {
            return;
        };
        if row.text != text {
            row.stored = None;
        }
        row.key = key.to_string();
        row.text = text.to_string();
        self.settle();
    }

    pub fn remove_row(&mut self, column: Column, index: usize) {
        if self.takes_rows(column) && index < self.columns[column.index()].rows.len() {
            self.columns[column.index()].rows.remove(index);
            self.settle();
        }
    }

    /// Describes every column again and asks each kind's own parser what it
    /// refuses.
    fn settle(&mut self) {
        let problems = Column::ALL.map(|column| self.columns[column.index()].refresh(column));
        let linked = self.linked();
        for column in Column::ALL {
            let store = &mut self.columns[column.index()];
            for field in &mut store.fields {
                field.error = field.parse_error.clone();
            }
            for row in &mut store.rows {
                row.error = None;
            }
            store.error = None;
        }
        for column in Column::ALL {
            let skip = column == Column::Frames && linked;
            let store = &mut self.columns[column.index()];
            let Some(kind) = store.kind.clone().filter(|_| !skip) else {
                continue;
            };
            let table = store.table();
            if column != Column::Rail {
                let part = Part {
                    backend: kind.clone(),
                    settings: table.clone(),
                };
                if let Err(err) = check_part(column.field(), &part) {
                    store.error = Some(Text::plain(err.to_string()));
                    continue;
                }
            }
            match check_settings(&kind, &table) {
                Ok(()) => store.error = problems[column.index()].clone().map(Text::plain),
                Err(OpenError::NotAvailable { .. }) if column == Column::Rail => {}
                Err(OpenError::Settings { key, detail }) => {
                    if let Some(field) = store.fields.iter_mut().find(|f| f.id() == key) {
                        field.error.get_or_insert(Text::plain(detail));
                    } else if let Some(row) = store.rows.iter_mut().find(|r| r.key == key) {
                        row.error = Some(detail);
                    } else {
                        let label = describe_kind(column, &kind, &table)
                            .and_then(|kind| {
                                described_rows(column, &kind)
                                    .into_iter()
                                    .find(|(desc, _)| desc.id == key)
                            })
                            .map_or_else(|| key.clone(), |(desc, _)| desc.label);
                        store.error = Some(
                            Text::new(TextKey::FieldRefused)
                                .param(param_texts::capture_backend(&kind), key, label)
                                .value(detail),
                        );
                    }
                }
                Err(err) => store.error = Some(Text::plain(err.to_string())),
            }
        }
    }

    /// The profile Save writes: the stored one with the typed MOVEMENT values
    /// laid over its mechanics, whose other keys stay as they are.
    fn profile(&self) -> Profile {
        let mut profile = self.draft.clone();
        for field in &self.mechanics {
            if let Some(value) = &field.typed {
                profile
                    .mechanics
                    .insert(field.id().to_string(), value.clone());
            }
        }
        let [rail, trigger, frames] = &self.columns;
        profile.backend = rail.kind.clone().unwrap_or_default();
        profile.backend_settings = rail.table();
        profile.trigger = trigger.kind.as_ref().map(|backend| Part {
            backend: backend.clone(),
            settings: trigger.table(),
        });
        profile.frames = frames.kind.as_ref().map(|backend| Part {
            backend: backend.clone(),
            settings: if self.linked() {
                trigger.table()
            } else {
                frames.table()
            },
        });
        profile
    }
}

/// How the last move ended, as the jog bar shows it.
#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct MoveReport {
    /// The axis's minimum step, when the requested step was below it.
    pub raised_to_nm: Option<u64>,
    /// Why the move was refused or failed while the rig stayed connected.
    pub error: Option<JogError>,
}

/// Where the last sweep for the capture range stands.
#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) enum SweepState {
    /// None ran, or the last one was stopped.
    #[default]
    Idle,
    Running,
    /// It finished; [`Sweep::report`] holds what it measured.
    Reported,
    /// It was refused or failed, and why.
    Failed(Text),
}

/// The running or last sweep.
#[derive(Debug, Clone, Default)]
pub(crate) struct Sweep {
    pub state: SweepState,
    /// Shots logged, of the sweep's positions.
    pub done: usize,
    pub total: usize,
    /// Frames scored once the sweep is done, of `total`; 0 before.
    pub scored: usize,
    /// The last finished sweep's visits and range; a later stop or failure
    /// leaves it, closing the rig drops it.
    pub report: Option<SearchReport>,
}

/// Where the last capture run stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum CaptureState {
    /// None ran.
    #[default]
    Idle,
    Running,
    Paused,
    Stopped,
    /// A device, file or scoring failure ended it.
    Failed,
    /// Its settings, plan or folder were refused.
    Refused,
    Finished,
}

/// The running or last capture run. It outlives its connection, since the
/// folder's log can be resumed on a reopened rig; choosing another profile
/// drops an ended one.
#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct CaptureRun {
    pub state: CaptureState,
    /// A stop was asked for and the run has not ended.
    pub stopping: bool,
    /// Shots logged, of the running pass's targets.
    pub done: usize,
    pub total: usize,
    /// Frames scored so far, of those the running coverage check scores; set
    /// while the check runs, cleared by the next shot, position or check.
    pub scoring: Option<(usize, usize)>,
    /// Why the stop, failure or refusal ended it.
    pub message: Option<Text>,
    /// What this session saw the current stack shoot.
    pub shots: Vec<ShotRecord>,
    /// Why no frame arrived, by index into `shots`.
    pub missed: BTreeMap<usize, String>,
    /// The latest coverage check of the current stack.
    pub report: Option<PassReport>,
    /// Whether any check of the current stack flagged a gap.
    pub flagged: bool,
    /// The second axis's position, from 0, and their count, while a plan runs.
    pub position: Option<(usize, usize)>,
    /// That position's value and unit.
    pub axis_value: (i64, String),
    /// The last coverage check of each of those positions; a resumed run's
    /// stacks leave out the ones finished before it.
    pub earlier_checks: BTreeMap<usize, (PassReport, bool)>,
    /// Targets of one stack's main pass.
    pub per_stack: usize,
    /// The run's re-shoot limit.
    pub passes: u32,
    /// The rail's minimum step, as the rig reported it at the start.
    pub min_step_nm: Option<u64>,
    /// A finished run's stacks: index, second axis value and outcome.
    pub stacks: Vec<(usize, Option<i64>, reshoot::Outcome)>,
    /// A range, step or Settings field changed after this run ended.
    pub card_retired: bool,
}

impl CaptureRun {
    /// The re-shoot pass under way: the latest check's while it names targets.
    pub(crate) fn reshoot_pass(&self) -> Option<u32> {
        let report = self.report.as_ref()?;
        (!report.targets_nm.is_empty()).then_some(report.pass)
    }
}

/// What a capture run shoots and where.
#[derive(Debug, Clone)]
pub(crate) struct CaptureRequest {
    pub plan: Option<Plan>,
    pub targets: Vec<i64>,
    /// The TIMING values the user typed over the profile's.
    pub typed: ParamValues,
    pub passes: u32,
    pub out_dir: PathBuf,
    /// How the run treats a folder that holds an earlier run.
    pub start: Start,
}

/// What a running capture delivered for the live preview.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum CaptureDelivery {
    /// The frames from here on belong to another stack.
    NewStack,
    /// A shot's frame, where it landed.
    Frame(PathBuf),
}

/// What a device search lists with: the backend id, the setting key and a
/// stop flag the listing returns early on.
pub type DeviceLister =
    Arc<dyn Fn(&str, &str, &AtomicBool) -> Result<DeviceList, OpenError> + Send + Sync>;

/// The one device search of the editor, on its own thread.
struct DeviceSearch {
    column: Column,
    id: String,
    /// The user pressed the field's search button, so its answer opens the
    /// "Choose a device" dialog; an automatic listing only fills the field's
    /// line.
    pressed: bool,
    stop: Arc<AtomicBool>,
    /// Behind a lock so the session stays `Sync`, as the rig worker's events.
    answer: Mutex<mpsc::Receiver<Result<DeviceList, String>>>,
}

/// The "Choose a device" dialog over the devices a pressed search found.
#[derive(Debug, Clone, PartialEq)]
pub struct DeviceChoice {
    pub column: Column,
    pub id: String,
    pub devices: Vec<FoundDevice>,
    /// The value of the highlighted device.
    pub selected: String,
}

impl DeviceChoice {
    /// The dialog's rows in the order found: the value, the value again as the
    /// row's key and its detail, ` · automatic` after it on the automatic one.
    pub fn rows(&self) -> Vec<(String, String, Text)> {
        self.devices
            .iter()
            .map(|device| {
                let note = match (device.detail.as_str(), device.automatic) {
                    (detail, false) => Text::plain(detail),
                    ("", true) => Text::new(TextKey::DeviceChoiceAutomatic),
                    (detail, true) => Text::new(TextKey::DeviceChoiceAutomaticDetail).value(detail),
                };
                (device.value.clone(), device.value.clone(), note)
            })
            .collect()
    }
}

/// A lister that answers the `--simulated-devices` scenario `one` (an
/// automatic FT232R-shaped port), `several` (two, none automatic), `many`
/// (thirty Bluetooth peripherals, none automatic), `none`, `error` or `slow`,
/// and reads no device of this machine; `None` for any other name.
#[cfg(feature = "capture-simulator")]
pub fn simulated_devices(scenario: &str) -> Option<DeviceLister> {
    let port = |name: &str, automatic| FoundDevice {
        value: name.to_string(),
        detail: "0403:6001 \u{b7} FT232R USB UART \u{b7} FTDI".to_string(),
        automatic,
    };
    let listing = |devices: Vec<FoundDevice>, reason: Option<&str>| -> DeviceLister {
        let list = DeviceList {
            devices,
            reason: reason.map(str::to_string),
        };
        Arc::new(move |_, _, _| Ok(list.clone()))
    };
    Some(match scenario {
        "one" => listing(vec![port("/dev/ttyUSB0", true)], None),
        "several" => listing(
            vec![port("/dev/ttyUSB0", false), port("/dev/ttyUSB1", false)],
            Some(
                "several controllers found (/dev/ttyUSB0, /dev/ttyUSB1); set `port` to one of them",
            ),
        ),
        "many" => listing(
            (1..=30)
                .map(|n| FoundDevice {
                    value: format!("AA:BB:CC:DD:EE:{n:02X}"),
                    detail: format!("Peripheral {n}"),
                    automatic: false,
                })
                .collect(),
            Some("several controllers found; set `device` to one of them"),
        ),
        "none" => listing(
            Vec::new(),
            Some(
                "no WeMacro controller found on USB; plug it in or set `port` to its serial device",
            ),
        ),
        "error" => Arc::new(|_, key, _| {
            Err(OpenError::Settings {
                key: key.to_string(),
                detail: "the system's device table could not be read".to_string(),
            })
        }),
        "slow" => slow_devices(Duration::from_secs(10)),
        _ => return None,
    })
}

/// A Bluetooth-shaped listing that takes `wait` to answer two peripherals,
/// and answers nothing found, with the stop reason, once its stop flag goes
/// up.
#[cfg(feature = "capture-simulator")]
fn slow_devices(wait: Duration) -> DeviceLister {
    Arc::new(move |_, _, stop| {
        let deadline = Instant::now() + wait;
        while Instant::now() < deadline {
            if stop.load(Ordering::SeqCst) {
                return Ok(DeviceList {
                    devices: Vec::new(),
                    reason: Some(
                        "the search was stopped before a WeMacro controller showed up".to_string(),
                    ),
                });
            }
            thread::sleep(Duration::from_millis(50));
        }
        let peripheral = |address: &str, name: &str, automatic| FoundDevice {
            value: address.to_string(),
            detail: name.to_string(),
            automatic,
        };
        Ok(DeviceList {
            devices: vec![
                peripheral("AA:BB:CC:DD:EE:01", "HC-08", true),
                peripheral("11:22:33:44:55:66", "Headphones", false),
            ],
            reason: None,
        })
    })
}

/// The saved profiles, the chosen one, its connection and its last test.
#[derive(Default)]
pub struct RigSession {
    config_dir: Option<PathBuf>,
    profiles: Vec<String>,
    selected: Option<(String, Profile)>,
    status: Option<RigStatus>,
    test: Option<TestRun>,
    /// `test` was stopped and taken off the screen; it is dropped once the
    /// worker reports its end.
    test_dismissed: bool,
    /// Stops the latest connection test; each run has its own.
    test_stop: Arc<AtomicBool>,
    /// Stops the latest jog or go-to; each move has its own.
    move_stop: Arc<AtomicBool>,
    /// The `left` flag of every connect sent for the chosen profile.
    connect_left: Arc<AtomicBool>,
    /// Commands sent and not yet answered.
    pending: usize,
    worker: Option<Worker>,
    /// What the open rig's axis reports.
    axis: Option<AxisCapabilities>,
    /// The open rig's axis, kept so a stop reaches it while the worker blocks
    /// in a move.
    axis_handle: Option<Arc<dyn Axis>>,
    /// The axis a queued `Close` will let go of, so a stop still reaches it
    /// until the rig is closed.
    closing_axis: Option<Weak<dyn Axis>>,
    /// The last position read back; it stays at the start while a move runs.
    position_nm: Option<i64>,
    moving: bool,
    last_move: MoveReport,
    /// Whether the open rig has a frame source.
    frame_source: bool,
    /// What the open rig's second axis reports.
    second_axis: Option<AxisCapabilities>,
    /// The running sweep's control, which stops it while the worker blocks.
    sweep_control: Option<Arc<RunControl>>,
    /// A stop was asked of the running sweep.
    sweep_stopping: bool,
    sweep: Sweep,
    /// The open rig's second axis, so a capture's stop halts it too.
    second_axis_handle: Option<Arc<dyn Axis>>,
    /// The running capture's control, which pauses and stops it while the
    /// worker blocks.
    capture_control: Option<Arc<RunControl>>,
    capture: CaptureRun,
    /// The running capture's output folder, and the folder under it the
    /// current stack's frames land in.
    capture_out_dir: PathBuf,
    capture_stack_dir: PathBuf,
    /// Delivered since [`Self::take_capture_frames`] last ran.
    capture_deliveries: Vec<CaptureDelivery>,
    /// The shots a resumed run's logs held at its start, by stack folder,
    /// until its list takes them.
    capture_logged: HashMap<PathBuf, Vec<ShotRecord>>,
    /// Drop-folder files the running capture refused, until taken.
    capture_rejected: Vec<Rejected>,
    /// The Rig settings overlay's editor while it is open.
    editor: Option<RigEditor>,
    /// What the editor's device search lists with; `None` reads the system's
    /// devices.
    device_lister: Option<DeviceLister>,
    device_search: Option<DeviceSearch>,
    /// Held by the thread of every device listing while it lists, so a
    /// stopped listing that is still ending is over before the next begins.
    listing: Arc<Mutex<()>>,
    device_choice: Option<DeviceChoice>,
}

impl Drop for RigSession {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl RigSession {
    /// A session over the profiles under `config_dir`; `None` has no profiles.
    pub fn new(config_dir: Option<PathBuf>) -> Self {
        let mut session = Self::default();
        session.config_dir = config_dir;
        session.reread_profiles();
        session
    }

    fn reread_profiles(&mut self) {
        self.profiles = rig::profile_dir(self.config_dir.as_deref())
            .and_then(|dir| profile::list(&dir).ok())
            .unwrap_or_default();
    }

    fn profile_dir(&self) -> Result<PathBuf, Text> {
        rig::profile_dir(self.config_dir.as_deref())
            .ok_or_else(|| Text::new(TextKey::NoProfileFolder))
    }

    pub fn profiles(&self) -> &[String] {
        &self.profiles
    }

    pub(crate) fn selected_name(&self) -> Option<&str> {
        self.selected.as_ref().map(|(name, _)| name.as_str())
    }

    /// The chosen profile's backend id, shown as profile data.
    fn backend(&self) -> Option<&str> {
        self.selected.as_ref().map(|(_, p)| p.backend.as_str())
    }

    pub fn status(&self) -> RigStatus {
        match (&self.selected, &self.status) {
            (None, _) => RigStatus::NoneChosen,
            (Some(_), None) => RigStatus::NotConnected,
            (Some(_), Some(status)) => status.clone(),
        }
    }

    /// The header and popover for the current state.
    pub fn view(&self) -> RigHeaderView {
        let status = self.status();
        let backend = self.backend().unwrap_or_default().to_string();
        let connecting = status == RigStatus::Connecting;
        // A connection test or a capture holds the rail, so no connect starts
        // beside it.
        let can_connect = !connecting && !self.testing() && !self.capturing();
        let (dot, line, action) = match &status {
            RigStatus::NoneChosen => ("not-connected", Text::plain(""), TextKey::RigConnect),
            RigStatus::NotConnected | RigStatus::DriverUnconfirmed { .. } => (
                "not-connected",
                Text::new(TextKey::RigNotConnected),
                TextKey::RigConnect,
            ),
            RigStatus::Connecting => (
                "not-connected",
                Text::new(TextKey::RigConnecting),
                TextKey::RigConnect,
            ),
            RigStatus::Connected => {
                let name = describe(&backend, &toml::Table::new())
                    .map_or_else(|| backend.clone(), |kind| kind.name);
                (
                    "connected",
                    Text::new(TextKey::RigConnected).text(kind_text(&backend, &name)),
                    TextKey::RigDisconnect,
                )
            }
            RigStatus::Failed { cause, .. } => {
                ("error", Text::new(cause.keys().0), TextKey::RigConnect)
            }
        };
        let (error_title, error_message) = match &status {
            RigStatus::Failed { message, .. } => (line.clone(), message.clone()),
            _ => (Text::plain(""), String::new()),
        };
        let chosen_name = self.selected_name();
        RigHeaderView {
            dot,
            name: chosen_name.map_or_else(|| Text::new(TextKey::RigNone), Text::plain),
            failed: matches!(status, RigStatus::Failed { .. }),
            status: line,
            action: Text::new(action),
            action_enabled: chosen_name.is_some() && can_connect,
            chosen: chosen_name.is_some(),
            connected: status == RigStatus::Connected,
            backend,
            error_title,
            error_message,
            profiles: self
                .profiles
                .iter()
                .map(|name| {
                    let chosen = chosen_name == Some(name.as_str());
                    (
                        name.clone(),
                        if chosen { dot } else { "not-connected" },
                        chosen,
                    )
                })
                .collect(),
            test_enabled: chosen_name.is_some() && !connecting && !self.capturing(),
            can_create: self.config_dir.is_some(),
            locked: self.capturing(),
            driver: match status {
                RigStatus::DriverUnconfirmed { path, .. } => Some(path.display().to_string()),
                _ => None,
            },
        }
    }

    pub fn test(&self) -> Option<&TestRun> {
        self.test.as_ref()
    }

    /// A connection test runs, a dismissed one included. It holds the rail
    /// until the worker reports its end: no move, sweep, capture or connect
    /// starts.
    pub(crate) fn testing(&self) -> bool {
        self.test.as_ref().is_some_and(TestRun::running)
    }

    /// The latest connection test was asked to stop.
    pub(crate) fn test_stopped(&self) -> bool {
        self.test_stop.load(Ordering::SeqCst)
    }

    /// The worker has commands it has not answered yet.
    pub fn busy(&self) -> bool {
        self.pending > 0
    }

    /// Chooses profile `name`, closing a rig that is open or opening. Returns
    /// the load error, or the refusal while a capture holds the rail.
    pub fn select(&mut self, name: &str) -> Result<(), Text> {
        if self.capturing() {
            return Err(Text::new(TextKey::CaptureRunning));
        }
        let loaded = profile::load(&self.profile_dir()?, name)
            .map_err(|err| Text::plain(err.to_string()))?;
        self.choose(name.to_string(), loaded);
        Ok(())
    }

    fn choose(&mut self, name: String, profile: Profile) {
        // Another rig must not be offered this one's run to resume.
        if self.selected_name() != Some(name.as_str()) {
            self.capture = CaptureRun::default();
        }
        self.leave_profile();
        self.selected = Some((name, profile));
        self.status = None;
        self.close_test();
    }

    /// Whether the connected rig's axis reports its travel; `None` while no
    /// rig is connected.
    pub fn travel_reported(&self) -> Option<bool> {
        match (self.status(), &self.axis) {
            (RigStatus::Connected, Some(axis)) => Some(axis.travel_nm.is_some()),
            _ => None,
        }
    }

    /// The connected axis's reported travel in nanometres; `None` while no
    /// rig is connected or the axis reports none.
    pub(crate) fn travel_nm(&self) -> Option<(i64, i64)> {
        self.axis
            .as_ref()
            .filter(|_| self.status() == RigStatus::Connected)
            .and_then(|axis| axis.travel_nm)
    }

    /// Whether the connected axis's position is `Counted`, empty words when
    /// the rail reports it; `None` while no rig is connected.
    pub(crate) fn axis_report(&self) -> Option<Text> {
        let axis = self
            .axis
            .as_ref()
            .filter(|_| self.status() == RigStatus::Connected)?;
        Some(match axis.provenance {
            Provenance::Read => Text::plain(""),
            Provenance::Counted => Text::new(TextKey::ProvenanceCounted),
        })
    }

    pub fn editor(&self) -> Option<&RigEditor> {
        self.editor.as_ref()
    }

    pub fn editor_mut(&mut self) -> Option<&mut RigEditor> {
        self.editor.as_mut()
    }

    /// Opens the editor on saved profile `name`, or on a new profile for
    /// `None`. Returns the load error.
    pub fn open_editor(&mut self, name: Option<&str>) -> Result<(), Text> {
        let draft = match name {
            Some(name) => profile::load(&self.profile_dir()?, name)
                .map_err(|err| Text::plain(err.to_string()))?,
            None => Profile {
                backend: String::new(),
                backend_settings: toml::Table::new(),
                trigger: None,
                frames: None,
                mechanics: ParamValues::new(),
            },
        };
        self.stop_device_search();
        self.editor = Some(RigEditor::open(
            name.map(str::to_string),
            draft,
            self.profiles.clone(),
        ));
        self.list_automatic();
        Ok(())
    }

    pub fn cancel_editor(&mut self) {
        self.editor = None;
        self.stop_device_search();
    }

    /// Lists devices with `lister` instead of the system's.
    pub fn set_device_lister(&mut self, lister: DeviceLister) {
        self.device_lister = Some(lister);
    }

    /// A device search runs, whichever field it is for.
    pub fn searching(&self) -> bool {
        self.device_search.is_some()
    }

    /// The search button of field `id` shows a running search.
    pub fn device_searching(&self, column: Column, id: &str) -> bool {
        self.device_search
            .as_ref()
            .is_some_and(|search| search.column == column && search.id == id)
    }

    /// The "Choose a device" dialog while a pressed search's answer waits for
    /// a choice.
    pub fn device_choice(&self) -> Option<&DeviceChoice> {
        self.device_choice.as_ref()
    }

    /// Why a search of device field `id` is refused: a rig of the field's kind
    /// connects or is being tested, or is connected and holds its device.
    pub(crate) fn device_search_refusal(&self, column: Column, id: &str) -> Option<TextKey> {
        let (kind, _) = self.editor.as_ref()?.device_target(column, id)?;
        let status = self.status();
        let testing = self.testing();
        if !testing && !matches!(status, RigStatus::Connecting | RigStatus::Connected) {
            return None;
        }
        let (_, chosen) = self.selected.as_ref()?;
        let parts = [&chosen.trigger, &chosen.frames]
            .into_iter()
            .flatten()
            .map(|part| part.backend.as_str());
        if !std::iter::once(chosen.backend.as_str())
            .chain(parts)
            .any(|held| held == kind)
        {
            return None;
        }
        Some(if testing || status == RigStatus::Connecting {
            TextKey::DeviceWait
        } else {
            TextKey::DeviceLocked
        })
    }

    /// The line under device field `id` and whether it reports a failure.
    /// While a rig of the field's kind holds the device, connects or is being
    /// tested it says why the search is greyed, and nothing for a field on
    /// Auto, which lists nothing; otherwise it is the field's own note.
    pub fn device_line(&self, column: Column, id: &str) -> Option<(Text, bool)> {
        let field = self
            .editor
            .as_ref()?
            .fields(column)
            .into_iter()
            .find(|field| field.id() == id)?;
        match self.device_search_refusal(column, id) {
            Some(_) if field.auto() == Some(true) => None,
            Some(refusal) => Some((Text::new(refusal), false)),
            None => field.device_note(),
        }
    }

    /// The search button of device field `id`: starts a search, or stops the
    /// one running for the field, whose answer then arrives as it stands.
    /// Nothing starts while another search runs or a rig of the field's kind
    /// connects, is being tested or holds the device.
    pub fn press_device_search(&mut self, column: Column, id: &str) {
        if let Some(search) = &self.device_search {
            if search.pressed && search.column == column && search.id == id {
                search.stop.store(true, Ordering::SeqCst);
            }
            return;
        }
        let pressable = self.editor.as_ref().is_some_and(|editor| {
            editor
                .fields(column)
                .iter()
                .any(|field| field.id() == id && field.searchable() && field.auto != Some(true))
        });
        if pressable && self.device_search_refusal(column, id).is_none() {
            self.start_device_search(column, id, true);
        }
    }

    /// Turns the Auto switch of device field `id`, ending the field's own
    /// search; turning it on lists the field.
    pub fn set_device_auto(&mut self, column: Column, id: &str, on: bool) {
        if self.device_searching(column, id) {
            self.stop_device_search();
        }
        if let Some(editor) = self.editor.as_mut() {
            editor.set_auto(column, id, on);
        }
        if on {
            self.list_automatic();
        }
    }

    /// Lists the device field the editor shows on Auto and no search has
    /// answered for, unless a search is running or a rig of its kind
    /// connects, is being tested or holds the device.
    pub fn list_automatic(&mut self) {
        let orphaned = self.device_search.as_ref().is_some_and(|search| {
            self.editor
                .as_ref()
                .is_none_or(|editor| editor.device_target(search.column, &search.id).is_none())
        });
        if orphaned {
            self.stop_device_search();
        }
        if self.device_search.is_some() {
            return;
        }
        let Some((column, id)) = self
            .editor
            .as_ref()
            .and_then(RigEditor::unlisted_auto_field)
        else {
            return;
        };
        if self.device_search_refusal(column, &id).is_none() {
            self.start_device_search(column, &id, false);
        }
    }

    fn start_device_search(&mut self, column: Column, id: &str, pressed: bool) {
        let Some(editor) = self.editor.as_mut() else {
            return;
        };
        let Some((kind, key)) = editor.device_target(column, id) else {
            return;
        };
        editor.set_found(column, id, None);
        let lister = self
            .device_lister
            .clone()
            .unwrap_or_else(|| -> DeviceLister { Arc::new(list_devices) });
        let stop = Arc::new(AtomicBool::new(false));
        let (sender, answer) = mpsc::channel();
        let raised = Arc::clone(&stop);
        let listing = Arc::clone(&self.listing);
        thread::Builder::new()
            .name("device-search".to_string())
            .spawn(move || {
                // The lock guards no data; a listing that panicked leaves it usable.
                let turn = listing.lock().unwrap_or_else(PoisonError::into_inner);
                let found = lister(&kind, &key, &raised).map_err(|err| err.to_string());
                drop(turn);
                // The receiver is gone once the editor closed; nothing is left to tell.
                let _ = sender.send(found);
            })
            .expect("the device search thread spawns");
        self.device_search = Some(DeviceSearch {
            column,
            id: id.to_string(),
            pressed,
            stop,
            answer: Mutex::new(answer),
        });
    }

    /// Ends the running search, dropping its answer, and closes the dialog.
    pub fn stop_device_search(&mut self) {
        if let Some(search) = self.device_search.take() {
            search.stop.store(true, Ordering::SeqCst);
        }
        self.device_choice = None;
    }

    /// Takes the search's answer once it arrived; true when it did. A pressed
    /// search that found devices opens the dialog.
    fn take_device_answer(&mut self) -> bool {
        let Some(search) = &self.device_search else {
            return false;
        };
        let received = search
            .answer
            .lock()
            .expect("the device answer channel is only locked here")
            .try_recv();
        let answer = match received {
            Ok(answer) => answer,
            Err(mpsc::TryRecvError::Empty) => return false,
            Err(mpsc::TryRecvError::Disconnected) => {
                Err("the device search ended without an answer".to_string())
            }
        };
        let search = self
            .device_search
            .take()
            .expect("the search that answered is still there");
        let Some(editor) = self.editor.as_mut() else {
            return true;
        };
        let current = editor
            .fields(search.column)
            .iter()
            .find(|field| field.id() == search.id)
            .map(|field| field.text.clone());
        if let Err(error) = &answer {
            tracing::warn!("device search: {error}");
        }
        let described = editor.set_found(search.column, &search.id, Some(answer.clone()));
        let (true, true, Some(current), Ok(list)) = (described, search.pressed, current, answer)
        else {
            return true;
        };
        let Some(pick) = list
            .devices
            .iter()
            .find(|device| device.value == current)
            .or_else(|| list.devices.iter().find(|device| device.automatic))
            .or(list.devices.first())
        else {
            return true;
        };
        self.device_choice = Some(DeviceChoice {
            column: search.column,
            id: search.id,
            selected: pick.value.clone(),
            devices: list.devices,
        });
        true
    }

    /// Highlights `value` in the dialog; a value the list lacks is ignored.
    pub fn select_device(&mut self, value: &str) {
        if let Some(choice) = self.device_choice.as_mut()
            && choice.devices.iter().any(|device| device.value == value)
        {
            choice.selected = value.to_string();
        }
    }

    /// Writes the highlighted device into its field and closes the dialog.
    pub fn confirm_device_choice(&mut self) {
        if let Some(choice) = self.device_choice.take()
            && let Some(editor) = self.editor.as_mut()
        {
            editor.choose_device(choice.column, &choice.id, &choice.selected);
        }
    }

    /// Closes the dialog and writes nothing.
    pub fn cancel_device_choice(&mut self) {
        self.device_choice = None;
    }

    /// Whether the edited profile differs from the chosen one in anything but
    /// its name (which is the file name, not a field): every field counts,
    /// the MOVEMENT values included.
    fn changes_connection(&self, editor: &RigEditor) -> bool {
        let chosen = self
            .selected
            .as_ref()
            .filter(|(name, _)| editor.original.as_deref() == Some(name.as_str()));
        chosen.is_some_and(|(_, stored)| editor.profile() != *stored)
    }

    /// Why Save is refused while a capture holds the rail: another name would
    /// choose another profile, and any other change would close the rig
    /// under the capture.
    pub(crate) fn save_refusal(&self) -> Option<Text> {
        let editor = self.editor.as_ref()?;
        if !self.capturing() {
            return None;
        }
        if self.selected_name() != Some(editor.name.as_str()) {
            return Some(Text::new(TextKey::SaveRefusedName));
        }
        self.changes_connection(editor)
            .then(|| Text::new(TextKey::SaveRefusedChanges))
    }

    /// Whether Save takes input: the editor is valid and no capture refuses it.
    pub(crate) fn editor_can_save(&self) -> bool {
        self.editor
            .as_ref()
            .is_some_and(|editor| editor.can_save() && self.save_refusal().is_none())
    }

    /// Writes the edited profile and chooses it, closing the editor; true
    /// once saved. A rename writes the new file, then removes the old one; a
    /// failed removal keeps both and shows its error. The chosen profile stays
    /// chosen under its new name, with its connection; one changed in anything but
    /// its name while connected is disconnected, and the user
    /// connects again. The error stays in the editor. Ignored while the editor
    /// is invalid or a capture refuses the save.
    pub fn save_editor(&mut self) -> bool {
        if !self.editor_can_save() {
            return false;
        }
        let dir = self.profile_dir();
        let Some(editor) = self.editor.as_ref() else {
            return false;
        };
        let profile = editor.profile();
        let name = editor.name.clone();
        let original = editor.original.clone().filter(|old| *old != name);
        let reopen = self.changes_connection(editor);
        let written = dir.and_then(|dir| {
            let plain = |err: profile::ProfileError| Text::plain(err.to_string());
            profile::save(&dir, &name, &profile).map_err(plain)?;
            match &original {
                Some(old) => profile::remove(&dir, old).map_err(plain),
                None => Ok(()),
            }
        });
        if let Err(err) = written {
            if let Some(editor) = self.editor.as_mut() {
                editor.save_error = Some(err);
            }
            return false;
        }
        let edited = self.editor.take().and_then(|editor| editor.original);
        self.stop_device_search();
        self.reread_profiles();
        let chosen = self.selected_name().map(str::to_string);
        if chosen.is_some() && chosen == edited.or(Some(name.clone())) {
            self.selected = Some((name, profile));
            if reopen {
                self.disconnect();
            }
        } else {
            self.choose(name, profile);
        }
        true
    }

    /// Removes the edited profile from the store, then closes its open or
    /// opening rig; true once removed. The error stays in the editor. Ignored
    /// while a capture holds the rail.
    pub fn delete_profile(&mut self) -> bool {
        if self.capturing() {
            return false;
        }
        let Some(name) = self.editor.as_ref().and_then(|e| e.original.clone()) else {
            return false;
        };
        let chosen = self.selected_name() == Some(name.as_str());
        let removed = self.profile_dir().and_then(|dir| {
            profile::remove(&dir, &name).map_err(|err| Text::plain(err.to_string()))
        });
        if let Err(err) = removed {
            if let Some(editor) = self.editor.as_mut() {
                editor.save_error = Some(err);
            }
            return false;
        }
        if chosen {
            self.leave_profile();
            self.selected = None;
            self.status = None;
            self.close_test();
        }
        self.editor = None;
        self.stop_device_search();
        self.reread_profiles();
        true
    }

    fn send(&mut self, command: Command) {
        let config_dir = self.config_dir.clone();
        let worker = self.worker.get_or_insert_with(|| Worker::spawn(config_dir));
        worker
            .commands
            .send(command)
            .expect("the rig worker lives as long as its session");
        self.pending += 1;
    }

    /// The connected axis's last read-back position; `None` while no rig is
    /// connected or the read failed.
    pub fn position_nm(&self) -> Option<i64> {
        self.position_nm
            .filter(|_| self.status() == RigStatus::Connected)
    }

    pub fn moving(&self) -> bool {
        self.moving
    }

    pub(crate) fn last_move(&self) -> &MoveReport {
        &self.last_move
    }

    /// The coarse and fine jog steps in nanometres: the chosen profile's
    /// mechanics over the jog defaults.
    pub(crate) fn jog_steps(&self) -> (u64, u64) {
        let profile = self.selected.as_ref().map(|(_, p)| p);
        let values = profile::layer_mechanics(profile, &JOG_PARAMS, ParamValues::new())
            .expect("a loaded profile's mechanics are validated against the jog schema");
        (
            setup::jog_step_nm(&values, false),
            setup::jog_step_nm(&values, true),
        )
    }

    pub(crate) fn frame_source(&self) -> bool {
        self.status() == RigStatus::Connected && self.frame_source
    }

    /// The stack folder a run into `out_dir` goes on in: the last run's current
    /// stack when `out_dir` is that run's folder, else `out_dir` itself.
    fn stack_dir<'a>(&'a self, out_dir: &'a Path) -> &'a Path {
        if out_dir == self.capture_out_dir {
            &self.capture_stack_dir
        } else {
            out_dir
        }
    }

    /// The frames listed in the capture log of the stack a run into `out_dir`
    /// goes on in, in log order; none for a log that does not read.
    pub(crate) fn logged_frames(&self, out_dir: &Path) -> Vec<PathBuf> {
        let folder = self.stack_dir(out_dir);
        match capture_log::read(&folder.join(CAPTURE_LOG)) {
            Ok(log) => log
                .shots
                .into_iter()
                .filter_map(|shot| Some(folder.join(shot.frame?)))
                .collect(),
            Err(err) => {
                tracing::warn!("the resumed preview starts empty: {err}");
                Vec::new()
            }
        }
    }

    /// What the connected rig's second axis reports; `None` while no rig is
    /// connected or it has none.
    pub(crate) fn second_axis(&self) -> Option<&AxisCapabilities> {
        self.second_axis
            .as_ref()
            .filter(|_| self.status() == RigStatus::Connected)
    }

    pub(crate) fn sweep(&self) -> &Sweep {
        &self.sweep
    }

    /// A sweep for the capture range runs.
    pub fn sweeping(&self) -> bool {
        self.sweep_control.is_some()
    }

    /// The running sweep was asked to stop and has not reported its end.
    pub(crate) fn sweep_stopping(&self) -> bool {
        self.sweeping() && self.sweep_stopping
    }

    pub(crate) fn capture(&self) -> &CaptureRun {
        &self.capture
    }

    /// Marks the ended run as superseded by a changed setting.
    pub(crate) fn retire_capture_card(&mut self) {
        if !self.capturing() {
            self.capture.card_retired = true;
        }
    }

    /// A capture run holds the rail, a paused one included.
    pub(crate) fn capturing(&self) -> bool {
        self.capture_control.is_some()
    }

    /// Test-only: an idle run control with no worker behind it, so the rig
    /// reads as capturing.
    #[cfg(test)]
    pub(crate) fn hold_idle_capture_for_test(&mut self) {
        self.capture_control = Some(Arc::new(RunControl::over(Vec::new())));
    }

    /// Whether a move, a sweep, a capture or a connection test runs.
    pub(crate) fn rail_moving(&self) -> bool {
        self.moving || self.sweeping() || self.capturing() || self.testing()
    }

    fn start_move(&mut self, command: impl FnOnce(Arc<AtomicBool>) -> Command) {
        if self.status() != RigStatus::Connected || self.rail_moving() {
            return;
        }
        self.moving = true;
        self.last_move = MoveReport::default();
        self.move_stop = Arc::default();
        self.send(command(Arc::clone(&self.move_stop)));
    }

    /// Moves the connected axis by `steps` of `step_nm`; ignored while
    /// [`Self::rail_moving`].
    pub(crate) fn jog(&mut self, steps: i64, step_nm: u64) {
        self.start_move(|stop| Command::Jog {
            steps,
            step_nm,
            stop,
        });
    }

    /// Moves the connected axis to `target_nm`; ignored as [`Self::jog`] is.
    pub(crate) fn go_to(&mut self, target_nm: i64) {
        self.start_move(|stop| Command::GoTo(target_nm, stop));
    }

    /// Sweeps the connected rig from `from_nm` toward `to_nm` for the capture
    /// range, with the TIMING values the user `typed` over the profile's;
    /// ignored while [`Self::rail_moving`].
    pub(crate) fn search(&mut self, from_nm: i64, to_nm: i64, step_nm: i64, typed: ParamValues) {
        if self.status() != RigStatus::Connected || self.rail_moving() {
            return;
        }
        let Some(axis) = self.axis_handle.clone() else {
            return;
        };
        let settings = self.sequencer_settings(typed);
        // A step the sweep refuses has no positions to count.
        let total = u64::try_from(step_nm)
            .ok()
            .filter(|&step| step > 0)
            .map_or(0, |step| frame_count(to_nm.abs_diff(from_nm), step));
        self.sweep.state = SweepState::Running;
        self.sweep.done = 0;
        self.sweep.scored = 0;
        self.sweep.total = usize::try_from(total).unwrap_or(usize::MAX);
        self.last_move = MoveReport::default();
        let control = Arc::new(RunControl::new(axis));
        self.sweep_control = Some(Arc::clone(&control));
        self.sweep_stopping = false;
        self.send(Command::Search {
            from_nm,
            to_nm,
            step_nm,
            settings,
            control,
        });
    }

    /// The TIMING values the user `typed` over the chosen profile's; with
    /// nothing typed, what an untyped field stands for.
    pub(crate) fn timing_over_profile(&self, typed: ParamValues) -> ParamValues {
        let profile = self.selected.as_ref().map(|(_, p)| p);
        profile::layer_mechanics(profile, &SEQUENCER_PARAMS, typed).expect(
            "a loaded profile and the typed TIMING values are validated against this schema",
        )
    }

    fn sequencer_settings(&self, typed: ParamValues) -> Settings {
        let values = self.timing_over_profile(typed);
        let resolved = params::resolve_in(&SEQUENCER_PARAMS, &values, None, &host::snapshot())
            .expect("layered mechanics resolve against their own schema");
        Settings::from_values(&params::resolved_values(&resolved))
    }

    /// Starts `request` on the connected rig; ignored while
    /// [`Self::rail_moving`].
    pub(crate) fn start_capture(&mut self, request: CaptureRequest) {
        if self.status() != RigStatus::Connected || self.rail_moving() {
            return;
        }
        let Some(axis) = self.axis_handle.clone() else {
            return;
        };
        let CaptureRequest {
            plan,
            targets,
            typed,
            passes,
            out_dir,
            start,
        } = request;
        // A resume of the last run stays in its stack until a position names
        // another; any other run starts its own.
        let continues = start == Start::Resume && out_dir == self.capture_out_dir;
        let settings = self.sequencer_settings(typed);
        self.capture_out_dir.clone_from(&out_dir);
        if !continues {
            self.capture_stack_dir.clone_from(&out_dir);
            self.capture_deliveries.clear();
        }
        // A resume of the last run keeps the counts until its first shot
        // reports, with what its stack has shot and the latest check.
        let last = std::mem::take(&mut self.capture);
        // Read before the worker appends to them.
        self.capture_logged = if start == Start::Resume {
            logged_stacks(&out_dir)
        } else {
            HashMap::new()
        };
        let kept = if continues {
            last
        } else {
            CaptureRun {
                shots: self.capture_logged.remove(&out_dir).unwrap_or_default(),
                ..CaptureRun::default()
            }
        };
        let total = if kept.reshoot_pass().is_some() {
            kept.total
        } else {
            targets.len()
        };
        self.capture = CaptureRun {
            state: CaptureState::Running,
            done: kept.done,
            total,
            shots: kept.shots,
            missed: kept.missed,
            report: kept.report,
            flagged: kept.flagged,
            position: kept.position,
            axis_value: kept.axis_value,
            earlier_checks: kept.earlier_checks,
            per_stack: targets.len(),
            passes,
            min_step_nm: self.axis.as_ref().and_then(|axis| axis.min_step_nm),
            ..CaptureRun::default()
        };
        self.last_move = MoveReport::default();
        let axes = std::iter::once(axis)
            .chain(self.second_axis_handle.clone())
            .collect();
        let control = Arc::new(RunControl::over(axes));
        self.capture_control = Some(Arc::clone(&control));
        self.send(Command::Capture {
            plan,
            targets,
            settings,
            passes,
            out_dir,
            start,
            control,
        });
    }

    /// The folder the running or last capture saves into.
    pub(crate) fn capture_out_dir(&self) -> &Path {
        &self.capture_out_dir
    }

    /// Takes the frames, and the stack boundaries between them, a capture
    /// delivered since the last call.
    pub(crate) fn take_capture_frames(&mut self) -> Vec<CaptureDelivery> {
        std::mem::take(&mut self.capture_deliveries)
    }

    /// Takes the drop-folder files a capture refused since the last call.
    pub(crate) fn take_capture_rejections(&mut self) -> Vec<Rejected> {
        std::mem::take(&mut self.capture_rejected)
    }

    /// Test-only: a run event as the worker would report it.
    #[cfg(test)]
    pub(crate) fn apply_run_event_for_test(&mut self, event: sequencer::Event) {
        self.apply(Event::Run(event));
    }

    /// Pauses a running capture at its next shot boundary.
    pub(crate) fn pause_capture(&self) {
        if let Some(control) = &self.capture_control {
            control.pause();
        }
    }

    /// Continues a paused capture.
    pub(crate) fn resume_capture(&self) {
        if let Some(control) = &self.capture_control {
            control.resume();
        }
    }

    /// Stops a running capture from a short-lived thread, since stopping an
    /// axis can block.
    pub(crate) fn stop_capture(&mut self) {
        if let Some(control) = &self.capture_control {
            self.capture.stopping = true;
            spawn_stop(control);
        }
    }

    /// Stops a running sweep or move from a short-lived thread, since the
    /// worker is blocked in it.
    pub(crate) fn stop_motion(&mut self) {
        if let Some(control) = &self.sweep_control {
            self.sweep_stopping = true;
            spawn_stop(control);
        } else if let Some(axis) = self.stop_handle().filter(|_| self.moving) {
            // Raised before the stop, so the move cannot start after it.
            self.move_stop.store(true, Ordering::SeqCst);
            spawn_axis_stop(&axis);
        }
    }

    /// Stops a running connection test, which then sends no return move and
    /// leaves the rig open; a test still queued commands no move.
    pub(crate) fn stop_test(&self) {
        if !self.testing() {
            return;
        }
        // Raised before the stop, so the test starts no move after it.
        self.test_stop.store(true, Ordering::SeqCst);
        if let Some(axis) = self.stop_handle() {
            spawn_axis_stop(&axis);
        }
    }

    /// Stops a running capture, sweep, move or connection test on the calling
    /// thread, closes the rig and ends the worker, waiting at most 10 s for it. A
    /// refused stop or a rig that does not close in time is logged. Does
    /// nothing without a worker.
    pub fn shutdown(&mut self) {
        // A move that has already reported its end needs no stop.
        self.poll();
        self.stop_device_search();
        let Some(worker) = &self.worker else {
            return;
        };
        // Raised before the stop, so no queued command moves the rail after it.
        worker.halt.store(true, Ordering::SeqCst);
        let deadline = Instant::now() + Duration::from_secs(10);
        // A stopped test is dropped: its failure says nothing about the rig.
        let stop_axis = self.stop_handle();
        let testing = stop_axis.is_some() && self.test.take_if(|test| test.running()).is_some();
        let run = self
            .capture_control
            .as_ref()
            .or(self.sweep_control.as_ref());
        let stopped = match (run, &stop_axis) {
            (Some(control), _) => control.stop(),
            (None, Some(axis)) if self.moving || testing => axis.stop(),
            _ => Ok(()),
        };
        // Let go before the close, so the worker is the rail's last holder.
        drop(stop_axis);
        if let Err(err) = stopped {
            tracing::warn!(%err, "the rail refused the stop at shutdown");
        }
        // Not `send`: a worker that has died must not abort the shutdown.
        let handles = self.take_handles();
        if let Some(worker) = &self.worker
            && worker.commands.send(Command::Close(handles)).is_ok()
        {
            self.pending += 1;
        }
        while let Some(worker) = &self.worker {
            let left = deadline.saturating_duration_since(Instant::now());
            let event = worker
                .events
                .lock()
                .expect("the rig event channel is only locked here")
                .recv_timeout(left);
            let event = match event {
                Ok(event) => event,
                Err(err) => {
                    tracing::warn!(
                        %err,
                        scratch = %worker.scratch.display(),
                        "the rig did not close at shutdown"
                    );
                    break;
                }
            };
            let closed = matches!(event, Event::Closed);
            self.apply(event);
            // Commands queued behind an earlier close are answered as well.
            if closed && !self.busy() {
                break;
            }
        }
        self.worker = None;
        // The halted worker opens nothing for a connect still queued.
        if self.status == Some(RigStatus::Connecting) {
            self.status = None;
        }
    }

    /// The axis a stop can reach: the connected one, or one whose close is
    /// queued behind the command that runs.
    fn stop_handle(&self) -> Option<Arc<dyn Axis>> {
        self.axis_handle
            .clone()
            .or_else(|| self.closing_axis.as_ref()?.upgrade())
    }

    /// The session's own handles to the rig, taken so the worker can let go of
    /// them with its close.
    fn take_handles(&mut self) -> Vec<Arc<dyn Axis>> {
        if let Some(axis) = &self.axis_handle {
            self.closing_axis = Some(Arc::downgrade(axis));
        }
        [self.axis_handle.take(), self.second_axis_handle.take()]
            .into_iter()
            .flatten()
            .collect()
    }

    /// Queues the worker's close of the rig, with the session's own handles.
    fn close(&mut self) {
        let handles = self.take_handles();
        self.send(Command::Close(handles));
    }

    /// Cancels every connect sent for the chosen profile and closes the rig it
    /// opened or is opening.
    fn leave_profile(&mut self) {
        std::mem::take(&mut self.connect_left).store(true, Ordering::SeqCst);
        // A test's own connect can still be opening once an earlier `Close` has
        // cleared the status.
        if matches!(
            self.status,
            Some(RigStatus::Connected | RigStatus::Connecting)
        ) || self.testing()
        {
            self.close();
        }
    }

    /// Opens the chosen profile's rig; also the Retry of a failed open. Ignored
    /// while a connection test or a capture runs: opening can move a rail.
    pub fn connect(&mut self) {
        let free = !self.testing() && !self.capturing();
        let Some((_, profile)) = self.selected.as_ref().filter(|_| free) else {
            return;
        };
        let profile = profile.clone();
        self.status = Some(RigStatus::Connecting);
        let left = Arc::clone(&self.connect_left);
        self.send(Command::Open { profile, left });
    }

    /// Closes the open rig; ignored while a capture runs.
    pub fn disconnect(&mut self) {
        if matches!(self.status, Some(RigStatus::Connected)) && !self.capturing() {
            self.close();
        }
    }

    /// Runs the connection test, opening the rig first when it is closed.
    /// `over` holds the TIMING values the user typed. While a stopped run has
    /// not ended, shows that run again and starts none; starts none while a
    /// connect is opening or a capture runs.
    pub fn start_test(&mut self, over: ParamValues) {
        if self.testing() {
            self.test_dismissed = false;
            return;
        }
        if self.status == Some(RigStatus::Connecting) || self.capturing() {
            return;
        }
        let Some((_, profile)) = &self.selected else {
            return;
        };
        let profile = profile.clone();
        let frame_timeout = frame_timeout(&profile, over);
        if !matches!(self.status, Some(RigStatus::Connected)) {
            self.status = Some(RigStatus::Connecting);
        }
        self.test = Some(TestRun::default());
        self.test_dismissed = false;
        self.test_stop = Arc::default();
        let name = self.selected_name().unwrap_or_default().to_string();
        self.send(Command::Test {
            name,
            profile,
            frame_timeout,
            stop: Arc::clone(&self.test_stop),
            left: Arc::clone(&self.connect_left),
        });
    }

    /// Closes the test modal once the test has ended.
    pub fn close_test(&mut self) {
        if self.test.as_ref().is_some_and(|t| !t.running()) {
            self.test = None;
        }
    }

    /// Stops a running test as [`Self::stop_test`] does and takes it off the
    /// screen; an ended test just closes.
    pub(crate) fn dismiss_test(&mut self) {
        self.stop_test();
        self.test_dismissed = self.testing();
        self.close_test();
    }

    /// The run the connection test modal shows: none once it is dismissed.
    pub(crate) fn shown_test(&self) -> Option<&TestRun> {
        self.test.as_ref().filter(|_| !self.test_dismissed)
    }

    /// Records the waiting driver as confirmed, then opens the rig.
    pub fn confirm_driver(&mut self) {
        let (Some((_, profile)), Some(RigStatus::DriverUnconfirmed { path, hash })) =
            (&self.selected, &self.status)
        else {
            return;
        };
        let command = Command::Confirm {
            profile: profile.clone(),
            path: path.clone(),
            hash: hash.clone(),
            left: Arc::clone(&self.connect_left),
        };
        self.status = Some(RigStatus::Connecting);
        self.send(command);
    }

    /// Leaves the waiting driver unconfirmed; it never runs.
    pub fn decline_driver(&mut self) {
        if let Some(RigStatus::DriverUnconfirmed { path, hash }) = &self.status {
            let message = OpenError::UnconfirmedDriver {
                path: path.clone(),
                hash: hash.clone(),
            }
            .to_string();
            self.status = Some(RigStatus::Failed {
                cause: FailureCause::DriverNotConfirmed,
                message,
            });
        }
    }

    /// Takes every event the worker sent and the device search's answer;
    /// true when anything changed. The editor can be open with no rig, so the
    /// search's answer is taken before the worker is looked for. Events can
    /// lift the device lock, so an Auto field left unlisted is listed after
    /// them.
    pub fn poll(&mut self) -> bool {
        let answered = self.take_device_answer();
        let Some(worker) = &self.worker else {
            return answered;
        };
        let events: Vec<Event> = worker
            .events
            .lock()
            .expect("the rig event channel is only locked here")
            .try_iter()
            .collect();
        let changed = !events.is_empty();
        for event in events {
            self.apply(event);
        }
        if changed {
            self.list_automatic();
        }
        changed || answered
    }

    /// Closes the rig after a failure that leaves no device to keep open;
    /// true if `err` is one.
    fn close_lost_device(&mut self, err: &CaptureError) -> bool {
        let outcome = Outcome::from_error(err.kind);
        let lost = matches!(
            outcome,
            Outcome::DeviceNotFound | Outcome::DeviceNotResponding
        );
        if lost {
            self.status = Some(RigStatus::Failed {
                cause: FailureCause::Outcome(outcome),
                message: err.to_string(),
            });
            self.close();
        }
        lost
    }

    fn apply(&mut self, event: Event) {
        match event {
            Event::Opened {
                caps,
                axis,
                position_nm,
                frame_source,
                second_axis,
                second_axis_handle,
                left,
                test,
            } => {
                // A test's own connect is counted off by its `Tested`.
                if !test {
                    self.pending = self.pending.saturating_sub(1);
                }
                // The `Close` queued behind takes down a left profile's rig.
                if left.load(Ordering::SeqCst) {
                    return;
                }
                self.sweep = Sweep::default();
                self.frame_source = frame_source;
                self.second_axis = second_axis.map(|caps| *caps);
                self.axis = Some(caps);
                self.axis_handle = Some(axis);
                self.second_axis_handle = second_axis_handle;
                self.position_nm = position_nm;
                self.status = Some(RigStatus::Connected);
            }
            Event::OpenFailed {
                failure,
                left,
                test,
            } => {
                self.pending = self.pending.saturating_sub(1);
                // A left profile's failure says nothing about the chosen one.
                let left = left.load(Ordering::SeqCst);
                if !left {
                    self.status = Some(match (&failure.driver, failure.outcome) {
                        (Some((path, hash)), _) => RigStatus::DriverUnconfirmed {
                            path: path.clone(),
                            hash: hash.clone(),
                        },
                        (None, outcome) => RigStatus::Failed {
                            cause: outcome
                                .map_or(FailureCause::CouldNotConnect, FailureCause::Outcome),
                            message: failure.message.clone(),
                        },
                    });
                }
                if let Some(run) = self.test.as_mut().filter(|t| test && t.running()) {
                    match failure.outcome {
                        Some(outcome) if failure.driver.is_none() => {
                            run.steps.push(Step {
                                name: "connect",
                                status: StepStatus::Failed {
                                    outcome,
                                    detail: failure.message,
                                },
                            });
                            run.outcome = Some(outcome);
                        }
                        _ => {
                            // A refused setting leaves the rig as it was: not connected.
                            if failure.driver.is_none() && !left {
                                self.status = None;
                            }
                            run.refusal = Some(failure.message);
                        }
                    }
                }
                // The driver confirmation replaces the test modal.
                if failure.driver.is_some() && !left && !self.testing() {
                    self.test = None;
                }
            }
            Event::Step(step) => {
                if let Some(test) = self.test.as_mut() {
                    test.steps.push(step);
                }
            }
            Event::OffsetStored {
                name,
                offset,
                error,
            } => {
                if let Some(err) = error {
                    if let Some(test) = self.test.as_mut() {
                        test.time_not_saved = Some(err);
                    }
                } else if let Some((chosen, profile)) = self.selected.as_mut()
                    && *chosen == name
                    && let Some(frames) = profile.frames.as_mut()
                {
                    frames
                        .settings
                        .insert("clock_offset_s".into(), toml::Value::Float(offset));
                }
            }
            Event::Tested {
                outcome,
                position_nm,
            } => {
                self.pending = self.pending.saturating_sub(1);
                self.position_nm = position_nm;
                let Some(test) = self.test.as_mut() else {
                    return;
                };
                test.outcome = Some(outcome);
                // A device that is gone or stopped answering leaves no rig to keep
                // open.
                if matches!(
                    outcome,
                    Outcome::DeviceNotFound | Outcome::DeviceNotResponding
                ) {
                    let message = test
                        .steps
                        .iter()
                        .find_map(|step| match &step.status {
                            StepStatus::Failed { detail, .. } => Some(detail.clone()),
                            _ => None,
                        })
                        .unwrap_or_default();
                    self.status = Some(RigStatus::Failed {
                        cause: FailureCause::Outcome(outcome),
                        message,
                    });
                    self.close();
                }
            }
            Event::Moved {
                position_nm,
                raised_to_nm,
                error,
            } => {
                self.pending = self.pending.saturating_sub(1);
                self.moving = false;
                self.position_nm = position_nm;
                // A stop the user asked for is no failure.
                let error = error.filter(
                    |err| !matches!(err, JogError::Axis(e) if e.kind == ErrorKind::Stopped),
                );
                if let Some(JogError::Axis(err)) = &error
                    && self.close_lost_device(err)
                {
                    return;
                }
                self.last_move = MoveReport {
                    raised_to_nm,
                    error,
                };
            }
            Event::Swept {
                done,
                total,
                position_nm,
            } => {
                self.sweep.done = done;
                self.sweep.total = total;
                self.position_nm = Some(position_nm);
            }
            Event::SweepScored { done } => self.sweep.scored = done,
            Event::Searched {
                result,
                position_nm,
            } => {
                self.pending = self.pending.saturating_sub(1);
                self.sweep_control = None;
                self.position_nm = position_nm;
                self.sweep.state = match result {
                    Ok(report) => {
                        self.sweep.report = Some(report);
                        SweepState::Reported
                    }
                    Err(SearchError::Sweep(SequenceError::Stopped { .. })) => SweepState::Idle,
                    Err(SearchError::NoFrameSource) => {
                        SweepState::Failed(Text::new(TextKey::FindNeedsFrames))
                    }
                    Err(err) => {
                        if let SearchError::Sweep(SequenceError::Device { source, .. }) = &err {
                            self.close_lost_device(source);
                        }
                        SweepState::Failed(Text::plain(err.to_string()))
                    }
                };
            }
            Event::Run(event) => match event {
                sequencer::Event::Paused => self.capture.state = CaptureState::Paused,
                sequencer::Event::Resumed => self.capture.state = CaptureState::Running,
                sequencer::Event::Shot {
                    done,
                    total,
                    record,
                    missed,
                } => {
                    self.capture.done = done;
                    self.capture.total = total;
                    self.capture.scoring = None;
                    self.position_nm = Some(record.reported_nm);
                    if let Some(name) = &record.frame {
                        let path = self.capture_stack_dir.join(name);
                        self.capture_deliveries.push(CaptureDelivery::Frame(path));
                    }
                    if let Some(detail) = missed {
                        self.capture.missed.insert(self.capture.shots.len(), detail);
                    }
                    self.capture.shots.push(record);
                }
                sequencer::Event::Position {
                    index,
                    count,
                    value,
                    unit,
                } => {
                    let count = u32::try_from(count).expect("a plan counts its positions in a u32");
                    let name = second_axis::folder_name(index, count, value, &unit);
                    let folder = self.capture_out_dir.join(name);
                    self.capture.scoring = None;
                    let left = self.capture.position.replace((index, count as usize));
                    self.capture.axis_value = (value, unit);
                    if folder != self.capture_stack_dir {
                        self.capture.done = 0;
                        self.capture.total = self.capture.per_stack;
                        self.capture.shots =
                            self.capture_logged.remove(&folder).unwrap_or_default();
                        self.capture.missed.clear();
                        let report = self.capture.report.take();
                        let flagged = std::mem::take(&mut self.capture.flagged);
                        if let Some((left, _)) = left {
                            let check = report.map(|report| (left, (report, flagged)));
                            self.capture.earlier_checks.extend(check);
                        }
                        self.capture_stack_dir = folder;
                        self.capture_deliveries.push(CaptureDelivery::NewStack);
                    }
                }
                sequencer::Event::Scored { done, total } => {
                    self.capture.scoring = Some((done, total));
                }
                sequencer::Event::Gaps(report) => {
                    self.capture.scoring = None;
                    if !report.targets_nm.is_empty() {
                        self.capture.done = 0;
                        self.capture.total = report.targets_nm.len();
                    }
                    self.capture.flagged |= !report.gaps.is_empty();
                    self.capture.report = Some(report);
                }
                sequencer::Event::Rejected(rejected) => self.capture_rejected.push(rejected),
            },
            Event::RunEnded {
                result,
                position_nm,
            } => {
                self.pending = self.pending.saturating_sub(1);
                self.capture_control = None;
                self.position_nm = position_nm;
                self.capture.stopping = false;
                let err = match result {
                    Ok(stacks) => {
                        self.capture.stacks = stacks
                            .into_iter()
                            .map(|s| (s.index, s.second_axis, s.outcome))
                            .collect();
                        None
                    }
                    Err(err) => Some(err),
                };
                let device = match &err {
                    Some(SecondAxisError::Run(ReshootError::Sequence(SequenceError::Device {
                        source,
                        ..
                    }))) => Some(source),
                    _ => None,
                };
                self.capture.state = match &err {
                    None => CaptureState::Finished,
                    Some(SecondAxisError::Run(ReshootError::Sequence(
                        SequenceError::Stopped { .. },
                    ))) => CaptureState::Stopped,
                    Some(
                        SecondAxisError::Refused(_)
                        | SecondAxisError::Run(ReshootError::Sequence(
                            SequenceError::Invalid(_)
                            | SequenceError::LogExists(_)
                            | SequenceError::NoLog(_)
                            | SequenceError::LogMismatch(_),
                        )),
                    ) => CaptureState::Refused,
                    Some(SecondAxisError::Run(_)) => CaptureState::Failed,
                };
                self.capture.message = err.as_ref().map(|err| match err {
                    SecondAxisError::Run(ReshootError::Sequence(err)) => match err {
                        SequenceError::LogExists(_) => Text::new(TextKey::ResumeFolderHoldsRun),
                        SequenceError::NoLog(_) => Text::new(TextKey::ResumeNothing),
                        SequenceError::LogMismatch(_) => Text::new(TextKey::ResumePlanDiffers),
                        err => Text::plain(err.to_string()),
                    },
                    err => Text::plain(err.to_string()),
                });
                if let Some(source) = device {
                    self.close_lost_device(source);
                }
            }
            Event::Closed => {
                self.pending = self.pending.saturating_sub(1);
                self.axis = None;
                self.axis_handle = None;
                self.second_axis_handle = None;
                self.closing_axis = None;
                self.position_nm = None;
                self.moving = false;
                self.frame_source = false;
                self.second_axis = None;
                if matches!(self.status, Some(RigStatus::Connected)) {
                    self.status = None;
                }
                // A sweep's result belongs to the connection it ran on. A
                // failed rig keeps the sweep's error, which may be why it closed.
                if matches!(self.status, Some(RigStatus::Failed { .. }))
                    && matches!(self.sweep.state, SweepState::Failed(_))
                {
                    self.sweep.report = None;
                } else {
                    self.sweep = Sweep::default();
                }
            }
        }
        if self.test_dismissed && !self.testing() {
            self.test = None;
            self.test_dismissed = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::texts::english;

    #[cfg(feature = "capture-folder")]
    #[test]
    fn trigger_column_offers_no_frames_only_kind() {
        let ids = |column| -> Vec<String> {
            RigEditor::kind_choices(column)
                .into_iter()
                .map(|(id, _)| id)
                .collect()
        };
        assert!(!ids(Column::Trigger).contains(&"folder".to_string()));
        let frames = RigEditor::kind_choices(Column::Frames);
        assert!(
            frames.contains(&("folder".to_string(), Text::new(TextKey::RigKindFolder))),
            "{frames:?}"
        );
        assert!(ids(Column::Trigger).len() < ids(Column::Frames).len());
    }

    fn passed(name: &'static str) -> Step {
        Step {
            name,
            status: StepStatus::Passed(format!("{name} done")),
        }
    }

    fn failed(name: &'static str, outcome: Outcome) -> Step {
        Step {
            name,
            status: StepStatus::Failed {
                outcome,
                detail: format!("{name} broke"),
            },
        }
    }

    fn states(run: &TestRun) -> Vec<(&'static str, String)> {
        run.rows()
            .into_iter()
            .map(|row| (row.state, english(&row.name)))
            .collect()
    }

    fn expect(rows: &[(&'static str, &str)]) -> Vec<(&'static str, String)> {
        rows.iter().map(|(s, n)| (*s, n.to_string())).collect()
    }

    #[test]
    fn a_running_test_lists_every_step_with_the_first_unreported_one_running() {
        let run = TestRun {
            steps: vec![passed("capabilities"), passed("move")],
            ..TestRun::default()
        };
        assert!(run.running());
        assert_eq!(run.outcome_tone(), "");
        assert_eq!(
            states(&run),
            expect(&[
                ("passed", "Rail info"),
                ("passed", "Move"),
                ("running", "Position check"),
                ("pending", "Trigger"),
                ("pending", "Frame"),
                ("pending", "Return"),
            ])
        );
        assert_eq!(run.rows()[1].detail, Text::plain(""));
    }

    #[test]
    fn a_failed_test_shows_what_ran_and_leaves_the_rest_pending() {
        let run = TestRun {
            steps: vec![
                passed("capabilities"),
                failed("move", Outcome::AxisDidNotMove),
                passed("return"),
            ],
            outcome: Some(Outcome::AxisDidNotMove),
            ..TestRun::default()
        };
        assert!(!run.running());
        assert_eq!(run.outcome_tone(), "failure");
        assert_eq!(
            states(&run),
            expect(&[
                ("passed", "Rail info"),
                ("failed", "Move"),
                ("pending", "Position check"),
                ("pending", "Trigger"),
                ("pending", "Frame"),
                ("passed", "Return"),
            ])
        );
        assert_eq!(run.rows()[1].detail, Text::plain("move broke"));
    }

    #[test]
    fn a_failed_connect_leads_the_rows() {
        let run = TestRun {
            steps: vec![failed("connect", Outcome::DeviceNotFound)],
            outcome: Some(Outcome::DeviceNotFound),
            ..TestRun::default()
        };
        let rows = states(&run);
        assert_eq!(rows[0], ("failed", "Connect".to_string()));
        assert_eq!(run.rows()[0].name, Text::new(TextKey::StepConnect));
        assert_eq!(rows.len(), 1 + setup::STEP_NAMES.len());
        assert!(rows[1..].iter().all(|(state, _)| *state == "pending"));
    }

    fn unchecked(name: &'static str, why: &str) -> Step {
        Step {
            name,
            status: StepStatus::NotChecked(why.to_string()),
        }
    }

    // tier: synthetic; layer: GUI controller
    #[test]
    fn a_row_words_its_detail_and_hands_backend_words_as_values() {
        let missed = |name, detail: &str| Step {
            name,
            status: StepStatus::Failed {
                outcome: Outcome::AxisDidNotMove,
                detail: detail.to_string(),
            },
        };
        let run = TestRun {
            steps: vec![
                passed("capabilities"),
                missed(
                    "read-back",
                    "the axis is at 500000 nm, commanded -1000000 nm",
                ),
                unchecked("fire", "set trigger_output"),
                unchecked("frame", "no frame source"),
                missed("return", "no position"),
            ],
            outcome: Some(Outcome::AxisDidNotMove),
            ..TestRun::default()
        };
        let details: Vec<(&str, Text)> = run
            .rows()
            .into_iter()
            .map(|row| (row.state, row.detail))
            .collect();
        assert_eq!(
            details,
            [
                ("passed", Text::plain("")),
                ("pending", Text::plain("")),
                (
                    "failed",
                    Text::new(TextKey::RailMissed)
                        .value("0.5")
                        .value("\u{2212}1")
                ),
                (
                    "not-checked",
                    Text::new(TextKey::StepSkipped).value("set trigger_output")
                ),
                ("not-checked", Text::new(TextKey::StepSkippedNoFrames)),
                ("failed", Text::plain("no position")),
            ]
        );
    }

    // tier: synthetic; layer: GUI controller
    #[test]
    fn the_frame_row_words_an_unsaved_camera_time_beside_the_arrival() {
        let mut s = RigSession::new(None);
        s.test = Some(TestRun::default());
        let frame = |s: &RigSession| {
            let rows = s.test().expect("a test is kept").rows();
            rows[4].detail.clone()
        };
        s.apply(Event::Step(passed("frame")));
        assert_eq!(frame(&s), Text::new(TextKey::FrameArrived));
        s.apply(Event::OffsetStored {
            name: "sim".to_string(),
            offset: 1.5,
            error: Some("disk full".to_string()),
        });
        assert_eq!(
            frame(&s),
            Text::new(TextKey::FrameArrivedTimeNotSaved).value("disk full")
        );
    }

    // tier: synthetic; layer: GUI controller
    #[test]
    fn the_verdict_reads_as_the_capture_headline_with_the_step_named() {
        crate::window_language::init_test_window();
        let app = crate::AppWindow::new().expect("the testing backend creates a window");
        let titles = [
            ("connect", "Connect"),
            ("capabilities", "Rail info"),
            ("move", "Move"),
            ("read-back", "Position check"),
            ("fire", "Trigger"),
            ("frame", "Frame"),
            ("return", "Return"),
            ("calibrate", "calibrate"),
        ];
        let ids: Vec<&str> = titles.iter().map(|(id, _)| *id).collect();
        assert_eq!(ids[1..7], setup::STEP_NAMES);

        let mut cases: Vec<(Vec<Step>, &str, &str)> = vec![
            (vec![], "", ""),
            (vec![unchecked("frame", "no frame source")], "", ""),
            (vec![unchecked("fire", "set trigger_output")], "", ""),
        ];
        cases.extend(
            titles.map(|(id, title)| (vec![failed(id, Outcome::AxisDidNotMove)], id, title)),
        );
        for outcome in Outcome::ALL {
            for (steps, id, title) in &cases {
                let headline = setup::verdict(steps, outcome).headline;
                let expected = match headline.strip_suffix(&format!("at {id}")) {
                    Some(head) => format!("{head}at {title}"),
                    None => headline,
                };
                let run = TestRun {
                    steps: steps.clone(),
                    outcome: Some(outcome),
                    ..TestRun::default()
                };
                assert_eq!(
                    crate::texts::render(&app, &run.verdict()),
                    expected,
                    "{outcome} {steps:?}"
                );
            }
        }
    }

    // tier: synthetic; layer: GUI controller
    #[test]
    fn the_verdict_is_empty_while_the_test_runs_and_keyed_once_it_ends() {
        let ended = |steps, outcome| {
            let run = TestRun {
                steps,
                outcome: Some(outcome),
                ..TestRun::default()
            };
            (run.verdict(), run.outcome_tone())
        };
        assert_eq!(
            ended(vec![unchecked("frame", "no frame source")], Outcome::Ok),
            (Text::new(TextKey::TestPassedFrameUnchecked), "success")
        );
        assert_eq!(
            ended(
                vec![unchecked("fire", "set trigger_output")],
                Outcome::CapabilityMissing
            ),
            (Text::new(TextKey::TestTriggerCannotFire), "warning")
        );
        assert_eq!(
            ended(vec![], Outcome::Stopped),
            (Text::new(TextKey::TestStopped), "warning")
        );
        assert_eq!(TestRun::default().verdict(), Text::plain(""));
    }

    // tier: synthetic; layer: GUI controller
    #[test]
    fn view_header_words_every_failure_cause() {
        let title = |outcome| match outcome {
            Outcome::Ok => "Could not connect",
            Outcome::BackendNotAvailable => "Not in this version",
            Outcome::DeviceNotFound => "Device not found",
            Outcome::DeviceNotResponding => "Device not responding",
            Outcome::AxisDidNotMove => "Rail did not move",
            Outcome::TriggerFailed => "Trigger failed",
            Outcome::NoFrameArrived => "No frame arrived",
            Outcome::CapabilityMissing => "Not supported by this rig",
            Outcome::DriverProtocolError => "Driver error",
            Outcome::Stopped => "Stopped",
        };
        let causes = Outcome::ALL
            .map(|outcome| (FailureCause::Outcome(outcome), title(outcome)))
            .into_iter()
            .chain([
                (FailureCause::CouldNotConnect, "Could not connect"),
                (FailureCause::DriverNotConfirmed, "Driver not confirmed"),
            ]);
        for (cause, words) in causes {
            let view = chosen_in(RigStatus::Failed {
                cause,
                message: "no device".to_string(),
            })
            .view();
            assert_eq!(english(&view.status), words, "{cause:?}");
            assert_eq!(english(&view.error_title), words, "{cause:?}");
            assert_eq!(english(&view.action), "Connect", "{cause:?}");
            assert_eq!(view.error_message, "no device");
        }
    }

    // tier: synthetic; layer: GUI controller
    #[test]
    fn view_header_words_each_status() {
        let shown = |view: RigHeaderView| {
            [view.name, view.status, view.action, view.error_title].map(|text| english(&text))
        };
        assert_eq!(
            shown(RigSession::default().view()),
            ["No rig", "", "Connect", ""]
        );
        let cases = [
            (
                RigStatus::NotConnected,
                ["p", "Not connected", "Connect", ""],
            ),
            (driver_status(), ["p", "Not connected", "Connect", ""]),
            (
                RigStatus::Connecting,
                ["p", "Connecting\u{2026}", "Connect", ""],
            ),
            (
                RigStatus::Connected,
                ["p", "Connected \u{b7} nonesuch", "Disconnect", ""],
            ),
        ];
        for (status, want) in cases {
            assert_eq!(shown(chosen_in(status.clone()).view()), want, "{status:?}");
        }
    }

    // tier: synthetic; layer: GUI controller
    #[test]
    fn view_header_names_the_connected_backend_as_the_editor_does() {
        for (backend, want) in [
            ("process", "Connected \u{b7} External driver"),
            ("wemacro", "Connected \u{b7} WeMacro"),
        ] {
            let mut session = chosen_in(RigStatus::Connected);
            session.selected.as_mut().unwrap().1.backend = backend.to_string();
            assert_eq!(english(&session.view().status), want, "{backend}");
        }
    }

    /// A session with a profile chosen, in `status`.
    fn chosen_in(status: RigStatus) -> RigSession {
        let mut session = RigSession::default();
        session.selected = Some((
            "p".to_string(),
            Profile {
                backend: "nonesuch".to_string(),
                backend_settings: toml::Table::new(),
                trigger: None,
                frames: None,
                mechanics: Default::default(),
            },
        ));
        session.status = Some(status);
        session
    }

    #[test]
    fn scoring_events_drive_the_run_and_the_sweep() {
        let shot = || {
            Event::Run(sequencer::Event::Shot {
                done: 1,
                total: 2,
                record: ShotRecord {
                    index: 0,
                    pass: 0,
                    target_nm: 0,
                    reported_nm: 0,
                    provenance: capture_log::PositionProvenance::Counted,
                    unix_ms: 0,
                    frame: None,
                    second_axis: None,
                },
                missed: None,
            })
        };
        let scored = |done| Event::Run(sequencer::Event::Scored { done, total: 5 });
        let mut s = RigSession::default();
        s.apply(scored(2));
        assert_eq!(s.capture.scoring, Some((2, 5)));
        s.apply(shot());
        assert_eq!(s.capture.scoring, None);
        s.apply(scored(3));
        s.apply(Event::Run(sequencer::Event::Gaps(PassReport {
            pass: 1,
            gaps: Vec::new(),
            targets_nm: Vec::new(),
            too_narrow: Vec::new(),
            missing_nm: Vec::new(),
        })));
        assert_eq!(s.capture.scoring, None);

        s.apply(Event::SweepScored { done: 4 });
        assert_eq!(s.sweep.scored, 4);
    }

    #[test]
    fn live_stack_marks_shots_without_a_frame() {
        let shot = |at: i64, frame: Option<&str>, missed: Option<&str>| {
            Event::Run(sequencer::Event::Shot {
                done: 1,
                total: 2,
                record: ShotRecord {
                    index: 0,
                    pass: 0,
                    target_nm: at,
                    reported_nm: at,
                    provenance: capture_log::PositionProvenance::Counted,
                    unix_ms: 0,
                    frame: frame.map(str::to_string),
                    second_axis: None,
                },
                missed: missed.map(str::to_string),
            })
        };
        let mut s = RigSession::default();
        s.apply(shot(0, Some("a.tif"), None));
        s.apply(shot(2_000_000, None, Some("no frame within 1s")));
        // A rig without a frame source logs no frame and misses none.
        s.apply(shot(3_000_000, None, None));
        let list = crate::live_stack::frame_list(&s.capture, |_| None);
        let words = |text: &Option<Text>| text.as_ref().map(english).unwrap_or_default();
        let rows: Vec<(String, String)> = list
            .rows
            .iter()
            .map(|row| (english(&row.name), words(&row.warning)))
            .collect();
        assert_eq!(
            rows,
            [
                ("a.tif", ""),
                ("shot 2", "No frame arrived: no frame within 1s"),
                ("shot 3", ""),
            ]
            .map(|(name, warning)| (name.to_string(), warning.to_string()))
        );

        let pass = PassReport {
            pass: 1,
            gaps: Vec::new(),
            targets_nm: vec![2_000_000],
            too_narrow: Vec::new(),
            missing_nm: vec![2_000_000],
        };
        s.capture.state = CaptureState::Finished;
        s.capture.passes = 1;
        let coverage = reshoot::Coverage {
            passes: vec![pass],
            remaining: Vec::new(),
            missing_nm: vec![2_000_000],
        };
        let outcome = reshoot::Outcome {
            summary: sequencer::Summary {
                taken: 3,
                total: 3,
                log: PathBuf::from("capture-log.ndjson"),
            },
            coverage: Some(coverage),
        };
        s.capture.stacks = vec![(0, None, outcome)];
        let card = crate::live_stack::run_card(&s.capture, false).expect("a card");
        assert_eq!(
            (card.icon, words(&card.title).as_str()),
            (
                "flag",
                "1 position still without a frame after 1 re-shoot pass"
            )
        );
        assert_eq!(
            card.closing.iter().map(english).collect::<Vec<_>>(),
            [
                "3 shots done",
                "Re-shoot pass 1: 1 shot without a frame, re-shot at 2 mm",
                "Still without a frame: 2 mm",
            ]
        );
    }

    fn failed_status() -> RigStatus {
        RigStatus::Failed {
            cause: FailureCause::Outcome(Outcome::DeviceNotFound),
            message: "no device".to_string(),
        }
    }

    fn driver_status() -> RigStatus {
        RigStatus::DriverUnconfirmed {
            path: PathBuf::from("driver"),
            hash: "hash".to_string(),
        }
    }

    #[test]
    fn view_header_button_reads_connect_or_disconnect_and_greys_while_busy() {
        let none = RigSession::default().view();
        assert_eq!(
            (none.action.key, none.action_enabled),
            (TextKey::RigConnect, false)
        );
        let cases = [
            (RigStatus::NotConnected, TextKey::RigConnect, true),
            (driver_status(), TextKey::RigConnect, true),
            (failed_status(), TextKey::RigConnect, true),
            (RigStatus::Connecting, TextKey::RigConnect, false),
            (RigStatus::Connected, TextKey::RigDisconnect, true),
        ];
        for (status, label, enabled) in cases {
            let view = chosen_in(status.clone()).view();
            assert_eq!(
                (view.action.key, view.action_enabled),
                (label, enabled),
                "{status:?}"
            );
        }
    }

    #[test]
    fn view_header_button_is_greyed_while_a_test_or_a_capture_runs() {
        for status in [
            RigStatus::NotConnected,
            failed_status(),
            RigStatus::Connected,
        ] {
            let mut testing = chosen_in(status.clone());
            testing.test = Some(TestRun::default());
            let mut capturing = chosen_in(status.clone());
            capturing.capture_control = Some(Arc::new(RunControl::over(Vec::new())));
            for session in [testing, capturing] {
                let view = session.view();
                assert!(!view.action_enabled, "{status:?}");
                assert_eq!(
                    view.action.key == TextKey::RigDisconnect,
                    status == RigStatus::Connected
                );
            }
        }
    }
}

#[cfg(test)]
mod editor_tests {
    use focusforge_capture::profile::Part;
    use focusforge_capture_backends::{check_part, compiled_backends};
    use focusforge_core::params::ParamValue;
    use tempfile::TempDir;

    use super::*;
    use crate::texts::english;

    /// A keyed text as the English window words it.
    fn worded(text: Option<Text>) -> Option<String> {
        text.map(|text| english(&text))
    }

    /// A device line with its words in English.
    fn line(note: Option<(Text, bool)>) -> Option<(String, bool)> {
        note.map(|(note, failed)| (english(&note), failed))
    }

    // tier: synthetic; layer: GUI controller
    #[test]
    fn editor_device_lines_word_each_backend_reason_and_search_error() {
        let several = "several controllers found (a, b); set the port";
        for (key, words) in [
            (
                short_reason("port", several),
                "Several rails found. Turn Auto off to pick one.",
            ),
            (
                short_reason("port", "the search was stopped"),
                "Search stopped.",
            ),
            (
                short_reason("device", "none"),
                "No rail found. Switch it on.",
            ),
            (short_reason("port", "none"), "No rail found. Plug it in."),
            (
                short_error("no Bluetooth adapter"),
                "No Bluetooth on this computer.",
            ),
            (short_error("boom"), "Search failed."),
        ] {
            assert_eq!(english(&Text::new(key)), words);
        }
    }

    // tier: synthetic; layer: GUI controller
    #[test]
    fn editor_device_choice_rows_mark_the_automatic_device() {
        let device = |detail: &str, automatic| FoundDevice {
            value: "a".to_string(),
            detail: detail.to_string(),
            automatic,
        };
        let choice = DeviceChoice {
            column: Column::Rail,
            id: "port".to_string(),
            devices: vec![
                device("FT232R", false),
                device("", true),
                device("FT232R", true),
            ],
            selected: "a".to_string(),
        };
        let notes: Vec<String> = choice.rows().iter().map(|row| english(&row.2)).collect();
        assert_eq!(notes, ["FT232R", "automatic", "FT232R \u{b7} automatic"]);
    }

    // tier: synthetic; layer: GUI controller
    #[test]
    fn a_refused_run_or_search_says_why_in_the_window_s_words() {
        let path = PathBuf::from("/p/capture.toml");
        let stopped = || SequenceError::Stopped { done: 0, total: 3 };
        for (error, words) in [
            (
                SequenceError::LogExists(path.clone()),
                "This folder holds an earlier run. Resume it or pick another folder.".to_string(),
            ),
            (
                SequenceError::NoLog(path.clone()),
                "Nothing to resume here.".to_string(),
            ),
            (
                SequenceError::LogMismatch(path.clone()),
                "This run was planned differently and cannot be resumed.".to_string(),
            ),
            (stopped(), stopped().to_string()),
        ] {
            let mut s = RigSession::default();
            s.apply(Event::RunEnded {
                result: Err(SecondAxisError::Run(ReshootError::Sequence(error))),
                position_nm: None,
            });
            assert_eq!(worded(s.capture.message.clone()), Some(words));
        }

        let mut s = RigSession::default();
        s.apply(Event::Searched {
            result: Err(SearchError::NoFrameSource),
            position_nm: None,
        });
        assert_eq!(
            s.sweep.state,
            SweepState::Failed(Text::new(TextKey::FindNeedsFrames))
        );
    }

    // tier: synthetic; layer: GUI controller
    #[test]
    fn a_session_without_a_profile_folder_says_so() {
        let mut s = RigSession::new(None);
        let refused = Err("No folder for profiles on this computer".to_string());
        assert_eq!(s.select("p").map_err(|why| english(&why)), refused);
        assert_eq!(
            s.open_editor(Some("p")).map_err(|why| english(&why)),
            refused
        );
    }

    /// A profile no test ever opens: no build has its backend.
    fn unopened(mechanics: &[(&str, f64)], trigger: Option<&str>) -> Profile {
        Profile {
            backend: "nonesuch".to_string(),
            backend_settings: toml::Table::new(),
            trigger: trigger.map(|backend| Part {
                backend: backend.to_string(),
                settings: toml::Table::new(),
            }),
            frames: None,
            mechanics: mechanics
                .iter()
                .map(|(key, value)| (key.to_string(), ParamValue::Float(*value)))
                .collect(),
        }
    }

    fn dir(config: &TempDir) -> PathBuf {
        rig::profile_dir(Some(config.path())).expect("a configuration folder is given")
    }

    /// A session over a fresh configuration folder holding `profiles`.
    fn session(profiles: &[(&str, Profile)]) -> (TempDir, RigSession) {
        let config = tempfile::tempdir().expect("temporary folder");
        for (name, profile) in profiles {
            profile::save(&dir(&config), name, profile).expect("the profile saves");
        }
        let session = RigSession::new(Some(config.path().to_path_buf()));
        (config, session)
    }

    fn file(config: &TempDir, name: &str) -> Vec<u8> {
        std::fs::read(profile::path(&dir(config), name).unwrap()).expect("the profile file exists")
    }

    fn editor(session: &mut RigSession) -> &mut RigEditor {
        session.editor_mut().expect("the editor is open")
    }

    /// A new profile's editor, no session around it.
    fn fresh() -> RigEditor {
        let blank = Profile {
            backend: String::new(),
            backend_settings: toml::Table::new(),
            trigger: None,
            frames: None,
            mechanics: ParamValues::new(),
        };
        RigEditor::open(None, blank, Vec::new())
    }

    /// An editor over `profile` stored as `p`.
    fn opened(profile: Profile) -> RigEditor {
        RigEditor::open(Some("p".to_string()), profile, vec!["p".to_string()])
    }

    fn ids(editor: &RigEditor, column: Column) -> Vec<String> {
        editor
            .fields(column)
            .iter()
            .map(|field| field.id().to_string())
            .collect()
    }

    fn field<'a>(editor: &'a RigEditor, column: Column, id: &str) -> &'a ParamField {
        editor
            .fields(column)
            .into_iter()
            .find(|field| field.id() == id)
            .unwrap_or_else(|| panic!("{id} is a field of {column:?}"))
    }

    /// A folder standing for the simulator's source frames.
    #[cfg(feature = "capture-simulator")]
    fn frames_folder() -> (TempDir, String) {
        let folder = tempfile::tempdir().expect("temporary folder");
        let path = folder.path().display().to_string();
        (folder, path)
    }

    #[test]
    fn editor_motion_value_out_of_bounds_shows_its_violation_and_greys_save() {
        let (_config, mut s) = session(&[("p", unopened(&[], None))]);
        s.open_editor(Some("p")).expect("p loads");
        assert!(editor(&mut s).can_save());
        editor(&mut s).edit_field(Column::Rail, "jog_step_um", "0.5");
        let jog = field(editor(&mut s), Column::Rail, "jog_step_um").clone();
        assert_eq!(jog.label.as_str(), "Coarse step");
        assert_eq!(
            worded(jog.error).as_deref(),
            Some("value 0.5 is outside the allowed range [1, 10000]")
        );
        assert!(!editor(&mut s).can_save());
        assert!(!s.save_editor(), "a refused value is never saved");
        editor(&mut s).edit_field(Column::Rail, "jog_step_um", "abc");
        assert_eq!(
            worded(
                field(editor(&mut s), Column::Rail, "jog_step_um")
                    .error
                    .clone()
            )
            .as_deref(),
            Some("Not a number")
        );
        editor(&mut s).edit_field(Column::Rail, "jog_step_um", "2,5");
        assert_eq!(
            field(editor(&mut s), Column::Rail, "jog_step_um").error,
            None
        );
        assert!(editor(&mut s).can_save());
    }

    #[test]
    fn editor_save_merges_motion_into_the_other_mechanics_keys() {
        let stored = unopened(&[("frame_timeout_s", 12.0), ("jog_step_um", 50.0)], None);
        let (config, mut s) = session(&[("p", stored)]);
        s.select("p").expect("p loads");
        s.open_editor(Some("p")).expect("p loads");
        assert_eq!(
            field(editor(&mut s), Column::Rail, "jog_step_um").text,
            "50"
        );
        editor(&mut s).edit_field(Column::Rail, "jog_step_um", "75");
        editor(&mut s).edit_field(Column::Rail, "prerun_mm", "1,5");
        assert!(s.save_editor());
        assert!(s.editor().is_none(), "Save closes the editor");
        let loaded = profile::load(&dir(&config), "p").expect("p loads");
        let expected = unopened(
            &[
                ("frame_timeout_s", 12.0),
                ("jog_step_um", 75.0),
                ("prerun_mm", 1.5),
            ],
            None,
        );
        assert_eq!(
            loaded, expected,
            "fine_jog_step_um was not edited and stays absent"
        );
        assert_eq!(s.selected, Some(("p".to_string(), expected)));
    }

    #[test]
    fn editor_cancel_leaves_the_file_unchanged() {
        let (config, mut s) = session(&[("p", unopened(&[("jog_step_um", 50.0)], None))]);
        let before = file(&config, "p");
        s.open_editor(Some("p")).expect("p loads");
        editor(&mut s).edit_field(Column::Rail, "jog_step_um", "75");
        s.cancel_editor();
        assert!(s.editor().is_none());
        assert_eq!(file(&config, "p"), before);
    }

    #[cfg(feature = "capture-simulator")]
    #[test]
    fn editor_columns_stay_grey_until_the_column_before_has_its_values() {
        let (_folder, path) = frames_folder();
        let mut e = fresh();
        assert!(e.column_enabled(Column::Rail));
        assert!(!e.column_enabled(Column::Trigger), "no rail kind yet");
        assert_eq!(worded(e.first_missing()).as_deref(), Some("Rail"));
        e.choose_kind(Column::Rail, Some("simulator"));
        assert_eq!(worded(e.first_missing()).as_deref(), Some("Source frames"));
        assert!(!e.column_enabled(Column::Trigger));
        assert!(!e.column_enabled(Column::Frames));
        e.edit_field(Column::Rail, "frames", &path);
        assert!(
            e.column_enabled(Column::Trigger) && e.column_enabled(Column::Frames),
            "the rail's own trigger counts as filled"
        );
        assert_eq!(e.first_missing(), None);
        assert!(!e.can_save(), "the profile has no name yet");
        e.edit_name("fresh");
        assert!(e.can_save());
    }

    #[cfg(all(feature = "capture-simulator", feature = "capture-ccapi"))]
    #[test]
    fn editor_a_trigger_missing_its_host_greys_frames_and_save() {
        let (_folder, path) = frames_folder();
        let mut e = fresh();
        e.choose_kind(Column::Rail, Some("simulator"));
        e.edit_field(Column::Rail, "frames", &path);
        e.edit_name("fresh");
        e.choose_kind(Column::Trigger, Some("ccapi"));
        assert!(e.column_enabled(Column::Trigger));
        assert!(!e.column_enabled(Column::Frames));
        assert_eq!(worded(e.first_missing()).as_deref(), Some("Camera address"));
        assert!(field(&e, Column::Trigger, "host").error.is_some());
        assert!(!e.can_save());
        e.edit_field(Column::Trigger, "host", "192.168.1.42");
        assert!(e.column_enabled(Column::Frames));
        assert!(e.can_save());
    }

    #[cfg(feature = "capture-simulator")]
    #[test]
    fn editor_only_a_folder_row_offers_the_chooser_and_starts_it_at_its_text() {
        let (_folder, path) = frames_folder();
        let mut e = fresh();
        e.choose_kind(Column::Rail, Some("simulator"));
        let folders: Vec<_> = [Column::Rail, Column::Trigger, Column::Frames]
            .into_iter()
            .flat_map(|column| e.fields(column))
            .filter(|field| field.folder())
            .map(|field| field.id().to_string())
            .collect();
        assert_eq!(folders, ["frames"]);
        assert_eq!(e.folder_start(Column::Rail, "frames"), Some(PathBuf::new()));
        e.edit_field(Column::Rail, "frames", &path);
        assert_eq!(
            e.folder_start(Column::Rail, "frames"),
            Some(PathBuf::from(&path))
        );
        let other = ids(&e, Column::Rail)
            .into_iter()
            .find(|id| id != "frames")
            .expect("the rail has a field besides the frames folder");
        assert_eq!(e.folder_start(Column::Rail, &other), None);
    }

    #[cfg(feature = "capture-simulator")]
    #[test]
    fn editor_a_chosen_folder_lands_in_the_row_as_a_typed_one_does() {
        let (_folder, path) = frames_folder();
        let build = |pick: &dyn Fn(&mut RigEditor)| {
            let mut e = fresh();
            e.choose_kind(Column::Rail, Some("simulator"));
            e.edit_name("fresh");
            assert!(!e.can_save());
            pick(&mut e);
            e
        };
        let typed = build(&|e| e.edit_field(Column::Rail, "frames", &path));
        let chosen = build(&|e| e.choose_folder(Column::Rail, "frames", Path::new(&path)));
        assert!(chosen.can_save());
        assert_eq!(chosen.profile(), typed.profile());
        assert_eq!(field(&chosen, Column::Rail, "frames").text, path);
        assert_eq!(field(&chosen, Column::Rail, "frames").error, None);

        let mut refused = build(&|_| {});
        let before = refused.profile();
        let other = ids(&refused, Column::Rail)
            .into_iter()
            .find(|id| id != "frames")
            .expect("the rail has a field besides the frames folder");
        refused.choose_folder(Column::Rail, &other, Path::new(&path));
        assert_eq!(refused.profile(), before);
    }

    #[cfg(feature = "capture-simulator")]
    #[test]
    fn editor_an_untouched_field_writes_nothing() {
        let (_folder, path) = frames_folder();
        let mut e = fresh();
        e.choose_kind(Column::Rail, Some("simulator"));
        e.edit_field(Column::Rail, "frames", &path);
        let written = e.profile();
        assert_eq!(written.backend, "simulator");
        assert_eq!(
            written.backend_settings,
            toml::from_str::<toml::Table>(&format!("frames = {path:?}")).unwrap()
        );
        assert!(written.mechanics.is_empty());
    }

    #[cfg(feature = "capture-ccapi")]
    #[test]
    fn editor_a_stored_key_keeps_its_stored_toml_type() {
        let mut stored = unopened(&[], Some("ccapi"));
        stored.trigger.as_mut().unwrap().settings =
            toml::from_str("host = \"h\"\nport = 7\nfire_timeout_s = 3\ncertificate = \"115200\"")
                .unwrap();
        let mut e = opened(stored.clone());
        for id in ["host", "https", "port", "fire_timeout_s", "certificate"] {
            field(&e, Column::Trigger, id);
        }
        assert!(field(&e, Column::Trigger, "certificate").removable);
        assert!(!field(&e, Column::Trigger, "port").removable);
        e.edit_field(Column::Rail, "jog_step_um", "40");
        assert_eq!(
            e.profile().trigger,
            stored.trigger,
            "the integers stay integers and the text \"115200\" stays text"
        );
    }

    #[cfg(feature = "capture-folder")]
    #[test]
    fn editor_folder_offers_time_rows_only_while_matching_by_time() {
        let mut e = fresh();
        e.choose_kind(Column::Frames, Some("folder"));
        let on = ids(&e, Column::Frames);
        assert!(on.contains(&"clock_offset_s".to_string()));
        assert!(on.contains(&"tolerance_s".to_string()));
        e.edit_field(Column::Frames, "match_by_time", "false");
        let off = ids(&e, Column::Frames);
        assert!(off.contains(&"match_by_time".to_string()), "{off:?}");
        assert!(!off.contains(&"clock_offset_s".to_string()), "{off:?}");
        assert!(!off.contains(&"tolerance_s".to_string()), "{off:?}");
        e.edit_field(Column::Frames, "match_by_time", "true");
        assert_eq!(ids(&e, Column::Frames), on);
    }

    #[cfg(feature = "capture-ccapi")]
    #[test]
    fn editor_ccapi_port_follows_https_until_it_is_typed() {
        let mut e = fresh();
        e.choose_kind(Column::Trigger, Some("ccapi"));
        assert_eq!(field(&e, Column::Trigger, "port").text, "443");
        e.edit_field(Column::Trigger, "https", "false");
        assert_eq!(field(&e, Column::Trigger, "port").text, "8080");
        e.edit_field(Column::Trigger, "port", "9000");
        e.edit_field(Column::Trigger, "https", "true");
        assert_eq!(field(&e, Column::Trigger, "port").text, "9000");
    }

    #[cfg(feature = "capture-wemacro")]
    #[test]
    fn editor_wemacro_shows_port_or_device_by_transport() {
        let mut e = fresh();
        e.choose_kind(Column::Rail, Some("wemacro"));
        let usb = ids(&e, Column::Rail);
        assert!(usb.contains(&"port".to_string()) && !usb.contains(&"device".to_string()));
        for id in [
            "prerun_mm",
            "jog_step_um",
            "fine_jog_step_um",
            "pulses_per_mm",
        ] {
            assert!(usb.contains(&id.to_string()), "{id}");
        }
        e.edit_field(Column::Rail, "transport", "bluetooth");
        let bluetooth = ids(&e, Column::Rail);
        assert!(bluetooth.contains(&"device".to_string()));
        assert!(!bluetooth.contains(&"port".to_string()));
    }

    #[cfg(all(feature = "capture-grbl", feature = "capture-wemacro"))]
    #[test]
    fn editor_a_kind_change_drops_the_previous_kinds_values() {
        let mut e = fresh();
        e.choose_kind(Column::Rail, Some("grbl"));
        e.edit_field(Column::Rail, "port", "/dev/ttyACM0");
        e.edit_field(Column::Rail, "baud", "9600");
        e.edit_field(Column::Rail, "jog_step_um", "40");
        e.choose_kind(Column::Rail, Some("wemacro"));
        assert!(e.profile().backend_settings.is_empty());
        assert!(!ids(&e, Column::Rail).contains(&"baud".to_string()));
        assert_eq!(e.profile().mechanics.len(), 1, "the rail's own values stay");
        e.choose_kind(Column::Rail, Some("grbl"));
        assert_eq!(field(&e, Column::Rail, "port").text, "");
        assert_eq!(field(&e, Column::Rail, "baud").text, "115200");
    }

    #[cfg(feature = "capture-grbl")]
    #[test]
    fn editor_grbl_enums_are_segmented_and_an_empty_port_is_refused() {
        let mut e = fresh();
        e.choose_kind(Column::Rail, Some("grbl"));
        e.edit_name("g");
        for (column, id) in [(Column::Rail, "axis"), (Column::Trigger, "trigger_output")] {
            let f = field(&e, column, id);
            assert_eq!(f.control(), Control::Segmented, "{id}");
            assert!(f.segments().len() >= 3, "{id}");
        }
        assert_eq!(field(&e, Column::Trigger, "trigger_output").text, "none");
        assert_eq!(field(&e, Column::Rail, "baud").control(), Control::Field);
        let port = field(&e, Column::Rail, "port");
        assert!(port.error.is_some(), "the parser refuses the empty port");
        assert!(!e.can_save());
        e.edit_field(Column::Rail, "port", "/dev/ttyACM0");
        assert_eq!(field(&e, Column::Rail, "port").error, None);
        assert!(e.can_save());
    }

    #[cfg(all(feature = "capture-grbl", feature = "capture-ccapi"))]
    #[test]
    fn editor_another_trigger_drops_a_refused_rail_trigger_value() {
        let mut e = fresh();
        e.choose_kind(Column::Rail, Some("grbl"));
        e.edit_name("g");
        e.edit_field(Column::Rail, "port", "/dev/ttyACM0");
        let id = e
            .fields(Column::Trigger)
            .iter()
            .find(|f| f.group == Group::RailTrigger && f.control() == Control::Field)
            .expect("GRBL has a typed trigger setting")
            .id()
            .to_string();
        e.edit_field(Column::Trigger, &id, "x");
        assert!(!e.can_save(), "{id} is refused");
        e.choose_kind(Column::Trigger, Some("ccapi"));
        e.edit_field(Column::Trigger, "host", "192.168.1.42");
        assert!(e.can_save());
    }

    #[test]
    fn editor_headings_name_each_group_once() {
        let kinds: [(&str, &str); _] = [
            #[cfg(feature = "capture-grbl")]
            ("grbl", "GRBL"),
            #[cfg(feature = "capture-wemacro")]
            ("wemacro", "WeMacro"),
        ];
        for (id, kind) in kinds {
            let mut e = fresh();
            e.choose_kind(Column::Rail, Some(id));
            let heading = |column, group| english(&e.heading(column, group));
            assert_eq!(heading(Column::Rail, Group::Mechanics), "Movement", "{id}");
            assert_eq!(heading(Column::Rail, Group::Kind), kind, "{id}");
            assert_eq!(
                heading(Column::Trigger, Group::RailTrigger),
                format!("{kind} trigger"),
                "{id}"
            );
            assert_eq!(heading(Column::Trigger, Group::Shared), "Camera", "{id}");
        }
    }

    #[cfg(feature = "capture-simulator")]
    #[test]
    fn editor_fill_in_names_the_name_then_the_first_missing_value() {
        let mut e = fresh();
        assert_eq!(
            worded(e.fill_in()).as_deref(),
            Some("Profile name is missing")
        );
        e.edit_name("sim");
        assert_eq!(worded(e.fill_in()).as_deref(), Some("Rail is missing"));
        e.choose_kind(Column::Rail, Some("simulator"));
        assert_eq!(
            worded(e.fill_in()).as_deref(),
            Some("Source frames is missing")
        );
        e.edit_field(Column::Rail, "frames", "/some/frames");
        assert_eq!(e.fill_in(), None);
    }

    // tier: synthetic; layer: GUI view
    #[cfg(all(feature = "capture-grbl", feature = "capture-process"))]
    #[test]
    fn missing_field_is_named_in_the_window_language() {
        let mut e = fresh();
        e.choose_kind(Column::Rail, Some("grbl"));
        e.edit_name("g");
        let footer = e.fill_in().expect("the port is empty");

        // An unreadable driver description is refused under a key with no field.
        let folder = tempfile::tempdir().expect("temporary folder");
        let driver = folder.path().join("drv");
        std::fs::write(&driver, "").expect("driver file");
        std::fs::write(folder.path().join("drv.settings.json"), "{").expect("description file");
        let mut stored = unopened(&[], None);
        stored.backend = "process".to_string();
        stored
            .backend_settings
            .insert("command".to_string(), driver.display().to_string().into());
        let Err(OpenError::Settings { detail, .. }) =
            check_settings("process", &stored.backend_settings)
        else {
            panic!("the description is refused");
        };
        let broken = opened(stored);
        let refusal = broken.kind_error(Column::Rail).expect("a kind refusal");

        assert_eq!(english(&footer), "Port is missing");
        assert_eq!(english(refusal), format!("description: {detail}"));

        crate::window_language::apply(Some("qps"));
        let app = crate::AppWindow::new().expect("the testing backend creates a window");
        let label = crate::texts::param_label(&app, "capture-backend/grbl", "port", "Port");
        assert_ne!(label, "Port");
        let footer = crate::texts::render(&app, &footer);
        assert!(footer.contains(label.as_str()), "{footer}");
        let refusal = crate::texts::render(&app, refusal);
        assert!(refusal.contains(&detail), "{refusal}");
    }

    #[cfg(feature = "capture-grbl")]
    #[test]
    fn editor_an_added_key_the_kind_describes_becomes_a_typed_field() {
        let mut e = fresh();
        e.choose_kind(Column::Rail, Some("grbl"));
        e.edit_field(Column::Rail, "port", "/dev/ttyACM0");
        assert!(!ids(&e, Column::Rail).contains(&"home_on_connect".to_string()));
        e.add_row(Column::Rail);
        assert_eq!(e.rows(Column::Rail).len(), 1);
        e.edit_row(Column::Rail, 0, "home_on_connect", "");
        assert!(e.rows(Column::Rail).is_empty(), "the row became its field");
        let home = field(&e, Column::Rail, "home_on_connect");
        assert_eq!(home.control(), Control::Toggle);
        assert!(home.removable);
        e.edit_field(Column::Rail, "home_on_connect", "true");
        assert_eq!(
            e.profile().backend_settings.get("home_on_connect"),
            Some(&toml::Value::Boolean(true))
        );
        e.remove_field(Column::Rail, "home_on_connect");
        assert!(!ids(&e, Column::Rail).contains(&"home_on_connect".to_string()));
        assert!(
            e.profile()
                .backend_settings
                .get("home_on_connect")
                .is_none()
        );
    }

    #[cfg(feature = "capture-grbl")]
    #[test]
    fn editor_a_stored_integer_pulse_length_stays_an_integer_in_its_field() {
        let mut stored = unopened(&[], None);
        stored.backend = "grbl".to_string();
        stored.backend_settings = toml::from_str("port = \"x\"\npulse_ms = 120").unwrap();
        let e = opened(stored.clone());
        assert_eq!(field(&e, Column::Trigger, "pulse_ms").text, "120");
        assert_eq!(e.profile().backend_settings, stored.backend_settings);
    }

    #[cfg(feature = "capture-simulator")]
    #[test]
    fn editor_an_unknown_added_key_shows_the_backends_text_and_greys_save() {
        let (_folder, path) = frames_folder();
        let mut e = fresh();
        e.choose_kind(Column::Rail, Some("simulator"));
        e.edit_field(Column::Rail, "frames", &path);
        e.edit_name("fresh");
        assert!(e.can_save());
        e.add_row(Column::Rail);
        e.edit_row(Column::Rail, 0, "nonesuch", "1");
        let refusal = e.rows(Column::Rail)[0]
            .error
            .clone()
            .expect("the key is refused");
        assert!(refusal.starts_with("unknown setting; known: "), "{refusal}");
        assert!(!e.can_save());
        e.remove_row(Column::Rail, 0);
        assert!(e.can_save());
    }

    #[cfg(feature = "capture-simulator")]
    #[test]
    fn editor_a_key_no_row_describes_stays_a_free_row_written_as_toml() {
        let (_folder, path) = frames_folder();
        let mut e = fresh();
        e.choose_kind(Column::Rail, Some("simulator"));
        e.edit_field(Column::Rail, "frames", &path);
        e.edit_name("fresh");
        e.add_row(Column::Rail);
        e.edit_row(Column::Rail, 0, "frames_span_mm", "[1, 3]");
        assert_eq!(e.rows(Column::Rail).len(), 1, "no field takes the key");
        assert_eq!(e.rows(Column::Rail)[0].error, None);
        assert!(e.can_save());
        let span = e.profile().backend_settings["frames_span_mm"].clone();
        assert_eq!(span, toml::Value::Array(vec![1.into(), 3.into()]));
    }

    #[cfg(feature = "capture-ccapi")]
    #[test]
    fn editor_frames_naming_the_triggers_kind_writes_the_triggers_table() {
        let mut e = fresh();
        e.choose_kind(Column::Trigger, Some("ccapi"));
        e.edit_field(Column::Trigger, "host", "192.168.1.42");
        e.choose_kind(Column::Frames, Some("ccapi"));
        assert!(e.linked());
        assert!(e.fields(Column::Frames).is_empty());
        let written = e.profile();
        assert_eq!(written.frames, written.trigger);
        assert_eq!(
            written.frames.unwrap().settings["host"].as_str(),
            Some("192.168.1.42")
        );
    }

    #[test]
    fn editor_a_part_no_build_serves_shows_the_open_message_and_takes_no_rows() {
        let (_config, mut s) = session(&[("p", unopened(&[], Some("nonesuch")))]);
        s.open_editor(Some("p")).expect("p loads");
        let refusal = |id: &str| {
            let part = Part {
                backend: id.to_string(),
                settings: toml::Table::new(),
            };
            check_part("trigger", &part).unwrap_err().to_string()
        };
        let error = worded(editor(&mut s).kind_error(Column::Trigger).cloned());
        assert_eq!(error, Some(refusal("nonesuch")));
        assert!(error.unwrap().contains("nonesuch backend is not available"));
        assert!(!editor(&mut s).can_save());
        editor(&mut s).add_row(Column::Trigger);
        assert!(editor(&mut s).rows(Column::Trigger).is_empty());
        for &rail in compiled_backends() {
            editor(&mut s).choose_kind(Column::Trigger, Some(rail));
            let error = worded(editor(&mut s).kind_error(Column::Trigger).cloned());
            let error = error.expect("a rail backend is no part");
            assert_eq!(error, refusal(rail));
            assert!(error.contains("is a rail backend"), "{error}");
        }
        editor(&mut s).choose_kind(Column::Trigger, None);
        assert_eq!(editor(&mut s).kind_error(Column::Trigger), None);
        assert!(editor(&mut s).can_save());
    }

    #[test]
    fn editor_a_taken_or_invalid_name_is_refused_and_the_own_name_is_not() {
        let (config, mut s) = session(&[
            ("taken", unopened(&[], None)),
            ("mine", unopened(&[], None)),
        ]);
        let before = file(&config, "taken");
        s.open_editor(Some("mine")).expect("mine loads");
        editor(&mut s).edit_name("taken");
        assert_eq!(
            worded(editor(&mut s).name_error.clone()).as_deref(),
            Some("Name already used")
        );
        assert!(!s.save_editor());
        assert_eq!(file(&config, "taken"), before);
        editor(&mut s).edit_name("bad name");
        assert_eq!(
            editor(&mut s).name_error,
            Some(Text::new(TextKey::ProfileNameInvalid).value("bad name"))
        );
        assert!(!editor(&mut s).can_save());
        editor(&mut s).edit_name("");
        let empty = editor(&mut s).name_error.clone().expect("refused");
        assert_ne!(empty.key, TextKey::Plain, "a plain text stays English");
        assert_eq!(
            english(&empty),
            "\"\" is not a profile name; use letters, digits, '-' and '_'"
        );
        editor(&mut s).edit_name("mine");
        assert_eq!(editor(&mut s).name_error, None);
        assert!(editor(&mut s).can_save());
    }

    #[test]
    fn editor_a_rename_writes_the_new_file_and_removes_the_old_one() {
        let (config, mut s) = session(&[("old", unopened(&[("jog_step_um", 50.0)], None))]);
        s.select("old").expect("old loads");
        s.open_editor(Some("old")).expect("old loads");
        editor(&mut s).edit_name("new");
        assert!(s.save_editor());
        assert_eq!(profile::list(&dir(&config)).unwrap(), ["new"]);
        assert_eq!(s.profiles(), ["new"]);
        assert_eq!(s.selected_name(), Some("new"), "the profile stays chosen");
        let loaded = profile::load(&dir(&config), "new").expect("new loads");
        assert_eq!(loaded, unopened(&[("jog_step_um", 50.0)], None));
    }

    #[test]
    fn editor_a_failed_removal_keeps_both_files_and_shows_the_error() {
        let (config, mut s) = session(&[("old", unopened(&[], None))]);
        s.open_editor(Some("old")).expect("old loads");
        editor(&mut s).edit_name("new");
        std::fs::remove_file(profile::path(&dir(&config), "old").unwrap()).unwrap();
        assert!(!s.save_editor());
        assert!(editor(&mut s).save_error.is_some(), "the editor stays open");
        assert!(profile::path(&dir(&config), "new").unwrap().exists());
    }

    #[test]
    fn editor_a_new_profile_saves_typed_rows_as_their_toml_values() {
        let (config, mut s) = session(&[]);
        s.open_editor(None).expect("a new profile opens");
        assert!(
            !editor(&mut s).can_save(),
            "a new profile needs a name and a backend"
        );
        let e = editor(&mut s);
        e.edit_name("fresh");
        e.choose_kind(Column::Rail, Some("nonesuch"));
        e.add_row(Column::Rail);
        e.edit_row(Column::Rail, 0, "baud", "115200");
        e.add_row(Column::Rail);
        e.edit_row(Column::Rail, 1, "frames", "fixtures/frames");
        e.add_row(Column::Rail);
        e.remove_row(Column::Rail, 2);
        assert!(s.save_editor());
        let loaded = profile::load(&dir(&config), "fresh").expect("fresh loads");
        assert_eq!(loaded.backend, "nonesuch");
        assert_eq!(
            loaded.backend_settings,
            toml::from_str::<toml::Table>("baud = 115200\nframes = \"fixtures/frames\"").unwrap()
        );
        assert_eq!(s.profiles(), ["fresh"]);
        assert_eq!(s.status(), RigStatus::NotConnected, "saving opens no rig");
        assert!(!s.busy());
    }

    #[test]
    fn editor_delete_removes_the_profile_and_clears_its_selection() {
        let (config, mut s) = session(&[("a", unopened(&[], None)), ("b", unopened(&[], None))]);
        s.select("a").expect("a loads");
        s.open_editor(Some("a")).expect("a loads");
        assert!(s.delete_profile());
        assert_eq!(profile::list(&dir(&config)).unwrap(), ["b"]);
        assert_eq!(s.profiles(), ["b"]);
        assert_eq!(s.status(), RigStatus::NoneChosen);
        assert!(s.editor().is_none());
        s.open_editor(Some("b")).expect("b loads");
        assert!(s.delete_profile());
        assert!(s.profiles().is_empty());
    }

    #[cfg(feature = "capture-wemacro")]
    fn wemacro_rail(settings: &str) -> Profile {
        Profile {
            backend: "wemacro".to_string(),
            backend_settings: toml::from_str(settings).expect("test settings are TOML"),
            trigger: None,
            frames: None,
            mechanics: ParamValues::new(),
        }
    }

    /// The text a profile's rail settings hold under `key`.
    #[cfg(feature = "capture-wemacro")]
    fn written(editor: &RigEditor, key: &str) -> Option<String> {
        editor
            .profile()
            .backend_settings
            .get(key)
            .and_then(|value| value.as_str())
            .map(str::to_string)
    }

    #[cfg(all(feature = "capture-wemacro", feature = "capture-grbl"))]
    #[test]
    fn editor_device_auto_follows_the_stored_key() {
        let auto = |e: &RigEditor, id: &str| field(e, Column::Rail, id).auto();
        assert_eq!(auto(&opened(wemacro_rail("")), "port"), Some(true));
        let stored = opened(wemacro_rail("port = \"/dev/ttyUSB9\""));
        assert_eq!(auto(&stored, "port"), Some(false));
        assert_eq!(field(&stored, Column::Rail, "port").text, "/dev/ttyUSB9");
        let bluetooth = "transport = \"bluetooth\"\n";
        assert_eq!(auto(&opened(wemacro_rail(bluetooth)), "device"), Some(true));
        let stored = opened(wemacro_rail(&format!(
            "{bluetooth}device = \"AA:BB:CC:DD:EE:FF\""
        )));
        assert_eq!(auto(&stored, "device"), Some(false));
        assert_eq!(
            field(&stored, Column::Rail, "device").text,
            "AA:BB:CC:DD:EE:FF"
        );
        let mut grbl = fresh();
        grbl.choose_kind(Column::Rail, Some("grbl"));
        let port = field(&grbl, Column::Rail, "port");
        assert!(port.searchable());
        assert_eq!(
            port.auto(),
            None,
            "the GRBL port has the search and no switch"
        );
        assert!(!field(&grbl, Column::Rail, "baud").searchable());
    }

    #[cfg(feature = "capture-wemacro")]
    #[test]
    fn editor_device_auto_on_writes_no_key_and_restores_the_text_when_off() {
        let mut e = fresh();
        e.choose_kind(Column::Rail, Some("wemacro"));
        assert_eq!(written(&e, "port"), None);
        e.set_auto(Column::Rail, "port", false);
        e.edit_field(Column::Rail, "port", "/dev/ttyUSB9");
        assert_eq!(written(&e, "port").as_deref(), Some("/dev/ttyUSB9"));
        e.set_auto(Column::Rail, "port", true);
        assert_eq!(written(&e, "port"), None, "Auto on writes no key");
        assert_eq!(field(&e, Column::Rail, "port").text, "/dev/ttyUSB9");
        e.set_auto(Column::Rail, "port", false);
        assert_eq!(written(&e, "port").as_deref(), Some("/dev/ttyUSB9"));

        let mut stored = opened(wemacro_rail("port = \"/dev/ttyUSB9\""));
        stored.set_auto(Column::Rail, "port", true);
        assert!(stored.profile().backend_settings.is_empty());
        stored.set_auto(Column::Rail, "port", false);
        assert_eq!(
            stored.profile().backend_settings,
            wemacro_rail("port = \"/dev/ttyUSB9\"").backend_settings
        );

        e.set_auto(Column::Rail, "jog_step_um", true);
        assert_eq!(field(&e, Column::Rail, "jog_step_um").auto(), None);
    }

    #[cfg(feature = "capture-wemacro")]
    #[test]
    fn editor_device_auto_off_and_blank_is_missing_and_greys_save() {
        for (transport, id, label) in [("usb", "port", "Port"), ("bluetooth", "device", "Device")] {
            for blank in [None, Some(""), Some("  ")] {
                let mut e = fresh();
                e.choose_kind(Column::Rail, Some("wemacro"));
                e.edit_field(Column::Rail, "transport", transport);
                e.edit_name("n");
                assert!(e.can_save(), "{id}: Auto on is a complete profile");
                e.set_auto(Column::Rail, id, false);
                if let Some(text) = blank {
                    e.edit_field(Column::Rail, id, text);
                }
                let case = format!("{id} {blank:?}");
                assert!(field(&e, Column::Rail, id).missing(), "{case}");
                assert!(!e.can_save(), "{case}");
                assert!(!e.column_enabled(Column::Trigger), "{case}");
                assert_eq!(
                    worded(e.fill_in()),
                    Some(format!("{label} is missing")),
                    "{case}"
                );
            }
        }
    }

    #[cfg(feature = "capture-wemacro")]
    #[test]
    fn editor_device_a_picked_value_saves_as_the_typed_one() {
        for (transport, id, value) in [
            ("usb", "port", "/dev/ttyUSB9"),
            ("bluetooth", "device", "AA:BB:CC:DD:EE:FF"),
        ] {
            let save = |pick: &dyn Fn(&mut RigEditor)| {
                let (config, mut s) = session(&[]);
                s.open_editor(None).expect("a new profile opens");
                let e = editor(&mut s);
                e.choose_kind(Column::Rail, Some("wemacro"));
                e.edit_field(Column::Rail, "transport", transport);
                e.edit_name("n");
                pick(e);
                assert!(s.save_editor(), "{id} saves");
                file(&config, "n")
            };
            let typed = save(&|e| e.edit_field(Column::Rail, id, value));
            let chosen = save(&|e| e.choose_device(Column::Rail, id, value));
            assert!(String::from_utf8_lossy(&chosen).contains(value), "{id}");
            assert_eq!(chosen, typed, "{id}");
        }
    }

    #[cfg(feature = "capture-wemacro")]
    #[test]
    fn editor_device_typing_into_an_auto_field_turns_auto_off() {
        let fresh_wemacro = || {
            let mut e = fresh();
            e.choose_kind(Column::Rail, Some("wemacro"));
            e
        };
        let mut typed = fresh_wemacro();
        typed.edit_field(Column::Rail, "port", "/dev/ttyUSB9");
        assert_eq!(field(&typed, Column::Rail, "port").auto(), Some(false));
        assert_eq!(written(&typed, "port").as_deref(), Some("/dev/ttyUSB9"));

        let mut emptied = fresh_wemacro();
        emptied.edit_field(Column::Rail, "port", "");
        assert_eq!(field(&emptied, Column::Rail, "port").auto(), Some(false));
        assert!(field(&emptied, Column::Rail, "port").missing());

        let mut chosen = fresh_wemacro();
        chosen.choose_device(Column::Rail, "port", "/dev/ttyUSB9");
        assert_eq!(field(&chosen, Column::Rail, "port").auto(), Some(false));
        let before = chosen.profile();
        chosen.choose_device(Column::Rail, "jog_step_um", "7");
        assert_eq!(
            chosen.profile(),
            before,
            "a field with no search takes no choice"
        );
    }

    #[cfg(feature = "capture-wemacro")]
    #[test]
    fn editor_device_a_transport_switch_keeps_each_rows_auto() {
        let mut e = opened(wemacro_rail("port = \"/dev/ttyUSB9\""));
        e.edit_field(Column::Rail, "transport", "bluetooth");
        assert_eq!(
            field(&e, Column::Rail, "device").auto(),
            Some(true),
            "the Bluetooth row has its own state"
        );
        e.set_auto(Column::Rail, "device", false);
        e.edit_field(Column::Rail, "device", "AA:BB:CC:DD:EE:FF");
        e.edit_field(Column::Rail, "transport", "usb");
        let port = field(&e, Column::Rail, "port");
        assert_eq!(
            (port.auto(), port.text.as_str()),
            (Some(false), "/dev/ttyUSB9")
        );
        assert_eq!(written(&e, "device"), None);
        e.edit_field(Column::Rail, "transport", "bluetooth");
        let device = field(&e, Column::Rail, "device");
        assert_eq!(
            (device.auto(), device.text.as_str()),
            (Some(false), "AA:BB:CC:DD:EE:FF")
        );
    }

    /// What a fake lister saw, and the way to answer it.
    #[cfg(feature = "capture-wemacro")]
    struct Gate {
        calls: Arc<Mutex<Vec<(String, String)>>>,
        stopped: Arc<AtomicBool>,
        answers: mpsc::Sender<Result<DeviceList, OpenError>>,
        /// The most lister calls that were in progress together.
        peak: Arc<AtomicUsize>,
        /// Makes the lister wait for its answer even when its stop flag is up.
        ignores_stop: Arc<AtomicBool>,
    }

    #[cfg(feature = "capture-wemacro")]
    impl Gate {
        fn calls(&self) -> Vec<(String, String)> {
            self.calls.lock().unwrap().clone()
        }

        fn stopped(&self) -> bool {
            self.stopped.load(Ordering::SeqCst)
        }

        fn answer(&self, answer: Result<DeviceList, OpenError>) {
            self.answers.send(answer).expect("the lister is waiting");
        }

        fn peak(&self) -> usize {
            self.peak.load(Ordering::SeqCst)
        }

        fn ignore_stop(&self) {
            self.ignores_stop.store(true, Ordering::SeqCst);
        }
    }

    /// Counts a lister call in progress while it lives.
    #[cfg(feature = "capture-wemacro")]
    struct InProgress<'a>(&'a AtomicUsize);

    #[cfg(feature = "capture-wemacro")]
    impl<'a> InProgress<'a> {
        fn begin(running: &'a AtomicUsize, peak: &AtomicUsize) -> Self {
            peak.fetch_max(running.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
            Self(running)
        }
    }

    #[cfg(feature = "capture-wemacro")]
    impl Drop for InProgress<'_> {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::SeqCst);
        }
    }

    /// A lister that waits for the test's answer and returns `on_stop` when
    /// its stop flag goes up first, unless the gate ignores stops.
    #[cfg(feature = "capture-wemacro")]
    fn gated_lister(on_stop: DeviceList) -> (DeviceLister, Gate) {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let stopped = Arc::new(AtomicBool::new(false));
        let (answers, inbox) = mpsc::channel();
        let (seen, flag) = (Arc::clone(&calls), Arc::clone(&stopped));
        let (peak, ignores_stop) = (
            Arc::new(AtomicUsize::new(0)),
            Arc::new(AtomicBool::new(false)),
        );
        let (highest, ignored) = (Arc::clone(&peak), Arc::clone(&ignores_stop));
        let running = AtomicUsize::new(0);
        let inbox = Mutex::new(inbox);
        let lister: DeviceLister = Arc::new(move |kind, key, stop| {
            let _in_progress = InProgress::begin(&running, &highest);
            seen.lock()
                .unwrap()
                .push((kind.to_string(), key.to_string()));
            loop {
                let next = inbox.lock().unwrap().recv_timeout(Duration::from_millis(2));
                match next {
                    Ok(answer) => return answer,
                    Err(mpsc::RecvTimeoutError::Timeout)
                        if stop.load(Ordering::SeqCst) && !ignored.load(Ordering::SeqCst) =>
                    {
                        flag.store(true, Ordering::SeqCst);
                        return Ok(on_stop.clone());
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        return Err(OpenError::Settings {
                            key: key.to_string(),
                            detail: "the test ended".to_string(),
                        });
                    }
                }
            }
        });
        (
            lister,
            Gate {
                calls,
                stopped,
                answers,
                peak,
                ignores_stop,
            },
        )
    }

    /// A listing of `(value, automatic)` devices.
    #[cfg(feature = "capture-wemacro")]
    fn found(devices: &[(&str, bool)], reason: Option<&str>) -> DeviceList {
        DeviceList {
            devices: devices
                .iter()
                .map(|(value, automatic)| FoundDevice {
                    value: value.to_string(),
                    detail: format!("{value} detail"),
                    automatic: *automatic,
                })
                .collect(),
            reason: reason.map(str::to_string),
        }
    }

    #[cfg(feature = "capture-wemacro")]
    fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while !done() {
            assert!(Instant::now() < deadline, "waited 30 s for {what}");
            thread::sleep(Duration::from_millis(2));
        }
    }

    /// Polls the session until its search has answered.
    #[cfg(feature = "capture-wemacro")]
    fn wait_for_answer(s: &mut RigSession) {
        wait_until("the search's answer", || {
            s.poll();
            !s.searching()
        });
    }

    /// A session over the stored WeMacro profile `p`, its lister the gate's.
    #[cfg(feature = "capture-wemacro")]
    fn device_session(settings: &str, on_stop: DeviceList) -> (TempDir, RigSession, Gate) {
        let (config, mut s) = session(&[("p", wemacro_rail(settings))]);
        let (lister, gate) = gated_lister(on_stop);
        s.set_device_lister(lister);
        (config, s, gate)
    }

    /// Presses the search of the rail field `id` and delivers `answer`.
    #[cfg(feature = "capture-wemacro")]
    fn search(s: &mut RigSession, gate: &Gate, id: &str, answer: Result<DeviceList, OpenError>) {
        let before = gate.calls().len();
        s.press_device_search(Column::Rail, id);
        assert!(s.searching(), "the press starts a search");
        wait_until("the lister call", || gate.calls().len() == before + 1);
        gate.answer(answer);
        wait_for_answer(s);
    }

    #[cfg(feature = "capture-wemacro")]
    fn rail_field<'a>(s: &'a RigSession, id: &str) -> &'a ParamField {
        field(s.editor().expect("the editor is open"), Column::Rail, id)
    }

    #[cfg(feature = "capture-wemacro")]
    #[test]
    fn editor_device_search_answers_through_poll_without_a_rig() {
        let (_config, mut s, gate) = device_session("port = \"/dev/ttyUSB9\"", found(&[], None));
        s.open_editor(Some("p")).expect("p loads");
        assert!(
            gate.calls().is_empty(),
            "an Auto-off field lists nothing alone"
        );
        let list = found(&[("/dev/ttyUSB0", true)], None);
        search(&mut s, &gate, "port", Ok(list.clone()));
        assert!(s.worker.is_none(), "no rig worker took the search");
        assert_eq!(gate.calls(), [("wemacro".to_string(), "port".to_string())]);
        assert_eq!(rail_field(&s, "port").found(), Some(&Ok(list)));
        assert_eq!(s.device_choice().map(|c| c.devices.len()), Some(1));
    }

    #[cfg(feature = "capture-wemacro")]
    #[test]
    fn editor_device_turning_auto_off_stops_its_automatic_listing() {
        let (_config, mut s, gate) = device_session("", found(&[("/dev/ttyUSB0", true)], None));
        s.open_editor(Some("p")).expect("p loads");
        wait_until("the automatic listing", || gate.calls().len() == 1);
        assert!(s.searching());
        s.set_device_auto(Column::Rail, "port", false);
        assert!(!s.searching(), "the search button is free at once");
        wait_until("the stop flag", || gate.stopped());
        s.poll();
        let port = rail_field(&s, "port");
        assert_eq!((port.auto(), port.found()), (Some(false), None));
        assert!(s.device_choice().is_none());
        s.press_device_search(Column::Rail, "port");
        wait_until("the pressed search", || gate.calls().len() == 2);
        assert!(s.searching());
    }

    #[cfg(feature = "capture-wemacro")]
    #[test]
    fn editor_device_a_second_press_stops_the_search_and_shows_what_was_found() {
        let stop_reason = "the search was stopped before a WeMacro controller showed up";
        let cases = [
            (
                found(&[("AA:BB:CC:DD:EE:FF", false)], Some(stop_reason)),
                true,
            ),
            (found(&[], Some(stop_reason)), false),
        ];
        for (partial, opens) in cases {
            let (_config, mut s, gate) = device_session(
                "transport = \"bluetooth\"\ndevice = \"AA:00\"",
                partial.clone(),
            );
            s.open_editor(Some("p")).expect("p loads");
            s.press_device_search(Column::Rail, "device");
            wait_until("the lister call", || gate.calls().len() == 1);
            assert!(!gate.stopped());
            s.press_device_search(Column::Rail, "device");
            wait_for_answer(&mut s);
            assert!(gate.stopped(), "the second press raised the stop flag");
            assert_eq!(gate.calls().len(), 1, "the second press started nothing");
            assert_eq!(s.device_choice().is_some(), opens);
            assert_eq!(rail_field(&s, "device").found(), Some(&Ok(partial)));
            if !opens {
                assert_eq!(
                    line(rail_field(&s, "device").device_note()),
                    Some(("Search stopped.".to_string(), false))
                );
            }
        }
    }

    #[cfg(feature = "capture-wemacro")]
    #[test]
    fn editor_device_opening_and_auto_on_list_the_shown_auto_field() {
        let (_config, mut s, gate) = device_session("", found(&[], None));
        s.open_editor(Some("p")).expect("p loads");
        wait_until("the listing at open", || gate.calls().len() == 1);
        assert_eq!(
            english(&rail_field(&s, "port").automatic_text()),
            "Automatic"
        );
        s.press_device_search(Column::Rail, "port");
        assert!(!gate.stopped(), "an Auto-on field has no search to press");
        gate.answer(Ok(found(&[("/dev/ttyUSB0", true)], None)));
        wait_for_answer(&mut s);
        let port = rail_field(&s, "port");
        assert_eq!(english(&port.automatic_text()), "/dev/ttyUSB0 (automatic)");
        assert_eq!(port.device_note(), None);
        assert!(
            s.device_choice().is_none(),
            "an automatic listing opens no dialog"
        );

        editor(&mut s).edit_field(Column::Rail, "jog_step_um", "40");
        s.list_automatic();
        assert_eq!(
            gate.calls().len(),
            1,
            "an answered field is not listed again"
        );

        s.set_device_auto(Column::Rail, "port", false);
        s.set_device_auto(Column::Rail, "port", true);
        wait_until("the listing at Auto on", || gate.calls().len() == 2);
        let reason = "several controllers found (a, b); set the port";
        gate.answer(Ok(found(&[("a", false), ("b", false)], Some(reason))));
        wait_for_answer(&mut s);
        let port = rail_field(&s, "port");
        assert_eq!(english(&port.automatic_text()), "Automatic");
        let words = "Several rails found. Turn Auto off to pick one.";
        assert_eq!(line(port.device_note()), Some((words.to_string(), false)));
    }

    #[cfg(feature = "capture-wemacro")]
    #[test]
    fn editor_device_choice_preselects_the_current_then_the_automatic_then_the_first() {
        let list = || {
            found(
                &[
                    ("/dev/ttyUSB1", false),
                    ("/dev/ttyUSB0", true),
                    ("/dev/ttyUSB9", false),
                ],
                None,
            )
        };
        let cases = [
            ("/dev/ttyUSB9", "/dev/ttyUSB9"),
            ("/dev/ttyUSB7", "/dev/ttyUSB0"),
        ];
        for (stored, selected) in cases {
            let (_config, mut s, gate) =
                device_session(&format!("port = {stored:?}"), found(&[], None));
            s.open_editor(Some("p")).expect("p loads");
            search(&mut s, &gate, "port", Ok(list()));
            let choice = s.device_choice().expect("a dialog opens");
            assert_eq!(choice.selected, selected, "stored {stored}");
            assert_eq!(choice.id, "port");
        }
        let (_config, mut s, gate) = device_session("port = \"/dev/ttyUSB7\"", found(&[], None));
        s.open_editor(Some("p")).expect("p loads");
        let unmarked = found(&[("/dev/ttyUSB1", false), ("/dev/ttyUSB9", false)], None);
        search(&mut s, &gate, "port", Ok(unmarked));
        assert_eq!(s.device_choice().unwrap().selected, "/dev/ttyUSB1");
    }

    #[cfg(feature = "capture-wemacro")]
    #[test]
    fn editor_device_choose_writes_the_selected_value_and_cancel_writes_nothing() {
        let list = || found(&[("/dev/ttyUSB0", true), ("/dev/ttyUSB5", false)], None);
        let (_config, mut s, gate) = device_session("port = \"/dev/ttyUSB9\"", found(&[], None));
        s.open_editor(Some("p")).expect("p loads");
        search(&mut s, &gate, "port", Ok(list()));
        s.select_device("/dev/ttyUSB5");
        s.select_device("/dev/nonesuch");
        assert_eq!(s.device_choice().unwrap().selected, "/dev/ttyUSB5");
        s.cancel_device_choice();
        assert!(s.device_choice().is_none());
        assert_eq!(rail_field(&s, "port").text, "/dev/ttyUSB9");
        assert_eq!(
            written(s.editor().unwrap(), "port").as_deref(),
            Some("/dev/ttyUSB9")
        );

        search(&mut s, &gate, "port", Ok(list()));
        s.select_device("/dev/ttyUSB5");
        s.confirm_device_choice();
        assert!(s.device_choice().is_none());
        assert_eq!(rail_field(&s, "port").text, "/dev/ttyUSB5");
        assert_eq!(
            written(s.editor().unwrap(), "port").as_deref(),
            Some("/dev/ttyUSB5")
        );
    }

    #[cfg(feature = "capture-wemacro")]
    #[test]
    fn editor_device_an_empty_answer_opens_no_dialog() {
        let (_config, mut s, gate) = device_session("port = \"/dev/ttyUSB9\"", found(&[], None));
        s.open_editor(Some("p")).expect("p loads");
        search(&mut s, &gate, "port", Ok(found(&[], None)));
        assert!(s.device_choice().is_none());
        assert_eq!(
            line(rail_field(&s, "port").device_note()),
            Some(("No device found".to_string(), false))
        );
    }

    #[cfg(feature = "capture-wemacro")]
    #[test]
    fn editor_device_empty_and_error_answers_show_their_text() {
        let (_config, mut s, gate) = device_session("port = \"/dev/ttyUSB9\"", found(&[], None));
        s.open_editor(Some("p")).expect("p loads");
        let refusal = OpenError::Settings {
            key: "port".to_string(),
            detail: "boom".to_string(),
        };
        search(&mut s, &gate, "port", Err(refusal));
        assert!(s.device_choice().is_none());
        assert_eq!(
            line(rail_field(&s, "port").device_note()),
            Some(("Search failed.".to_string(), true))
        );
        assert_eq!(rail_field(&s, "port").text, "/dev/ttyUSB9");
    }

    #[cfg(feature = "capture-wemacro")]
    #[test]
    fn editor_device_closing_the_editor_stops_the_search_and_drops_its_answer() {
        for route in ["cancel", "save", "delete", "shutdown"] {
            let (_config, mut s, gate) =
                device_session("port = \"/dev/ttyUSB9\"", found(&[], None));
            s.open_editor(Some("p")).expect("p loads");
            s.press_device_search(Column::Rail, "port");
            wait_until("the lister call", || gate.calls().len() == 1);
            match route {
                "cancel" => s.cancel_editor(),
                "save" => assert!(s.save_editor()),
                "delete" => assert!(s.delete_profile()),
                _ => s.shutdown(),
            }
            wait_until("the stop flag", || gate.stopped());
            assert!(!s.searching(), "{route}");
            assert!(s.device_choice().is_none(), "{route}");
        }
        let (_config, mut s, gate) = device_session("port = \"/dev/ttyUSB9\"", found(&[], None));
        s.open_editor(Some("p")).expect("p loads");
        search(
            &mut s,
            &gate,
            "port",
            Ok(found(&[("/dev/ttyUSB0", true)], None)),
        );
        assert!(s.device_choice().is_some());
        s.cancel_editor();
        assert!(
            s.device_choice().is_none(),
            "the dialog goes with the editor"
        );
    }

    #[cfg(feature = "capture-wemacro")]
    #[test]
    fn editor_device_an_answer_for_a_removed_field_is_dropped() {
        let (_config, mut s, gate) = device_session(
            "transport = \"bluetooth\"\ndevice = \"AA:BB:CC:DD:EE:FF\"",
            found(&[], None),
        );
        s.open_editor(Some("p")).expect("p loads");
        s.press_device_search(Column::Rail, "device");
        wait_until("the lister call", || gate.calls().len() == 1);
        editor(&mut s).edit_field(Column::Rail, "transport", "usb");
        gate.answer(Ok(found(&[("/dev/ttyUSB0", true)], None)));
        wait_for_answer(&mut s);
        assert!(s.device_choice().is_none());
        assert_eq!(rail_field(&s, "port").found(), None);
    }

    #[cfg(feature = "capture-wemacro")]
    #[test]
    fn editor_device_search_is_refused_while_a_rig_of_its_kind_is_busy() {
        let locked = (TextKey::DeviceLocked, "Disconnect to search.");
        let connecting = (TextKey::DeviceWait, "Wait, then search.");
        let testing = connecting;
        let statuses: [(&str, Option<RigStatus>); 5] = [
            ("not connected", None),
            ("connecting", Some(RigStatus::Connecting)),
            ("connected", Some(RigStatus::Connected)),
            (
                "failed",
                Some(RigStatus::Failed {
                    cause: FailureCause::CouldNotConnect,
                    message: "no device".to_string(),
                }),
            ),
            (
                "driver awaiting confirmation",
                Some(RigStatus::DriverUnconfirmed {
                    path: PathBuf::from("driver"),
                    hash: "hash".to_string(),
                }),
            ),
        ];
        for backend in ["wemacro", "simulator"] {
            for (status_name, status) in &statuses {
                for test in [false, true] {
                    let case = format!("{backend}, {status_name}, test: {test}");
                    let expected = match (backend, status, test) {
                        ("simulator", ..) => None,
                        (_, _, true) => Some(testing),
                        (_, Some(RigStatus::Connecting), false) => Some(connecting),
                        (_, Some(RigStatus::Connected), false) => Some(locked),
                        _ => None,
                    };
                    let (_config, mut s, gate) = device_session("", found(&[], None));
                    s.selected = Some((
                        "rig".to_string(),
                        Profile {
                            backend: backend.to_string(),
                            ..wemacro_rail("")
                        },
                    ));
                    s.status = status.clone();
                    s.test = test.then(TestRun::default);
                    s.open_editor(Some("p")).expect("p loads");
                    assert_eq!(
                        s.device_search_refusal(Column::Rail, "port"),
                        expected.map(|(key, _)| key),
                        "{case}"
                    );
                    let Some((_, refusal)) = expected else {
                        continue;
                    };
                    assert_eq!(
                        s.device_line(Column::Rail, "port"),
                        None,
                        "{case}: on Auto the lock shows the row's help"
                    );
                    s.set_device_auto(Column::Rail, "port", false);
                    assert_eq!(
                        line(s.device_line(Column::Rail, "port")),
                        Some((refusal.to_string(), false)),
                        "{case}: off Auto the lock says why the button is greyed"
                    );
                    s.press_device_search(Column::Rail, "port");
                    s.set_device_auto(Column::Rail, "port", true);
                    assert!(!s.searching(), "{case}");
                    assert!(
                        gate.calls().is_empty(),
                        "{case}: a locked field lists nothing"
                    );
                    assert_eq!(
                        english(&rail_field(&s, "port").automatic_text()),
                        "Automatic",
                        "{case}"
                    );
                }
            }
        }
    }

    /// The commands a session's stand-in worker received, and the sender of
    /// the events it answers with.
    #[cfg(feature = "capture-wemacro")]
    fn held_rig(s: &mut RigSession) -> (mpsc::Receiver<Command>, mpsc::Sender<Event>) {
        let (commands, sent) = mpsc::channel();
        let (events, inbox) = mpsc::channel();
        s.worker = Some(Worker {
            commands,
            events: Mutex::new(inbox),
            scratch: PathBuf::new(),
            halt: Arc::default(),
        });
        (sent, events)
    }

    #[cfg(feature = "capture-wemacro")]
    fn open_failed(s: &RigSession, test: bool) -> Event {
        Event::OpenFailed {
            failure: OpenFailure {
                outcome: Some(Outcome::DeviceNotFound),
                message: "no device".to_string(),
                driver: None,
            },
            left: Arc::clone(&s.connect_left),
            test,
        }
    }

    /// The stored profile `p` selected, a stand-in worker held by the test,
    /// the session `prepare`d into a state that refuses the listing, and the
    /// editor open on its unlisted Auto field.
    #[cfg(feature = "capture-wemacro")]
    fn refused_session(
        prepare: impl FnOnce(&mut RigSession),
    ) -> (
        TempDir,
        RigSession,
        Gate,
        (mpsc::Receiver<Command>, mpsc::Sender<Event>),
    ) {
        let (config, mut s, gate) = device_session("", found(&[("/dev/ttyUSB0", true)], None));
        s.select("p").expect("p loads");
        let held = held_rig(&mut s);
        prepare(&mut s);
        s.open_editor(Some("p")).expect("p loads");
        assert!(s.device_search_refusal(Column::Rail, "port").is_some());
        assert!(!s.searching() && gate.calls().is_empty());
        (config, s, gate, held)
    }

    /// Applies the events sent, lets the one listing they start run and
    /// answer, and checks it was the only one.
    #[cfg(feature = "capture-wemacro")]
    fn list_once(s: &mut RigSession, gate: &Gate, why: &str) {
        assert!(s.poll(), "{why}: the event is applied");
        assert!(s.searching(), "{why}: the lock lifted, the field is listed");
        wait_until("the relisting", || gate.calls().len() == 1);
        gate.answer(Ok(found(&[("/dev/ttyUSB0", true)], None)));
        wait_for_answer(s);
        assert_eq!(gate.calls().len(), 1, "{why}: exactly one listing");
        assert_eq!(
            english(&rail_field(s, "port").automatic_text()),
            "/dev/ttyUSB0 (automatic)",
            "{why}"
        );
    }

    #[cfg(feature = "capture-wemacro")]
    #[test]
    fn editor_device_lists_auto_once_the_connect_ends() {
        // A connect that fails.
        let (_config, mut s, gate, (_sent, events)) = refused_session(RigSession::connect);
        events.send(open_failed(&s, false)).unwrap();
        list_once(&mut s, &gate, "a failed connect");

        // A connect that ends connected keeps the lock.
        let (_config, mut s, gate, (_sent, events)) = refused_session(RigSession::connect);
        s.status = Some(RigStatus::Connected);
        events
            .send(Event::Moved {
                position_nm: None,
                raised_to_nm: None,
                error: None,
            })
            .unwrap();
        assert!(s.poll());
        assert!(!s.searching() && gate.calls().is_empty());

        // A test that opened the rig ends with the rig closed.
        let (_config, mut s, gate, (_sent, events)) =
            refused_session(|s| s.start_test(ParamValues::new()));
        events.send(open_failed(&s, true)).unwrap();
        list_once(&mut s, &gate, "a test that cannot open the rig");

        let (_config, mut s, gate, (_sent, events)) = refused_session(|s| {
            s.status = Some(RigStatus::Connected);
            s.start_test(ParamValues::new());
        });
        let tested = |outcome| Event::Tested {
            outcome,
            position_nm: None,
        };
        events.send(tested(Outcome::Ok)).unwrap();
        assert!(s.poll());
        assert!(
            !s.searching() && gate.calls().is_empty(),
            "the rig is still connected after the test"
        );
        events.send(Event::Closed).unwrap();
        list_once(&mut s, &gate, "the rig closed after the test");

        // A poll without a new event starts nothing, and neither does one with no worker.
        editor(&mut s).set_found(Column::Rail, "port", None);
        assert!(!s.poll());
        assert!(
            !s.searching(),
            "an idle poll relists nothing, though the field is unlisted"
        );
        let (_config, mut s, gate) = device_session("", found(&[], None));
        s.open_editor(Some("p")).expect("p loads");
        wait_until("the listing at open", || gate.calls().len() == 1);
        s.stop_device_search();
        s.poll();
        assert!(!s.searching(), "a poll with no worker relists nothing");
    }

    #[cfg(feature = "capture-wemacro")]
    #[test]
    fn editor_device_searches_never_overlap() {
        for route in ["auto off then on", "reopen", "press after auto off"] {
            let (_config, mut s, gate) = device_session("", found(&[], None));
            s.open_editor(Some("p")).expect("p loads");
            wait_until("the first listing", || gate.calls().len() == 1);
            gate.ignore_stop();
            match route {
                "auto off then on" => {
                    s.set_device_auto(Column::Rail, "port", false);
                    s.set_device_auto(Column::Rail, "port", true);
                }
                "reopen" => {
                    s.cancel_editor();
                    s.open_editor(Some("p")).expect("p loads");
                }
                _ => {
                    s.set_device_auto(Column::Rail, "port", false);
                    s.press_device_search(Column::Rail, "port");
                }
            }
            assert!(s.searching(), "{route}: the new search is the running one");
            assert!(s.device_searching(Column::Rail, "port"), "{route}");
            // The old call has not ended, so the new one must not have begun.
            thread::sleep(Duration::from_millis(100));
            assert_eq!(gate.calls().len(), 1, "{route}: the new search waits");
            let stale = found(&[("/dev/stale", true)], None);
            gate.answer(Ok(stale));
            wait_until("the second lister call", || gate.calls().len() == 2);
            s.poll();
            assert!(s.searching(), "{route}: the stopped answer is dropped");
            let fresh = found(&[("/dev/fresh", true)], None);
            gate.answer(Ok(fresh.clone()));
            wait_for_answer(&mut s);
            assert_eq!(gate.peak(), 1, "{route}: no two calls together");
            assert_eq!(rail_field(&s, "port").found(), Some(&Ok(fresh)), "{route}");
        }
    }

    #[cfg(feature = "capture-simulator")]
    #[test]
    fn editor_device_simulated_scenarios_answer_as_their_names_say() {
        let ask = |scenario: &str, stop: bool| {
            let lister = simulated_devices(scenario).expect("a known scenario");
            lister("wemacro", "port", &AtomicBool::new(stop))
        };
        let one = ask("one", false).expect("one lists");
        assert_eq!(one.devices.len(), 1);
        assert!(one.devices[0].automatic && one.reason.is_none());
        assert!(one.devices[0].detail.starts_with("0403:6001"), "an FT232R");

        let several = ask("several", false).expect("several lists");
        assert_eq!(several.devices.len(), 2);
        assert!(several.devices.iter().all(|device| !device.automatic));
        let reason = several.reason.expect("no automatic device has a reason");
        assert!(
            reason.starts_with("several controllers found ("),
            "{reason}"
        );

        let many = ask("many", false).expect("many lists");
        assert_eq!(many.devices.len(), 30);
        assert!(many.devices.iter().all(|device| !device.automatic));
        assert_eq!(
            many.devices
                .first()
                .map(|d| (d.value.as_str(), d.detail.as_str())),
            Some(("AA:BB:CC:DD:EE:01", "Peripheral 1"))
        );
        assert_eq!(
            many.devices.last().map(|d| d.value.as_str()),
            Some("AA:BB:CC:DD:EE:1E")
        );
        assert!(many.reason.is_some());

        let none = ask("none", false).expect("none lists");
        assert!(none.devices.is_empty());
        let reason = none.reason.expect("no automatic device has a reason");
        assert!(
            reason.starts_with("no WeMacro controller found"),
            "{reason}"
        );

        assert!(matches!(
            ask("error", false),
            Err(OpenError::Settings { .. })
        ));
        assert!(simulated_devices("nonesuch").is_none());

        let slow = |wait, stop| slow_devices(wait)("wemacro", "device", &AtomicBool::new(stop));
        let waited = slow(Duration::ZERO, false).expect("the slow listing answers");
        assert_eq!(waited.devices.len(), 2);
        let stopped = slow(Duration::from_secs(10), true).expect("a stop is not an error");
        assert!(stopped.devices.is_empty());
        let reason = stopped.reason.expect("a stopped search says so");
        assert!(reason.contains("stopped"), "{reason}");
    }

    #[cfg(feature = "capture-simulator")]
    mod connected {
        use std::thread::ThreadId;

        use super::*;

        fn simulator(extra: &str) -> Profile {
            let frames =
                Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/mantis-64/frames");
            Profile {
                backend: "simulator".to_string(),
                backend_settings: toml::from_str(&format!(
                    "frames = {:?}\n{extra}",
                    frames.display().to_string()
                ))
                .expect("test settings are TOML"),
                trigger: None,
                frames: None,
                mechanics: ParamValues::new(),
            }
        }

        fn settle(s: &mut RigSession) {
            let deadline = Instant::now() + Duration::from_secs(60);
            while s.busy() {
                s.poll();
                assert!(
                    Instant::now() < deadline,
                    "waited a minute for the rig worker"
                );
                thread::sleep(Duration::from_millis(10));
            }
        }

        fn connected(s: &mut RigSession, name: &str) {
            s.select(name).expect("the profile loads");
            s.connect();
            settle(s);
            assert_eq!(s.status(), RigStatus::Connected);
        }

        #[test]
        fn a_lost_device_keeps_the_sweep_s_error_and_drops_its_result() {
            let (_config, mut s) = session(&[]);
            s.status = Some(RigStatus::Failed {
                cause: FailureCause::Outcome(Outcome::DeviceNotResponding),
                message: "no answer".into(),
            });
            s.sweep = Sweep {
                state: SweepState::Failed(Text::plain("no answer")),
                done: 2,
                total: 8,
                scored: 0,
                report: Some(SearchReport {
                    visits: Vec::new(),
                    range: Ok((0, 1)),
                }),
            };
            s.apply(Event::Closed);
            assert_eq!(s.sweep.state, SweepState::Failed(Text::plain("no answer")));
            assert_eq!((s.sweep.done, s.sweep.total), (2, 8));
            assert!(s.sweep.report.is_none());
        }

        #[test]
        fn travel_reported_follows_the_connected_axis() {
            let (_config, mut s) = session(&[
                ("sim", simulator("")),
                ("sim-notravel", simulator("report_travel = false")),
            ]);
            s.select("sim").expect("sim loads");
            assert_eq!(s.travel_reported(), None);
            connected(&mut s, "sim");
            assert_eq!(s.travel_reported(), Some(true));
            s.disconnect();
            settle(&mut s);
            assert_eq!(s.travel_reported(), None);
            connected(&mut s, "sim-notravel");
            assert_eq!(s.travel_reported(), Some(false));
        }

        #[test]
        fn a_save_without_a_change_keeps_a_connected_rig_open() {
            let (_config, mut s) = session(&[("sim", simulator(""))]);
            connected(&mut s, "sim");
            s.open_editor(Some("sim")).expect("sim loads");
            assert!(s.save_editor());
            assert!(!s.busy(), "Save sends the rig no command");
            assert_eq!(s.status(), RigStatus::Connected);
        }

        #[test]
        fn a_rail_value_change_disconnects_on_save() {
            let (_config, mut s) = session(&[("sim", simulator(""))]);
            connected(&mut s, "sim");
            s.open_editor(Some("sim")).expect("sim loads");
            editor(&mut s).edit_field(Column::Rail, "jog_step_um", "40");
            assert!(s.save_editor());
            assert!(s.busy(), "the rig is told to close");
            settle(&mut s);
            assert_eq!(s.status(), RigStatus::NotConnected);
            assert_eq!(s.selected_name(), Some("sim"), "the profile stays chosen");
        }

        /// Opens the editor of `name`, whose rail setting `report_travel` is set
        /// to `false`.
        fn turn_travel_off(s: &mut RigSession, name: &str) {
            s.open_editor(Some(name)).expect("the profile loads");
            editor(s).add_row(Column::Rail);
            editor(s).edit_row(Column::Rail, 0, "report_travel", "false");
        }

        #[test]
        fn a_rail_settings_change_disconnects_on_save() {
            let (_config, mut s) = session(&[("sim", simulator(""))]);
            connected(&mut s, "sim");
            turn_travel_off(&mut s, "sim");
            assert!(s.save_editor());
            assert!(s.busy(), "the rig is told to close");
            settle(&mut s);
            assert_eq!(s.status(), RigStatus::NotConnected);
            assert_eq!(s.selected_name(), Some("sim"), "the profile stays chosen");
        }

        #[test]
        fn a_name_only_save_keeps_the_rig_connected_and_the_run_bound() {
            let (config, mut s) = session(&[("sim", simulator(""))]);
            connected(&mut s, "sim");
            s.capture.message = Some(Text::plain("an earlier run"));
            s.open_editor(Some("sim")).expect("sim loads");
            editor(&mut s).edit_name("renamed");
            assert!(s.save_editor());
            assert!(!s.busy(), "Save sends the rig no command");
            assert_eq!(s.status(), RigStatus::Connected);
            assert_eq!(s.selected_name(), Some("renamed"));
            assert_eq!(s.capture.message, Some(Text::plain("an earlier run")));
            assert_eq!(profile::list(&dir(&config)).unwrap(), ["renamed"]);
        }

        #[test]
        fn an_every_rail_change_is_refused_during_a_capture() {
            let (_config, mut s) = session(&[("sim", simulator(""))]);
            connected(&mut s, "sim");
            s.capture_control = Some(Arc::new(RunControl::over(Vec::new())));
            s.open_editor(Some("sim")).expect("sim loads");
            editor(&mut s).edit_field(Column::Rail, "prerun_mm", "1");
            let reason = worded(s.save_refusal());
            assert_eq!(
                reason.as_deref(),
                Some("Capture running. Changes apply after it.")
            );
            assert_eq!(
                s.select("sim").map_err(|why| english(&why)),
                Err("A capture is running.".to_string())
            );
            assert!(!s.save_editor());
            assert_eq!(s.status(), RigStatus::Connected);
            s.capture_control = None;
        }

        #[test]
        fn a_connection_change_or_a_rename_is_refused_during_a_capture() {
            let (config, mut s) = session(&[("sim", simulator(""))]);
            connected(&mut s, "sim");
            s.capture_control = Some(Arc::new(RunControl::over(Vec::new())));
            turn_travel_off(&mut s, "sim");
            let reason = worded(s.save_refusal());
            assert_eq!(
                reason.as_deref(),
                Some("Capture running. Changes apply after it.")
            );
            assert!(!s.save_editor());
            editor(&mut s).remove_field(Column::Rail, "report_travel");
            assert_eq!(s.save_refusal(), None);
            editor(&mut s).edit_name("renamed");
            let reason = worded(s.save_refusal());
            assert_eq!(
                reason.as_deref(),
                Some("Capture running. Save under the same name.")
            );
            assert!(!s.save_editor());
            assert_eq!(profile::list(&dir(&config)).unwrap(), ["sim"]);
            assert_eq!(s.status(), RigStatus::Connected);
            s.capture_control = None;
        }

        #[test]
        fn delete_of_the_connected_profile_closes_the_rig_first() {
            let (config, mut s) = session(&[("sim", simulator(""))]);
            connected(&mut s, "sim");
            s.open_editor(Some("sim")).expect("sim loads");
            assert!(s.delete_profile());
            assert!(s.busy(), "the rig is told to close");
            settle(&mut s);
            assert_eq!(s.status(), RigStatus::NoneChosen);
            assert!(profile::list(&dir(&config)).unwrap().is_empty());
        }

        const MM: i64 = 1_000_000;

        #[test]
        fn a_connection_test_reads_the_position_back() {
            let (_config, mut s) = session(&[("sim", simulator(""))]);
            connected(&mut s, "sim");
            let read = s
                .position_nm()
                .expect("the position is read after the open");
            s.position_nm = Some(read + MM);
            s.start_test(ParamValues::new());
            settle(&mut s);
            assert_eq!(s.position_nm(), Some(read));
        }

        #[test]
        fn a_jog_reads_the_position_back_after_the_move() {
            let (_config, mut s) = session(&[("sim", simulator(""))]);
            connected(&mut s, "sim");
            let start = s
                .position_nm()
                .expect("the position is read after the open");
            s.jog(2, 250_000);
            assert!(s.moving());
            settle(&mut s);
            assert!(!s.moving());
            assert_eq!(s.position_nm(), Some(start + 500_000));
            assert_eq!(s.last_move(), &MoveReport::default());
        }

        #[test]
        fn a_step_below_the_minimum_is_raised_and_reported() {
            let (_config, mut s) = session(&[("sim", simulator(""))]);
            connected(&mut s, "sim");
            let start = s.position_nm().unwrap();
            s.jog(1, 500);
            settle(&mut s);
            assert_eq!(s.position_nm(), Some(start + 1000));
            assert_eq!(s.last_move().raised_to_nm, Some(1000));
        }

        #[test]
        fn a_jog_past_the_travel_keeps_the_position_and_the_rig() {
            let (_config, mut s) = session(&[("sim", simulator(""))]);
            connected(&mut s, "sim");
            s.go_to(0);
            settle(&mut s);
            s.jog(-101, 100_000);
            settle(&mut s);
            assert_eq!(s.position_nm(), Some(0));
            assert_eq!(
                s.last_move().error,
                Some(JogError::OutOfTravel {
                    target_nm: -10_100_000,
                    lo_nm: -10 * MM,
                    hi_nm: 100 * MM,
                })
            );
            assert_eq!(s.status(), RigStatus::Connected);
        }

        #[test]
        fn stop_ends_a_go_to_between_start_and_target_and_keeps_the_rig() {
            let (_config, mut s) = session(&[("sim", simulator(""))]);
            connected(&mut s, "sim");
            let start = s.position_nm().unwrap();
            s.go_to(90 * MM);
            thread::sleep(Duration::from_millis(200));
            s.poll();
            assert!(s.moving(), "a 90 mm move at 20 mm/s is still running");
            assert_eq!(
                s.position_nm(),
                Some(start),
                "the start position stays while moving"
            );
            s.stop_motion();
            settle(&mut s);
            let stopped = s.position_nm().expect("the position is read after a stop");
            assert!(start < stopped && stopped < 90 * MM, "{stopped}");
            assert_eq!(
                s.last_move(),
                &MoveReport::default(),
                "a stop is no failure"
            );
            assert_eq!(s.status(), RigStatus::Connected);
        }

        #[test]
        fn a_device_that_stops_answering_fails_the_rig_after_a_jog() {
            let (_config, mut s) =
                session(&[("sim", simulator("fault = \"device-not-responding\""))]);
            connected(&mut s, "sim");
            s.jog(1, 100_000);
            settle(&mut s);
            assert!(matches!(
                s.status(),
                RigStatus::Failed {
                    cause: FailureCause::Outcome(Outcome::DeviceNotResponding),
                    ..
                }
            ));
            assert_eq!(s.position_nm(), None);
            assert!(!s.moving());
        }

        /// How long a [`SlowDrop`] takes to let go.
        const DROP_TAKES: Duration = Duration::from_millis(300);
        /// Longer than a call on the window's thread may take, shorter than
        /// [`DROP_TAKES`].
        const BLOCKED: Duration = Duration::from_millis(250);

        /// An axis whose drop takes [`DROP_TAKES`], then notes the thread it
        /// ran on; the note is made only once the drop has ended.
        struct SlowDrop {
            inner: Arc<dyn Axis>,
            dropped_on: Arc<Mutex<Option<String>>>,
        }

        impl Drop for SlowDrop {
            fn drop(&mut self) {
                thread::sleep(DROP_TAKES);
                *self.dropped_on.lock().unwrap() =
                    Some(thread::current().name().unwrap_or_default().to_string());
            }
        }

        impl Axis for SlowDrop {
            fn capabilities(&self) -> AxisCapabilities {
                self.inner.capabilities()
            }

            fn move_to(&self, target_nm: i64) -> Result<(), CaptureError> {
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
        fn the_session_s_handle_is_released_on_the_worker_before_the_next_connect() {
            for case in ["disconnect", "lost device"] {
                let (_config, mut s) = session(&[("sim", simulator(""))]);
                connected(&mut s, "sim");
                let dropped_on = Arc::new(Mutex::new(None));
                s.axis_handle = Some(Arc::new(SlowDrop {
                    inner: s.axis_handle.take().expect("the rig is connected"),
                    dropped_on: Arc::clone(&dropped_on),
                }));
                let began = Instant::now();
                if case == "disconnect" {
                    s.disconnect();
                } else {
                    let gone = CaptureError::new(ErrorKind::NotConnected, "gone");
                    assert!(s.close_lost_device(&gone));
                }
                s.connect();
                let sent = began.elapsed();
                assert!(
                    sent < BLOCKED,
                    "{case}: the close and the connect took {sent:?}"
                );

                // Polls until `Opened` is applied; the drop must have ended by then.
                let deadline = Instant::now() + Duration::from_secs(60);
                let mut longest_poll = Duration::ZERO;
                while s.status() != RigStatus::Connected {
                    let began = Instant::now();
                    s.poll();
                    longest_poll = longest_poll.max(began.elapsed());
                    assert!(
                        Instant::now() < deadline,
                        "{case}: no connection in a minute"
                    );
                    thread::sleep(Duration::from_millis(5));
                }
                assert_eq!(
                    dropped_on.lock().unwrap().as_deref(),
                    Some("rig"),
                    "{case}: the handle had ended on the rig worker's thread when Opened was applied"
                );
                assert!(
                    longest_poll < BLOCKED,
                    "{case}: a poll on the window's thread took {longest_poll:?}"
                );
                settle(&mut s);
            }
        }

        /// An axis that notes each stop it receives and passes the calls on.
        struct SpyAxis {
            inner: Arc<dyn Axis>,
            /// The open rig's folder; closing the rig removes it.
            scratch: PathBuf,
            refuses_stop: bool,
            /// Per stop: the calling thread, and whether the rig was still open.
            stops: Mutex<Vec<(ThreadId, bool)>>,
        }

        impl SpyAxis {
            fn stops(&self) -> Vec<(ThreadId, bool)> {
                self.stops.lock().unwrap().clone()
            }
        }

        impl Axis for SpyAxis {
            fn capabilities(&self) -> AxisCapabilities {
                self.inner.capabilities()
            }

            fn move_to(&self, target_nm: i64) -> Result<(), CaptureError> {
                self.inner.move_to(target_nm)
            }

            fn position(&self) -> Result<i64, CaptureError> {
                self.inner.position()
            }

            fn stop(&self) -> Result<(), CaptureError> {
                let stop = (thread::current().id(), self.scratch.exists());
                self.stops.lock().unwrap().push(stop);
                if self.refuses_stop {
                    return Err(CaptureError::new(ErrorKind::Timeout, "no answer"));
                }
                self.inner.stop()
            }
        }

        fn scratch(s: &RigSession) -> PathBuf {
            s.worker.as_ref().expect("a worker runs").scratch.clone()
        }

        /// Puts a [`SpyAxis`] in place of the connected session's stop handle.
        fn spy(s: &mut RigSession, refuses_stop: bool) -> Arc<SpyAxis> {
            let spy = Arc::new(SpyAxis {
                inner: s.axis_handle.take().expect("the rig is connected"),
                scratch: scratch(s),
                refuses_stop,
                stops: Mutex::default(),
            });
            s.axis_handle = Some(Arc::clone(&spy) as Arc<dyn Axis>);
            spy
        }

        /// Connects `sim` and starts a 90 mm go-to that still runs on return;
        /// gives the start position and the axis.
        fn long_go_to(s: &mut RigSession) -> (i64, Arc<dyn Axis>) {
            connected(s, "sim");
            let start = s.position_nm().expect("the position is read");
            s.go_to(90 * MM);
            thread::sleep(Duration::from_millis(200));
            s.poll();
            assert!(s.moving(), "a 90 mm move at 20 mm/s is still running");
            (start, s.axis_handle.clone().expect("the rig is connected"))
        }

        /// The position `axis` reads, which must hold for 200 ms.
        fn at_rest(axis: &dyn Axis) -> i64 {
            let first = axis.position().expect("the position is read");
            thread::sleep(Duration::from_millis(200));
            assert_eq!(axis.position().ok(), Some(first), "the axis still moves");
            first
        }

        #[test]
        fn shutdown_stops_a_running_go_to() {
            let (_config, mut s) = session(&[("sim", simulator(""))]);
            let (start, axis) = long_go_to(&mut s);
            s.shutdown();
            let stopped = at_rest(&*axis);
            assert!(start < stopped && stopped < 90 * MM, "{stopped}");
            assert_eq!(s.status(), RigStatus::NotConnected);
            assert!(!s.moving() && !s.busy());
        }

        #[test]
        fn dropping_a_session_stops_a_running_go_to() {
            let (_config, mut s) = session(&[("sim", simulator(""))]);
            let (start, axis) = long_go_to(&mut s);
            drop(s);
            let stopped = at_rest(&*axis);
            assert!(start < stopped && stopped < 90 * MM, "{stopped}");
        }

        #[test]
        fn a_stop_that_reaches_the_rail_before_the_move_still_halts_it() {
            let (_config, mut s) = session(&[("sim", simulator(""))]);
            connected(&mut s, "sim");
            let axis = s.axis_handle.clone().expect("the rig is connected");
            // A stop the rail never acts on: what a stop on a resting axis does.
            let _spy = spy(&mut s, true);
            s.go_to(90 * MM);
            s.stop_motion();
            settle(&mut s);
            let stopped = at_rest(&*axis);
            assert!(stopped < 90 * MM, "the whole move ran, to {stopped} nm");
        }

        #[test]
        fn shutdown_stops_a_running_sweep() {
            let (_config, mut s) = session(&[("sim", simulator(""))]);
            connected(&mut s, "sim");
            let axis = s.axis_handle.clone().expect("the rig is connected");
            s.search(0, 90 * MM, MM, ParamValues::new());
            let deadline = Instant::now() + Duration::from_secs(60);
            while s.sweep.done == 0 {
                assert!(Instant::now() < deadline, "no shot in a minute");
                thread::sleep(Duration::from_millis(10));
                s.poll();
            }
            assert!(s.sweeping());
            s.shutdown();
            assert!(!s.sweeping());
            let stopped = at_rest(&*axis);
            assert!(stopped < 90 * MM, "{stopped}");
            assert_eq!(s.status(), RigStatus::NotConnected);
        }

        #[test]
        fn shutdown_stops_a_running_connection_test() {
            // Slow device calls keep the test in its first move.
            let (_config, mut s) = session(&[("sim", simulator("command_latency_ms = 500"))]);
            connected(&mut s, "sim");
            let scratch = scratch(&s);
            let axis = spy(&mut s, false);
            s.start_test(ParamValues::new());
            thread::sleep(Duration::from_millis(100));
            s.poll();
            assert!(s.test().is_some_and(TestRun::running));
            s.shutdown();
            assert_eq!(axis.stops(), [(thread::current().id(), true)]);
            assert_eq!(s.status(), RigStatus::NotConnected);
            assert!(!scratch.exists());
        }

        #[test]
        fn shutdown_during_a_connection_test_sends_no_return_move() {
            // Slow device calls keep the test in its trigger after the move.
            let (_config, mut s) = session(&[("sim", simulator("command_latency_ms = 500"))]);
            connected(&mut s, "sim");
            let start = s.position_nm().expect("the position is read");
            let axis = s.axis_handle.clone().expect("the rig is connected");
            s.start_test(ParamValues::new());
            let deadline = Instant::now() + Duration::from_secs(60);
            while !s
                .test()
                .is_some_and(|t| t.steps.iter().any(|step| step.name == "read-back"))
            {
                assert!(Instant::now() < deadline, "no read-back in a minute");
                thread::sleep(Duration::from_millis(10));
                s.poll();
            }
            s.shutdown();
            assert_eq!(at_rest(&*axis), start + MM, "the test's 1 mm move stays");
            assert_eq!(s.status(), RigStatus::NotConnected);
        }

        /// The connection test's step `name`, if it reported one.
        fn step<'a>(s: &'a RigSession, name: &str) -> Option<&'a StepStatus> {
            let test = s.test().expect("a test ran");
            let step = test.steps.iter().find(|step| step.name == name);
            step.map(|step| &step.status)
        }

        /// A go-to and a connection test on the open rig both move it.
        fn both_move(s: &mut RigSession) {
            s.go_to(0);
            settle(s);
            assert_eq!(s.position_nm(), Some(0), "a later go-to moves");
            s.start_test(ParamValues::new());
            settle(s);
            for name in ["move", "return"] {
                let status = step(s, name);
                assert!(matches!(status, Some(StepStatus::Passed(_))), "{name}");
            }
        }

        #[test]
        fn stop_test_during_a_connection_test_sends_no_return_move() {
            // Slow device calls keep the test in its trigger after the move.
            let (_config, mut s) = session(&[("sim", simulator("command_latency_ms = 500"))]);
            connected(&mut s, "sim");
            let start = s.position_nm().expect("the position is read");
            let axis = s.axis_handle.clone().expect("the rig is connected");
            s.start_test(ParamValues::new());
            let deadline = Instant::now() + Duration::from_secs(60);
            while !s
                .test()
                .is_some_and(|t| t.steps.iter().any(|step| step.name == "read-back"))
            {
                assert!(Instant::now() < deadline, "no read-back in a minute");
                thread::sleep(Duration::from_millis(10));
                s.poll();
            }
            s.stop_test();
            settle(&mut s);
            assert_eq!(step(&s, "return"), None);
            assert_eq!(at_rest(&*axis), start + MM, "the test's 1 mm move stays");
            assert_eq!(s.status(), RigStatus::Connected);
            both_move(&mut s);
        }

        #[test]
        fn stop_test_on_a_queued_test_commands_no_move() {
            let (_config, mut s) = session(&[("sim", simulator("command_latency_ms = 500"))]);
            connected(&mut s, "sim");
            let start = s.position_nm().expect("the position is read");
            let axis = s.axis_handle.clone().expect("the rig is connected");
            s.jog(1, 100_000);
            s.start_test(ParamValues::new());
            s.stop_test();
            settle(&mut s);
            assert!(matches!(
                step(&s, "move"),
                Some(StepStatus::Failed { detail, .. }) if detail.contains("the test was stopped")
            ));
            assert_eq!(step(&s, "return"), None);
            assert_eq!(s.test().and_then(|t| t.outcome), Some(Outcome::Stopped));
            assert!(at_rest(&*axis) <= start + 100_000);
            assert_eq!(s.status(), RigStatus::Connected);
            both_move(&mut s);
        }

        /// Puts a worker in `s` that answers nothing; gives the commands sent
        /// to it.
        fn stand_in(s: &mut RigSession) -> mpsc::Receiver<Command> {
            let (commands, sent) = mpsc::channel();
            s.worker = Some(Worker {
                commands,
                events: Mutex::new(mpsc::channel().1),
                scratch: PathBuf::new(),
                halt: Arc::default(),
            });
            sent
        }

        /// A refusal of a driver waiting for confirmation.
        fn unconfirmed_driver() -> OpenFailure {
            OpenFailure::from_error(&OpenError::UnconfirmedDriver {
                path: PathBuf::from("driver"),
                hash: "hash".to_string(),
            })
        }

        /// Confirms a driver `s` holds as waiting for confirmation.
        fn confirm_pending_driver(s: &mut RigSession) {
            s.status = Some(RigStatus::DriverUnconfirmed {
                path: PathBuf::from("driver"),
                hash: "hash".to_string(),
            });
            s.confirm_driver();
        }

        fn no_device() -> OpenFailure {
            OpenFailure {
                outcome: Some(Outcome::DeviceNotFound),
                message: "no device".to_string(),
                driver: None,
            }
        }

        /// Runs a worker over `commands` to its end; gives its answers, each
        /// shown to `see` as it leaves the worker.
        fn answers(
            commands: impl IntoIterator<Item = Command>,
            halted: bool,
            see: impl Fn(&Event),
        ) -> Vec<Event> {
            let (sender, inbox) = mpsc::channel();
            for command in commands {
                assert!(sender.send(command).is_ok(), "the inbox is open");
            }
            drop(sender);
            let out = tempfile::tempdir().unwrap();
            let seen = std::cell::RefCell::new(Vec::new());
            run(
                None,
                out.path(),
                &AtomicBool::new(halted),
                &inbox,
                &|event| {
                    see(&event);
                    seen.borrow_mut().push(event);
                },
            );
            seen.into_inner()
        }

        /// The flag of a command that opens a rig.
        fn left_of(command: &Command) -> Arc<AtomicBool> {
            match command {
                Command::Open { left, .. }
                | Command::Test { left, .. }
                | Command::Confirm { left, .. } => Arc::clone(left),
                _ => panic!("the command opens no rig"),
            }
        }

        #[test]
        fn no_test_starts_while_a_connect_opens() {
            let out = tempfile::tempdir().unwrap();
            let rig = open(&simulator(""), None, out.path()).expect("the simulator opens");
            type Start = fn(&mut RigSession);
            let starts: [(&str, Start); 2] = [
                ("connect", RigSession::connect),
                ("driver confirmation", confirm_pending_driver),
            ];
            for (case, start) in starts {
                for opens in [true, false] {
                    let (_config, mut s) = session(&[("sim", simulator(""))]);
                    s.select("sim").expect("the profile loads");
                    let sent = stand_in(&mut s);
                    start(&mut s);
                    assert_eq!(sent.try_iter().count(), 1, "{case}");

                    s.start_test(ParamValues::new());
                    assert!(s.test().is_none() && !s.testing(), "{case}");
                    assert!(sent.try_recv().is_err(), "{case}: a test is queued");

                    let left = Arc::clone(&s.connect_left);
                    s.apply(if opens {
                        Event::opened(&rig, left, false)
                    } else {
                        Event::OpenFailed {
                            failure: no_device(),
                            left,
                            test: false,
                        }
                    });
                    s.start_test(ParamValues::new());
                    assert!(s.testing(), "{case}, opens: {opens}");
                    let next = sent.try_recv();
                    assert!(matches!(next, Ok(Command::Test { .. })), "{case}");
                }
            }
        }

        #[test]
        fn a_plain_connect_answer_never_ends_a_test() {
            let out = tempfile::tempdir().unwrap();
            let rig = open(&simulator(""), None, out.path()).expect("the simulator opens");
            let failed = |failure, left: &Arc<AtomicBool>, test| Event::OpenFailed {
                failure,
                left: Arc::clone(left),
                test,
            };
            let running_test = || {
                let (config, mut s) = session(&[("sim", simulator(""))]);
                s.select("sim").expect("the profile loads");
                let sent = stand_in(&mut s);
                s.start_test(ParamValues::new());
                s.apply(Event::Step(Step {
                    name: "capabilities",
                    status: StepStatus::Passed("read".to_string()),
                }));
                (config, s, sent)
            };

            let (_config, mut s, _sent) = running_test();
            let steps = s.test().expect("a test runs").steps.clone();
            // Plain connects queued beside the test, each owed one answer.
            s.pending = 7;
            for raised in [true, false] {
                let left = Arc::new(AtomicBool::new(raised));
                let answers = [
                    ("refused", failed(no_device(), &left, false)),
                    ("driver", failed(unconfirmed_driver(), &left, false)),
                    ("opened", Event::opened(&rig, Arc::clone(&left), false)),
                ];
                for (case, answer) in answers {
                    let pending = s.pending;
                    s.apply(answer);
                    assert!(s.testing(), "{case}, left: {raised}");
                    let after = &s.test().expect("the test is kept").steps;
                    assert_eq!(after, &steps, "{case}, left: {raised}");
                    assert_eq!(s.pending, pending - 1, "{case}, left: {raised}");
                }
            }

            let (_config, mut s, _sent) = running_test();
            let left = Arc::clone(&s.connect_left);
            s.apply(failed(no_device(), &left, true));
            let test = s.test().expect("the ended test stays");
            assert_eq!(test.outcome, Some(Outcome::DeviceNotFound));
            assert_eq!(test.steps.last().map(|step| step.name), Some("connect"));
            assert!(!s.busy(), "a failed connect is the test's only answer");

            let (_config, mut s, _sent) = running_test();
            let left = Arc::clone(&s.connect_left);
            s.apply(Event::opened(&rig, left, true));
            assert!(s.testing());
            assert_eq!(s.pending, 1, "the test's end is still owed");
        }

        #[test]
        fn choosing_a_profile_while_connecting_leaves_no_old_rig() {
            type Start = fn(&mut RigSession);
            let starts: [(&str, Start); 2] = [
                ("connect", RigSession::connect),
                ("test", |s| s.start_test(ParamValues::new())),
            ];
            let profiles = || [("sim", simulator("")), ("spare", simulator(""))];
            // A session whose `sim` has `start`ed against a stand-in worker.
            let opening = |start: Start| {
                let (config, mut s) = session(&profiles());
                s.select("sim").expect("the profile loads");
                let sent = stand_in(&mut s);
                start(&mut s);
                (config, s, sent)
            };
            let leave = |s: &mut RigSession| s.select("spare").expect("the profile loads");
            // Applies each answer; the left rig never shows.
            let apply_all = |s: &mut RigSession, events: Vec<Event>, case: &str| {
                for event in events {
                    s.apply(event);
                    assert_ne!(s.status(), RigStatus::Connected, "{case}");
                }
            };
            let assert_left = |s: &RigSession, case: &str| {
                assert_eq!(s.status(), RigStatus::NotConnected, "{case}");
                assert!(s.axis_handle.is_none() && !s.busy(), "{case}");
                if let Some(test) = s.test() {
                    assert_eq!(test.outcome, Some(Outcome::Stopped), "{case}");
                    assert!(test.steps.is_empty(), "{case}: {:?}", test.steps);
                }
            };

            // Still queued: the worker answers without opening.
            for (case, start) in starts {
                let (_config, mut s, sent) = opening(start);
                leave(&mut s);
                let events = answers(sent.try_iter(), false, |_| {});
                let opened = events.iter().any(|e| matches!(e, Event::Opened { .. }));
                assert!(!opened, "queued {case}");
                assert!(matches!(events.last(), Some(Event::Closed)), "{case}");
                apply_all(&mut s, events, case);
                assert_left(&s, case);
                assert_eq!(s.test().is_some(), case == "test");
            }

            // Left while opening: the rig opens, nothing moves, and it closes.
            for (case, start) in starts {
                let (_config, mut s, sent) = opening(start);
                let command = sent.try_recv().expect("a connect is sent");
                let left = left_of(&command);
                let mut events = answers([command], false, |event| {
                    if matches!(event, Event::Opened { .. }) {
                        left.store(true, Ordering::SeqCst);
                    }
                });
                let Some(Event::Opened { axis, .. }) = events.first() else {
                    panic!("{case}: the rig opens");
                };
                let axis = Arc::clone(axis);
                let start_nm = axis.position().expect("the position is read");
                leave(&mut s);
                let jog_moves_nothing = |s: &mut RigSession| {
                    s.jog(1, 100_000);
                    s.go_to(0);
                    assert!(!s.moving(), "{case}");
                };
                jog_moves_nothing(&mut s);
                events.extend(answers(sent.try_iter(), false, |_| {}));
                apply_all(&mut s, events, case);
                jog_moves_nothing(&mut s);
                assert!(sent.try_recv().is_err(), "{case}: a move is queued");
                assert_left(&s, case);
                assert_eq!(at_rest(&*axis), start_nm, "{case}");
            }

            // Left once the test runs: a rig it opened itself gets no move, one
            // that was open before runs the test to its end.
            for opened_by_test in [true, false] {
                let (_config, mut s, sent) = opening(|s| s.start_test(ParamValues::new()));
                let test = sent.try_recv().expect("a test is sent");
                let left = left_of(&test);
                let open = (!opened_by_test).then(|| Command::Open {
                    profile: simulator(""),
                    left: Arc::clone(&left),
                });
                let events = answers(open.into_iter().chain([test]), false, |event| {
                    if matches!(event, Event::Step(_)) {
                        left.store(true, Ordering::SeqCst);
                    }
                });
                let Some(Event::Opened { axis, .. }) = events.first() else {
                    panic!("the rig opens");
                };
                let axis = Arc::clone(axis);
                let returned = events
                    .iter()
                    .any(|e| matches!(e, Event::Step(step) if step.name == "return"));
                assert_eq!(returned, !opened_by_test);
                let ended = events.iter().find_map(|e| match e {
                    Event::Tested {
                        outcome,
                        position_nm,
                    } => Some((*outcome, *position_nm)),
                    _ => None,
                });
                let start_nm = axis.position().ok();
                let outcome = if opened_by_test {
                    Outcome::Stopped
                } else {
                    Outcome::Ok
                };
                assert_eq!(ended, Some((outcome, start_nm)), "{opened_by_test}");
                if opened_by_test {
                    let moved = events.iter().any(|e| {
                        matches!(e, Event::Step(step) if step.name == "move"
                            && matches!(step.status, StepStatus::Passed(_)))
                    });
                    assert!(!moved, "the left rig moved");
                    leave(&mut s);
                    apply_all(&mut s, events, "left as the test runs");
                    apply_all(&mut s, answers(sent.try_iter(), false, |_| {}), "close");
                    assert_eq!(s.status(), RigStatus::NotConnected);
                    assert!(s.axis_handle.is_none() && !s.busy() && !s.testing());
                }
            }

            // A left profile's refusal marks nothing on the chosen one.
            for (case, start) in starts {
                for failure in [no_device(), unconfirmed_driver()] {
                    let (_config, mut s, sent) = opening(start);
                    let left = left_of(&sent.try_recv().expect("a connect is sent"));
                    leave(&mut s);
                    let test = case == "test";
                    let refused = Event::OpenFailed {
                        failure: failure.clone(),
                        left,
                        test,
                    };
                    apply_all(&mut s, vec![refused, Event::Closed], case);
                    assert_eq!(s.status(), RigStatus::NotConnected, "{case}");
                    assert!(!s.busy() && !s.testing(), "{case}: {failure:?}");
                    assert_eq!(s.test().is_some(), test, "{case}: {failure:?}");
                }
            }
            let (_config, mut s, sent) = opening(confirm_pending_driver);
            let left = left_of(&sent.try_recv().expect("the confirmation is sent"));
            leave(&mut s);
            let refused = Event::OpenFailed {
                failure: unconfirmed_driver(),
                left,
                test: false,
            };
            apply_all(&mut s, vec![refused, Event::Closed], "confirmation");
            assert_left(&s, "confirmation");

            // Every connect sent for the left profile is cancelled.
            let (_config, mut s, sent) = opening(|s| {
                s.connect();
                s.connect();
            });
            leave(&mut s);
            let events = answers(sent.try_iter(), false, |_| {});
            apply_all(&mut s, events, "two connects");
            assert_left(&s, "two connects");

            // A disconnect answered ahead of a test's own connect clears the
            // status; leaving still closes what the test opens.
            let (_config, mut s, sent) = opening(|s| {
                s.status = Some(RigStatus::Connected);
                s.disconnect();
                s.start_test(ParamValues::new());
            });
            s.apply(Event::Closed);
            leave(&mut s);
            let last = sent.try_iter().last();
            assert!(matches!(last, Some(Command::Close(_))), "disconnect, test");

            // End to end, on a worker that answers slowly.
            let slow = simulator("command_latency_ms = 500");
            let (_config, mut s) = session(&[("sim", slow), ("spare", simulator(""))]);
            s.select("sim").expect("the profile loads");
            s.connect();
            let scratch = scratch(&s);
            leave(&mut s);
            let deadline = Instant::now() + Duration::from_secs(60);
            while s.busy() {
                s.poll();
                assert_ne!(s.status(), RigStatus::Connected, "end to end");
                assert!(Instant::now() < deadline, "no answer in a minute");
                thread::sleep(Duration::from_millis(10));
            }
            assert_left(&s, "end to end");
            assert!(!scratch.exists(), "the left rig is closed");

            // Deleting the chosen profile leaves it; a failed removal does not.
            for removes in [true, false] {
                let (config, mut s, sent) = opening(RigSession::connect);
                let command = sent.try_recv().expect("a connect is sent");
                let left = left_of(&command);
                s.open_editor(Some("sim")).expect("the profile loads");
                if !removes {
                    profile::remove(&dir(&config), "sim").expect("the file goes");
                }
                assert_eq!(s.delete_profile(), removes);
                let commands = std::iter::once(command).chain(sent.try_iter());
                let events = answers(commands, false, |_| {});
                assert_eq!(left.load(Ordering::SeqCst), removes);
                for event in events {
                    s.apply(event);
                }
                let status = if removes {
                    RigStatus::NoneChosen
                } else {
                    RigStatus::Connected
                };
                assert_eq!(s.status(), status, "delete, removes: {removes}");
                assert!(!s.busy(), "delete, removes: {removes}");
            }
        }

        #[test]
        fn stop_test_holds_when_a_second_test_starts_before_the_stopped_run_ends() {
            let (_config, mut s) = session(&[("sim", simulator(""))]);
            s.select("sim").expect("the profile loads");
            let sent = stand_in(&mut s);
            s.start_test(ParamValues::new());
            s.dismiss_test();
            // The failure of the run's own connect ends it in the session
            // while its command still waits for the worker run below.
            s.apply(Event::OpenFailed {
                failure: no_device(),
                left: Arc::clone(&s.connect_left),
                test: true,
            });
            assert!(s.test().is_none());
            s.start_test(ParamValues::new());

            // The worker takes both tests, the stopped one first.
            let mut returns = Vec::new();
            let mut returned = false;
            for event in answers(sent.try_iter(), false, |_| {}) {
                match event {
                    Event::Step(step) => returned |= step.name == "return",
                    Event::Tested { .. } => returns.push(std::mem::take(&mut returned)),
                    _ => {}
                }
            }
            assert_eq!(returns, [false, true], "only the second test returns");
        }

        #[test]
        fn a_running_test_queues_no_move_and_no_connect() {
            let slow = simulator("command_latency_ms = 500");
            let (_config, mut s) = session(&[("sim", slow), ("spare", simulator(""))]);
            connected(&mut s, "sim");
            let start = s.position_nm().expect("the position is read");
            let axis = s.axis_handle.clone().expect("the rig is connected");
            s.start_test(ParamValues::new());
            s.dismiss_test();
            s.jog(1, 100_000);
            assert!(!s.moving(), "jog");
            s.go_to(0);
            assert!(!s.moving(), "go-to");
            s.search(start, start + MM, MM, ParamValues::new());
            assert!(!s.sweeping(), "sweep");
            s.select("spare").expect("the profile loads");
            s.connect();
            assert_eq!(s.status(), RigStatus::NotConnected, "connect");
            settle(&mut s);
            assert_eq!(s.status(), RigStatus::NotConnected);
            assert!(at_rest(&*axis) <= start + MM, "only the test moved");

            // Removing the chosen profile drops no running test either.
            connected(&mut s, "spare");
            s.start_test(ParamValues::new());
            s.open_editor(Some("spare")).expect("the profile loads");
            assert!(s.delete_profile(), "the profile is removed");
            assert!(s.testing(), "the run is still held");
            settle(&mut s);
        }

        #[test]
        fn shutdown_runs_no_move_queued_behind_a_connection_test() {
            // The case and what is queued while the slow test is in its first move.
            type Queue = fn(&mut RigSession);
            let queued: [(&str, Queue); 4] = [
                ("jog", |s| s.jog(10, MM.unsigned_abs())),
                ("go-to", |s| s.go_to(0)),
                ("sweep", |s| s.search(0, 10 * MM, MM, ParamValues::new())),
                ("reconnect", |s| {
                    s.disconnect();
                    s.connect();
                }),
            ];
            let moved = queued.map(|(case, queue)| {
                let (_config, mut s) = session(&[("sim", simulator("command_latency_ms = 500"))]);
                connected(&mut s, "sim");
                let start = s.position_nm().expect("the position is read");
                let axis = s.axis_handle.clone().expect("the rig is connected");
                s.start_test(ParamValues::new());
                thread::sleep(Duration::from_millis(100));
                // The session starts nothing beside a run; with the run hidden
                // the command reaches the worker's queue all the same.
                let run = s.test.take();
                queue(&mut s);
                let connecting = s.status() == RigStatus::Connecting;
                assert!(s.moving() || s.sweeping() || connecting, "{case} is queued");
                s.test = run;
                s.shutdown();
                assert!(!s.busy(), "{case} is answered");
                assert_eq!(s.status(), RigStatus::NotConnected, "{case}");
                (case, at_rest(&*axis) - start)
            });
            let rest = [("jog", 0), ("go-to", 0), ("sweep", 0), ("reconnect", 0)];
            assert_eq!(moved, rest);
        }

        #[test]
        fn a_halted_worker_opens_no_rig() {
            let test = Command::Test {
                name: "sim".into(),
                profile: simulator(""),
                frame_timeout: Duration::from_secs(5),
                stop: Arc::default(),
                left: Arc::default(),
            };
            let open = Command::Open {
                profile: simulator(""),
                left: Arc::default(),
            };
            let answers = answers([open, test], true, |_| {});
            assert!(
                matches!(answers[..], [Event::Closed, Event::Closed]),
                "{} answers",
                answers.len()
            );
        }

        #[test]
        fn shutdown_removes_the_rig_scratch_folder() {
            for moving in [false, true] {
                let (_config, mut s) = session(&[("sim", simulator(""))]);
                connected(&mut s, "sim");
                let scratch = scratch(&s);
                assert!(scratch.is_dir(), "the connect creates {scratch:?}");
                let axis = spy(&mut s, false);
                if moving {
                    s.go_to(90 * MM);
                    thread::sleep(Duration::from_millis(200));
                }
                s.shutdown();
                assert!(!scratch.exists(), "moving: {moving}");
                assert_eq!(axis.stops().len(), usize::from(moving), "moving: {moving}");
                assert_eq!(s.status(), RigStatus::NotConnected);
            }
        }

        #[test]
        fn shutdown_sends_no_stop_after_a_move_that_has_ended() {
            let (_config, mut s) = session(&[("sim", simulator(""))]);
            connected(&mut s, "sim");
            let axis = spy(&mut s, false);
            s.jog(1, 100_000);
            // The move ends, but its report is not polled yet.
            thread::sleep(Duration::from_millis(500));
            s.shutdown();
            assert_eq!(axis.stops(), []);
        }

        #[test]
        fn shutdown_without_a_rig_returns() {
            let (_config, mut s) = session(&[("sim", simulator(""))]);
            s.select("sim").expect("sim loads");
            // An answered close would clear the position.
            s.position_nm = Some(MM);
            s.shutdown();
            s.shutdown();
            assert_eq!(s.position_nm, Some(MM), "no worker is asked to close");
            assert!(s.worker.is_none());
            assert!(!s.busy());
            assert_eq!(s.status(), RigStatus::NotConnected);
        }

        #[test]
        fn shutdown_with_a_failing_stop_returns() {
            let (_config, mut s) = session(&[("sim", simulator(""))]);
            connected(&mut s, "sim");
            let scratch = scratch(&s);
            let axis = spy(&mut s, true);
            s.moving = true;
            s.shutdown();
            assert_eq!(axis.stops().len(), 1);
            assert_eq!(s.status(), RigStatus::NotConnected);
            assert!(!scratch.exists());
        }

        #[test]
        fn shutdown_answers_commands_queued_behind_a_close() {
            let (_config, mut s) = session(&[("sim", simulator(""))]);
            connected(&mut s, "sim");
            let scratch = scratch(&s);
            s.disconnect();
            s.connect();
            s.shutdown();
            assert!(!s.busy());
            assert_eq!(s.status(), RigStatus::NotConnected);
            assert!(!scratch.exists());
        }

        #[test]
        fn shutdown_with_a_dead_worker_returns() {
            let (_config, mut s) = session(&[]);
            s.worker = Some(Worker {
                commands: mpsc::channel().0,
                events: Mutex::new(mpsc::channel().1),
                scratch: PathBuf::new(),
                halt: Arc::default(),
            });
            s.shutdown();
            assert!(s.worker.is_none());
        }
    }

    #[test]
    fn jog_steps_follow_the_chosen_profile_over_the_defaults() {
        let (_config, mut s) = session(&[("p", unopened(&[("jog_step_um", 250.0)], None))]);
        assert_eq!(s.jog_steps(), (100_000, 2_000), "no profile chosen");
        s.select("p").expect("p loads");
        assert_eq!(s.jog_steps(), (250_000, 2_000));
    }
}
