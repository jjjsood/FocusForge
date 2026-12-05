// SPDX-License-Identifier: GPL-3.0-or-later

//! The `capture` command group.

#[cfg(feature = "capture-process")]
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use clap::builder::PossibleValuesParser;
use clap::{Args, Subcommand};
use focusforge_capture::coverage::focus_gaps;
use focusforge_capture::folder_watch::{FolderWatch, FolderWatchConfig};
use focusforge_capture::profile::{self, Part, Profile};
use focusforge_capture::reshoot::{self, Coverage, RESHOOT_PARAMS, ReshootError, exact_mm};
use focusforge_capture::run_folder::{
    RUN_PREFIX, SWEEP_PREFIX, UnfinishedRun, ZonedDateTime, free_run_dir, unfinished_runs,
};
use focusforge_capture::search::{self, SearchError};
use focusforge_capture::second_axis::{self, Plan, SECOND_AXIS_PARAMS, SecondAxisError, Stack};
use focusforge_capture::sequencer::{
    self, Event, Rig, RunControl, SEQUENCER_PARAMS, SequenceError, Settings, Start,
};
use focusforge_capture::setup::{
    JOG_PARAMS, Outcome, Step, StepStatus, connection_test, jog, jog_step_nm, verdict,
};
use focusforge_capture::{ErrorKind, FrameSource};
use focusforge_capture_backends::{
    DeviceList, KindSettings, OpenContext, OpenError, check_settings, compiled_backends,
    describe as describe_kind, list_devices, rig,
};
use focusforge_core::algorithm::AlignStatus;
use focusforge_core::fuse::{FoldAlignment, FoldReport, LiveDepthMap, LiveFold};
use focusforge_core::host;
use focusforge_core::io::{ReaderKind, open_frame_set};
use focusforge_core::params::{self, ParamDesc, ParamKind, ParamValues};
use focusforge_core::project::capture_log::ShotRecord;
use focusforge_core::registry;
use focusforge_core::step_plan::PLAN_PARAMS;
use focusforge_core::tile::HostBudget;
use focusforge_core::tile::plan::DEFAULT_TILE_SIZE;
use serde_json::json;

use crate::job;
use crate::set::{SetArgs, parameter_help, parse_key_val, parse_settings};
use crate::signals::{self, Signals};

/// Time between two looks at the watched folder.
const POLL: Duration = Duration::from_millis(100);

#[derive(Subcommand)]
pub enum CaptureCommand {
    /// Compute the focus step, frame count, duration and disk need of a capture.
    ///
    /// The same calculator as `step-plan`, with the same parameters and output.
    #[command(after_help = parameter_help(&PLAN_PARAMS))]
    Plan {
        #[command(flatten)]
        set: SetArgs,
        /// Print the plan as one JSON object.
        #[arg(long)]
        json: bool,
    },
    /// Stack the frames that arrive in a folder, one at a time.
    ///
    /// A frame is accepted once its file is completely written. The live
    /// depth-map composite is a preview: unaligned unless `--align` is given,
    /// and not brightness equalised; the finished stack comes from `stack`
    /// over the folder.
    /// `--set` takes the `depth-map` parameters (see `algorithms depth-map`).
    Watch(WatchArgs),
    /// Run a rail capture: move, settle, shoot and log every position.
    #[command(
        long_about = "Run a rail capture: move, settle, shoot and log every position.\n\n\
            Every run gets its own `live-stack-<date-time>` subfolder of the output \
            folder, printed as `output: <path>`; its shots are logged to \
            `capture-log.ndjson` there, and nothing already in the output folder is \
            touched. When the rig delivers frames, they are then checked for focus gaps in \
            rail order, and up to `reshoot_passes` passes shoot the middle of every \
            gap still open. Exits 0 when no focus gap remains and every position \
            has a frame, else 3. With `second_axis_count` above 0 and a backend that reports a \
            second axis, it shoots one such stack per second-axis position, each in \
            its own `position-<index>-<value>-<unit>` folder of the run folder. \
            `second_axis_start` and `second_axis_step` are in the second axis's own \
            unit, as the backend reports it (e.g. degrees for a turntable). Ctrl-C \
            stops every axis at once, exits 130 and prints the resume command; a \
            second Ctrl-C ends the process. SIGUSR1 pauses at the next shot \
            boundary (Unix). `--resume [NAME]` continues a run that did not finish, \
            found anywhere in the output folder, with the range and second-axis plan \
            its log holds (`--start`, `--end`, `--step` are then ignored and may be \
            left out); with several unfinished runs it lists them and `NAME` picks \
            one. `capture status` lists them.",
        after_help = parameter_help(&run_schema()),
        allow_negative_numbers = true
    )]
    Run(RunArgs),
    /// Find the capture range from the sharpness of a coarse sweep.
    #[command(
        long_about = "Find the capture range from the sharpness of a coarse sweep.\n\n\
            Sweeps `--from` to `--to` in coarse `--step`s, shooting at each position, \
            and prints each position's count of subject cells whose sharpness peaks there, \
            then the range for `capture run`. No subject, or a subject running past \
            the span, proposes no range and exits 1. Each sweep goes into its own \
            `search-<date-time>` subfolder of the output folder, printed as `output: \
            <path>`, with its frames and log; they are not part of any capture. Shoot the \
            capture into another folder. Ctrl-C stops the rail and exits 130.",
        after_help = parameter_help(&SEQUENCER_PARAMS),
        allow_negative_numbers = true
    )]
    Search(SearchArgs),
    /// List the runs in an output folder that did not shoot every position.
    ///
    /// One line per run, newest first: `<folder name>  <done> of <total> shots`; a
    /// parent with none prints `no unfinished run`. A stopped, failed or crashed run
    /// looks the same. Opens no rig and writes nothing; `capture run --resume
    /// <NAME>` continues one.
    Status(StatusArgs),
    /// List the devices a backend's port or device setting can name.
    #[command(
        long_about = "List the devices a backend's port or device setting can name.\n\n\
            One line per device: the value to set, what the system says of it, and \
            `(automatic)` on the one the backend picks when the setting is left out; \
            with none picked, `no automatic choice: <reason>` follows. `wemacro` lists \
            its USB serial ports, or with `--transport bluetooth` the Bluetooth LE \
            devices in range after a scan of about 10 s; `grbl` lists its USB serial \
            ports with none marked. It reads the system's serial port table or scans, \
            opens no port and connects to nothing, and exits 0 when it could list."
    )]
    Devices(DevicesArgs),
    /// Test the connection: move the rail 1 mm, fire the trigger, wait for a frame.
    ///
    /// Prints a line per step, then `result: <what happened>` and `outcome: <id>`;
    /// exits 1 unless `ok`. The rail returns to its start. A rig without a frame
    /// source passes with the frame step not checked; a trigger that cannot fire
    /// ends `capability-missing`. The wait is `frame_timeout_s`.
    #[command(after_help = parameter_help(&timeout_schema()))]
    Test(TestArgs),
    /// Move the rail by a step, or a fine step, and print the new position.
    ///
    /// A jog that would leave the rail's travel is refused and the rail stays.
    /// A step below the rail's minimum step is raised to it, with a note.
    #[command(after_help = parameter_help(&JOG_PARAMS), allow_negative_numbers = true)]
    Jog(JogArgs),
    /// Save, list, show and remove hardware profiles.
    #[command(long_about = "Save, list, show and remove hardware profiles.\n\n\
            A profile names a backend, holds that backend's own settings and the \
            mechanics values. It may also name a trigger and a frame-source \
            backend, each with its own settings, that replace the backend's own. \
            `run`, `search` and `test` use them; `jog` moves the backend's rail \
            alone. `run`, `search`, `test` and `jog` take `--profile <NAME>`; a flag \
            beats the profile, except that the parts come from the profile only.")]
    Profile {
        #[command(subcommand)]
        command: ProfileCommand,
    },
    /// Serve the simulator over the driver protocol on stdin and stdout.
    #[cfg(all(feature = "capture-process", feature = "capture-simulator"))]
    #[command(hide = true, disable_help_flag = true)]
    SimulatorDriver {
        /// `key=value` simulator settings and the driver's fault flags.
        #[arg(allow_hyphen_values = true, trailing_var_arg = true)]
        args: Vec<String>,
    },
}

#[derive(Subcommand)]
pub enum ProfileCommand {
    /// Save a profile, replacing one of the same name.
    ///
    /// A `--backend-set`, `--trigger-set` or `--frames-set` value that reads as
    /// a TOML number, boolean or array is stored as one; anything else is
    /// stored as text.
    #[command(after_help = parameter_help(&profile::mechanics_schema()))]
    Save(SaveArgs),
    /// List the saved profiles.
    List(DirArgs),
    /// Print a profile's file.
    Show(NameArgs),
    /// Delete a profile.
    Remove(NameArgs),
}

#[derive(Args)]
pub struct DirArgs {
    /// The folder of profiles; default: `capture-profiles` in the per-user
    /// configuration folder.
    #[arg(long, value_name = "DIR")]
    profile_dir: Option<PathBuf>,
}

#[derive(Args)]
pub struct NameArgs {
    /// The profile name: letters, digits, `-` and `_`.
    name: String,
    #[command(flatten)]
    dir: DirArgs,
}

#[derive(Args)]
pub struct SaveArgs {
    /// The profile name: letters, digits, `-` and `_`.
    name: String,
    /// The backend id; whether this build has it is checked when the profile is used.
    #[arg(long, value_name = "ID")]
    backend: String,
    /// A setting of the backend: `--backend-set KEY=VALUE`, repeatable.
    #[arg(long = "backend-set", value_name = "KEY=VALUE", value_parser = parse_key_val)]
    backend_set: Vec<(String, String)>,
    /// The backend that fires the camera instead of the backend's own trigger.
    #[arg(long, value_name = "ID")]
    trigger: Option<String>,
    /// A setting of the trigger backend: `--trigger-set KEY=VALUE`, repeatable.
    #[arg(long = "trigger-set", value_name = "KEY=VALUE", value_parser = parse_key_val, requires = "trigger")]
    trigger_set: Vec<(String, String)>,
    /// The backend that delivers the frames instead of the backend's own frame source.
    #[arg(long, value_name = "ID")]
    frames: Option<String>,
    /// A setting of the frame-source backend: `--frames-set KEY=VALUE`, repeatable.
    #[arg(long = "frames-set", value_name = "KEY=VALUE", value_parser = parse_key_val, requires = "frames")]
    frames_set: Vec<(String, String)>,
    #[command(flatten)]
    set: SetArgs,
    #[command(flatten)]
    dir: DirArgs,
}

/// How a command reaches its rig: a backend and its settings, from flags or a profile.
#[derive(Args)]
pub struct RigArgs {
    /// The capture backend; beats the profile's.
    #[arg(long, value_name = "NAME", value_parser = PossibleValuesParser::new(compiled_backends()))]
    backend: Option<String>,
    /// Source frames of the simulator backend, sorted by name; beats the
    /// profile's `frames` setting.
    #[arg(long, value_name = "DIR")]
    simulator_frames: Option<PathBuf>,
    /// A saved hardware profile.
    #[arg(long, value_name = "NAME")]
    profile: Option<String>,
    /// Run the external driver a `process` profile names without asking,
    /// and remember it by path and content.
    #[arg(long)]
    #[cfg_attr(not(feature = "capture-process"), allow(dead_code))]
    confirm_driver: bool,
    #[command(flatten)]
    dir: DirArgs,
}

#[derive(Args)]
pub struct TestArgs {
    #[command(flatten)]
    rig: RigArgs,
    /// Where the test's frame lands; default: a temporary folder, removed afterwards.
    #[arg(short, long, value_name = "DIR")]
    out: Option<PathBuf>,
    #[command(flatten)]
    set: SetArgs,
    /// Print the steps, the result sentence (`summary`) and the outcome as one JSON object.
    #[arg(long)]
    json: bool,
}

#[derive(Args)]
pub struct JogArgs {
    #[command(flatten)]
    rig: RigArgs,
    /// Number of steps; negative moves toward the low end.
    #[arg(long, value_name = "N")]
    by: i64,
    /// Use the fine step.
    #[arg(long)]
    fine: bool,
    #[command(flatten)]
    set: SetArgs,
}

#[derive(Args)]
pub struct RunArgs {
    #[command(flatten)]
    rig: RigArgs,
    /// First rail position in millimetres; not needed with `--resume`.
    #[arg(long, value_name = "MM", required_unless_present = "resume")]
    start: Option<f64>,
    /// Last rail position in millimetres; not needed with `--resume`.
    #[arg(long, value_name = "MM", required_unless_present = "resume")]
    end: Option<f64>,
    /// Distance between two shots in millimetres; not needed with `--resume`.
    #[arg(long, value_name = "MM", required_unless_present = "resume")]
    step: Option<f64>,
    /// The output folder: each run makes its own `live-stack-<date-time>`
    /// subfolder here for the frames and `capture-log.ndjson`.
    #[arg(short, long, value_name = "DIR")]
    out: PathBuf,
    #[command(flatten)]
    set: SetArgs,
    /// Continue the run that did not finish, found in the output folder or its
    /// subfolders, shooting only the positions missing from its log and then
    /// its re-shoot passes. The run's own range and second-axis plan apply.
    /// With several unfinished runs, `NAME` (a subfolder name) picks one.
    #[arg(long, value_name = "NAME", num_args = 0..=1, default_missing_value = "")]
    resume: Option<String>,
    /// Print the summary as one JSON object.
    #[arg(long)]
    json: bool,
}

#[derive(Args)]
pub struct SearchArgs {
    #[command(flatten)]
    rig: RigArgs,
    /// First rail position of the sweep in millimetres.
    #[arg(long, value_name = "MM")]
    from: f64,
    /// Last rail position of the sweep in millimetres.
    #[arg(long, value_name = "MM")]
    to: f64,
    /// Distance between two sweep positions in millimetres.
    #[arg(long, value_name = "MM")]
    step: f64,
    /// The output folder: each sweep makes its own `search-<date-time>`
    /// subfolder here for the frames and `capture-log.ndjson`.
    #[arg(short, long, value_name = "DIR")]
    out: PathBuf,
    #[command(flatten)]
    set: SetArgs,
}

#[derive(Args)]
pub struct StatusArgs {
    /// The output folder to look in.
    #[arg(short, long, value_name = "DIR")]
    out: PathBuf,
    /// Print the runs as one JSON object.
    #[arg(long)]
    json: bool,
}

#[derive(Args)]
pub struct DevicesArgs {
    /// The capture backend to list devices for: `wemacro` or `grbl`.
    #[arg(value_name = "BACKEND")]
    backend: String,
    /// How the rail is reached, for a backend that has a transport: `usb`
    /// (the default) or `bluetooth`.
    #[arg(long, value_name = "usb|bluetooth")]
    transport: Option<String>,
}

#[derive(Args)]
pub struct WatchArgs {
    /// The folder to watch; subfolders are not entered.
    dir: PathBuf,
    #[command(flatten)]
    set: SetArgs,
    /// Align each frame to the first before folding it in.
    #[arg(long)]
    align: bool,
    /// Align on the CPU even when a usable GPU adapter is available. Only in
    /// builds with GPU support.
    #[cfg(feature = "gpu")]
    #[arg(long = "cpu", action = clap::ArgAction::SetFalse)]
    gpu: bool,
    /// Stop after this many accepted frames.
    #[arg(long, value_name = "N")]
    frames: Option<usize>,
    /// Stop after this many seconds without a new accepted frame.
    #[arg(long, value_name = "SECS", value_parser = parse_secs)]
    idle_timeout: Option<Duration>,
    /// Report a file that stays unreadable this many seconds after its size
    /// stopped changing.
    #[arg(long, value_name = "SECS", value_parser = parse_secs, default_value = "10")]
    settle_timeout: Duration,
    /// Write the live composite here when the watch stops.
    #[arg(short, long, value_name = "FILE")]
    output: PathBuf,
    /// Also write the live Z-Map here.
    #[arg(long, value_name = "FILE")]
    zmap: Option<PathBuf>,
    /// Report one JSON object per line.
    #[arg(long)]
    json: bool,
}

fn parse_secs(text: &str) -> Result<Duration, String> {
    let secs: f64 = text
        .parse()
        .map_err(|_| format!("{text:?} is not a number of seconds"))?;
    Duration::try_from_secs_f64(secs).map_err(|_| format!("{text:?} is not a duration"))
}

pub fn run(command: CaptureCommand) -> ExitCode {
    match command {
        CaptureCommand::Plan { set, json } => crate::step_plan::run(&set, json),
        CaptureCommand::Watch(args) => run_watch(args),
        CaptureCommand::Run(args) => run_rail(&args),
        CaptureCommand::Search(args) => run_search(&args),
        CaptureCommand::Status(args) => run_status(&args),
        CaptureCommand::Devices(args) => run_devices(&args),
        CaptureCommand::Test(args) => run_test(&args),
        CaptureCommand::Jog(args) => run_jog(&args),
        CaptureCommand::Profile { command } => run_profile(command),
        #[cfg(all(feature = "capture-process", feature = "capture-simulator"))]
        CaptureCommand::SimulatorDriver { args } => serve_simulator_driver(&args),
    }
}

/// Serves the protocol on stdio until the host quits. `main` calls it ahead
/// of the diagnostics setup, which would otherwise start a monitor process
/// the host's kill does not reach.
#[cfg(all(feature = "capture-process", feature = "capture-simulator"))]
pub fn serve_simulator_driver(args: &[String]) -> ExitCode {
    focusforge_capture_backends::process::serve_simulator(args)
}

/// The format and geometry the first accepted frame fixed.
#[derive(PartialEq)]
struct Layout {
    raw: bool,
    width: u32,
    height: u32,
    samples_per_pixel: u32,
}

impl Layout {
    fn describe(&self) -> String {
        format!(
            "{} {}x{} with {} samples per pixel",
            if self.raw { "RAW" } else { "TIFF" },
            self.width,
            self.height,
            self.samples_per_pixel
        )
    }
}

fn run_watch(args: WatchArgs) -> ExitCode {
    let algorithm = registry::find_stack("depth-map").expect("depth-map is registered");
    let explicit = match parse_settings(algorithm.params(), &args.set.set) {
        Ok(values) => values,
        Err(violations) => {
            return crate::fail(
                violations
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join("\n"),
            );
        }
    };
    let values = match params::resolve_in(algorithm.params(), &explicit, None, &host::snapshot()) {
        Ok(resolved) => params::resolved_values(&resolved),
        Err(err) => return crate::fail(err),
    };
    let signals = match signals::install(false, None) {
        Ok(signals) => signals,
        Err(message) => return crate::fail(message),
    };
    let watch = FolderWatch::new(FolderWatchConfig {
        dir: args.dir.clone(),
        poll: POLL,
        settle: args.settle_timeout,
        skip_existing: false,
    });
    if let Err(err) = watch.start() {
        return crate::fail(err.detail);
    }

    #[cfg(feature = "gpu")]
    let no_gpu = !args.gpu;
    #[cfg(not(feature = "gpu"))]
    let no_gpu = false;
    let align_backend = args.align.then(|| {
        let aligner = registry::default_align().expect("an aligner is registered");
        crate::resolve_align_backend(aligner.id(), no_gpu, None, false).backend
    });

    let budget = HostBudget::host_derived(&host::snapshot());
    let mut stack: Option<(Layout, LiveFold)> = None;
    let mut scores: Vec<Vec<f32>> = Vec::new();
    let mut reported: Vec<(usize, usize)> = Vec::new();
    let mut last_accepted = Instant::now();
    let accepted = |stack: &Option<(Layout, LiveFold)>| {
        stack
            .as_ref()
            .map_or(0, |(_, fold)| fold.live().frame_count())
    };
    let reason = loop {
        if signals.cancel.load(Ordering::Relaxed) {
            break "interrupted";
        }
        if args.frames.is_some_and(|n| accepted(&stack) >= n) {
            break "frames";
        }
        if args
            .idle_timeout
            .is_some_and(|t| last_accepted.elapsed() >= t)
        {
            break "idle";
        }
        let next = watch.next_frame(POLL);
        for rejected in watch.take_rejected() {
            report_rejected(args.json, &rejected.path, &rejected.reason);
        }
        let frame = match next {
            Ok(frame) => frame,
            Err(err) if err.kind == ErrorKind::NoFrameArrived => continue,
            Err(err) => return crate::fail(err),
        };
        let name = file_name(&frame.path);
        let opened = match open_frame_set(std::slice::from_ref(&frame.path), budget) {
            Ok(opened) => opened,
            Err(err) => {
                report_rejected(args.json, &frame.path, &err.to_string());
                continue;
            }
        };
        let (width, height) = opened.reader.dimensions();
        let found = Layout {
            raw: opened.kind == ReaderKind::Raw,
            width,
            height,
            samples_per_pixel: opened.reader.frame(0).samples_per_pixel,
        };
        match &stack {
            Some((first, _)) if *first != found => {
                let reason = format!(
                    "{}, but the first frame is {}",
                    found.describe(),
                    first.describe()
                );
                report_rejected(args.json, &frame.path, &reason);
                continue;
            }
            Some(_) => {}
            None => {
                let live = match LiveDepthMap::new(
                    width,
                    height,
                    found.samples_per_pixel,
                    &values,
                    DEFAULT_TILE_SIZE,
                ) {
                    Ok(live) => live,
                    Err(err) => return crate::fail(err),
                };
                if args.json {
                    let cells: Vec<_> = live
                        .cells()
                        .iter()
                        .map(|c| json!({"x": c.x, "y": c.y, "width": c.width, "height": c.height}))
                        .collect();
                    print_json(
                        &json!({"event": "geometry", "width": width, "height": height, "cells": cells}),
                    );
                }
                stack = Some((
                    found,
                    LiveFold::new(live, args.align).with_align_backend(align_backend.flatten()),
                ));
            }
        }
        let (_, fold) = stack.as_mut().expect("the first frame created the stack");
        let index = fold.live().frame_count();
        let report = match fold.fold(opened.reader) {
            Ok(report) => report,
            Err(err) => {
                return crate::fail(format!("folding {name} (frame {index}) failed: {err}"));
            }
        };
        last_accepted = Instant::now();
        report_accepted(args.json, index, &name, &report);
        if let Some(detail) = &report.device_lost {
            eprintln!("{detail}; live alignment continues on the CPU");
        }
        scores.push(report.cell_scores);
        for gap in focus_gaps(fold.live().cells(), &scores, None) {
            if !reported.contains(&gap.frames) {
                eprintln!("{gap}");
                reported.push(gap.frames);
            }
        }
    };

    let Some((_, fold)) = stack else {
        return crate::fail(format!("no frame arrived in {}", args.dir.display()));
    };
    let live = fold.live();
    if let Err(err) = live.write(&args.output, args.zmap.as_deref()) {
        return crate::fail(format!("writing {}: {err}", args.output.display()));
    }
    let frames = live.frame_count();
    let gaps = focus_gaps(live.cells(), &scores, None);
    if args.json {
        print_json(&json!({
            "event": "stopped",
            "reason": reason,
            "frames": frames,
            "output": args.output,
            "zmap": args.zmap,
            "gaps": gaps,
        }));
    } else {
        for gap in &gaps {
            println!("{gap}");
        }
        if gaps.is_empty() {
            println!("no focus gaps");
        }
        println!(
            "stopped {reason}: {frames} frames, wrote {}",
            args.output.display()
        );
    }
    ExitCode::SUCCESS
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy()
        .into_owned()
}

fn print_json(event: &serde_json::Value) {
    println!("{event}");
}

fn report_accepted(as_json: bool, index: usize, name: &str, report: &FoldReport) {
    if as_json {
        print_json(&json!({
            "event": "accepted",
            "index": index,
            "file": name,
            "tiles_updated": report.tiles_updated,
            "update_ms": report.elapsed.as_secs_f64() * 1000.0,
            "cells": report.cell_scores,
            "alignment": report.alignment,
        }));
    } else {
        let diverged = match report.alignment {
            FoldAlignment::Solved(status @ AlignStatus::Diverged(_)) => {
                format!(" {}", crate::align::status_text(&status))
            }
            _ => String::new(),
        };
        println!(
            "accepted {index} {name} tiles={}{diverged}",
            report.tiles_updated
        );
    }
}

/// A rejected file by its name; a folder (the count of files already in a drop
/// folder) by its path.
fn rejected_label(path: &Path) -> String {
    if path.is_dir() {
        path.display().to_string()
    } else {
        file_name(path)
    }
}

/// The text line of a refusal: a file as `rejected <file>: <reason>`, the count
/// of files already in a drop folder as a note naming the folder.
fn rejected_line(path: &Path, reason: &str) -> String {
    if path.is_dir() {
        format!("note: {reason} ({})", path.display())
    } else {
        format!("rejected {}: {reason}", file_name(path))
    }
}

fn report_rejected(as_json: bool, path: &Path, reason: &str) {
    if as_json {
        print_json(&json!({"event": "rejected", "file": rejected_label(path), "reason": reason}));
    } else {
        println!("{}", rejected_line(path, reason));
    }
}

/// How often the signal flags are looked at.
const SIGNAL_POLL: Duration = Duration::from_millis(10);

/// Exit code of a run stopped by Ctrl-C.
const EXIT_STOPPED: u8 = 130;

/// Exit code of a run that ends with focus gaps still open.
const EXIT_GAPS_REMAIN: u8 = 3;

/// Millimetres to the nearest nanometre; refuses a number that is not finite.
fn mm_to_nm(name: &str, mm: f64) -> Result<i64, String> {
    if !mm.is_finite() {
        return Err(format!("{name} must be a finite number of millimetres"));
    }
    Ok((mm * 1_000_000.0).round() as i64)
}

fn run_rail(args: &RunArgs) -> ExitCode {
    let profile = match args.rig.profile() {
        Ok(profile) => profile,
        Err(message) => return crate::fail(message),
    };
    let (passes, set_plan, settings) =
        match mechanics(profile.as_ref(), &run_schema(), &args.set.set).and_then(|values| {
            Ok((
                reshoot_passes(&values)?,
                second_axis_plan(&values)?,
                sequencer_settings(values)?,
            ))
        }) {
            Ok(chosen) => chosen,
            Err(message) => return crate::fail(message),
        };
    let (run_dir, targets, plan) = match &args.resume {
        Some(name) => match pick_unfinished(&args.out, name) {
            Ok(run) => (run.dir, run.targets_nm, run.plan),
            Err(message) => return crate::fail(message),
        },
        None => match run_positions(args) {
            Ok(targets) => (
                free_run_dir(&args.out, RUN_PREFIX, &ZonedDateTime::now()),
                targets,
                set_plan,
            ),
            Err(message) => return crate::fail(message),
        },
    };
    if !args.json {
        println!("output: {}", run_dir.display());
    }
    let span = targets
        .iter()
        .min()
        .zip(targets.iter().max())
        .map(|(low, high)| (*low, *high));
    let rig = match args.rig.open(profile.as_ref(), &run_dir, span) {
        Ok(rig) => rig,
        Err(err) => return crate::fail(open_message(&err)),
    };
    let signals = match signals::install(true, None) {
        Ok(signals) => signals,
        Err(message) => return crate::fail(message),
    };
    let start = if args.resume.is_some() {
        Start::Resume
    } else {
        Start::Fresh
    };
    let control = RunControl::for_rig(&rig);
    let finished = AtomicBool::new(false);
    let result = std::thread::scope(|scope| {
        scope.spawn(|| forward_signals(&signals, &control, &finished));
        let mut announced = args.json;
        let result = second_axis::run(
            &rig,
            plan.as_ref(),
            &targets,
            &settings,
            passes,
            &run_dir,
            start,
            &control,
            |event| {
                if let Event::Position { unit, .. } = &event
                    && !std::mem::replace(&mut announced, true)
                {
                    println!("second axis unit: {unit}");
                }
                match &event {
                    Event::Rejected(r) if args.json => report_rejected(true, &r.path, &r.reason),
                    _ => report_event(event),
                }
            },
        );
        finished.store(true, Ordering::Relaxed);
        result
    });
    match result {
        Ok(stacks) if plan.is_some() => print_positions(&stacks, &rig, &run_dir, args.json),
        Ok(stacks) => {
            let outcome = &stacks[0].outcome;
            let summary = &outcome.summary;
            if args.json {
                print_json(&json!({
                    "status": "completed",
                    "shots": summary.total,
                    "taken": summary.taken,
                    "total": summary.total,
                    "log": summary.log,
                    "output": run_dir,
                    "coverage": outcome.coverage,
                }));
            } else {
                println!("{}", reshoot::completed_line(summary, &summary.log));
                if let Some(coverage) = &outcome.coverage {
                    print_coverage(coverage);
                }
            }
            match &outcome.coverage {
                Some(coverage) if !coverage.complete() => ExitCode::from(EXIT_GAPS_REMAIN),
                _ => ExitCode::SUCCESS,
            }
        }
        Err(SecondAxisError::Run(ReshootError::Sequence(err))) => {
            let unfinished = unfinished_runs(&args.out)
                .iter()
                .any(|run| run.dir == run_dir);
            let argv = std::env::args().collect::<Vec<_>>();
            let (code, message) = failure(&err, &argv, &run_dir, unfinished);
            if code == EXIT_STOPPED {
                eprintln!("{message}");
                ExitCode::from(code)
            } else {
                crate::fail(message)
            }
        }
        Err(err) => crate::fail(err),
    }
}

/// A run's folder name, or its path when it has none.
fn run_name(dir: &Path) -> String {
    dir.file_name().map_or_else(
        || dir.display().to_string(),
        |name| name.to_string_lossy().into_owned(),
    )
}

/// `<name>  <done> of <total> shots`.
fn describe(run: &UnfinishedRun) -> String {
    format!(
        "{}  {} of {} shots",
        run_name(&run.dir),
        run.done,
        run.total
    )
}

/// The run `--resume` continues: the only unfinished run under `parent`, or
/// the one `name` picks.
fn pick_unfinished(parent: &Path, name: &str) -> Result<UnfinishedRun, String> {
    let mut runs = unfinished_runs(parent);
    let list = |runs: &[UnfinishedRun]| runs.iter().map(describe).collect::<Vec<_>>().join("\n");
    if runs.is_empty() {
        return Err(format!(
            "{}: there is no unfinished run to resume",
            parent.display()
        ));
    }
    if name.is_empty() {
        return match runs.len() {
            1 => Ok(runs.remove(0)),
            _ => Err(format!(
                "{}: several runs are unfinished; name one with --resume <NAME>:\n{}",
                parent.display(),
                list(&runs)
            )),
        };
    }
    match runs.iter().position(|run| run_name(&run.dir) == name) {
        Some(index) => Ok(runs.remove(index)),
        None => Err(format!(
            "{}: no unfinished run is named {name}; unfinished runs:\n{}",
            parent.display(),
            list(&runs)
        )),
    }
}

fn run_status(args: &StatusArgs) -> ExitCode {
    let runs = unfinished_runs(&args.out);
    if args.json {
        let listed: Vec<_> = runs
            .iter()
            .map(|run| {
                json!({
                    "folder": run.dir,
                    "done": run.done,
                    "total": run.total,
                    "started_unix_ms": run.started_unix_ms,
                })
            })
            .collect();
        print_json(&json!({ "unfinished": listed }));
    } else if runs.is_empty() {
        println!("no unfinished run");
    } else {
        for run in &runs {
            println!("{}", describe(run));
        }
    }
    ExitCode::SUCCESS
}

/// The first device row of `kind`, the setting a search fills.
fn device_row(kind: &KindSettings) -> Option<&ParamDesc> {
    [&kind.shared, &kind.settings, &kind.trigger]
        .into_iter()
        .flatten()
        .find(|row| matches!(row.kind, ParamKind::Device { .. }))
}

fn run_devices(args: &DevicesArgs) -> ExitCode {
    let id = args.backend.as_str();
    let searchable = || {
        let ids: Vec<_> = compiled_backends()
            .iter()
            .filter(|id| {
                describe_kind(id, &toml::Table::new()).is_some_and(|k| device_row(&k).is_some())
            })
            .copied()
            .collect();
        ids.join(", ")
    };
    if describe_kind(id, &toml::Table::new()).is_none() {
        let err = OpenError::NotAvailable {
            id: id.to_string(),
            compiled: compiled_backends().to_vec(),
        };
        return crate::fail(format!("{err}; searchable: {}", searchable()));
    }
    let mut current = toml::Table::new();
    if let Some(transport) = &args.transport {
        current.insert("transport".to_string(), transport.clone().into());
        if let Err(err) = check_settings(id, &current) {
            return crate::fail(err);
        }
    }
    let kind = describe_kind(id, &current).expect("a described backend describes itself");
    let Some(row) = device_row(&kind) else {
        return crate::fail(format!(
            "no device setting in {id}; searchable: {}",
            searchable()
        ));
    };
    match list_devices(id, &row.id, &AtomicBool::new(false)) {
        Ok(list) => {
            for line in device_lines(&list) {
                println!("{line}");
            }
            ExitCode::SUCCESS
        }
        Err(err) => crate::fail(err),
    }
}

/// One line per device (`<value>  <detail>`, `  (automatic)` on the one a left-out
/// setting picks), `no device found` for an empty list, then why none is automatic.
fn device_lines(list: &DeviceList) -> Vec<String> {
    let mut lines: Vec<String> = list
        .devices
        .iter()
        .map(|device| {
            let mut line = device.value.clone();
            if !device.detail.is_empty() {
                line.push_str("  ");
                line.push_str(&device.detail);
            }
            if device.automatic {
                line.push_str("  (automatic)");
            }
            line
        })
        .collect();
    if lines.is_empty() {
        lines.push("no device found".to_string());
    }
    if let Some(reason) = &list.reason {
        lines.push(format!("no automatic choice: {reason}"));
    }
    lines
}

/// Prints a run's per-position summary and returns its exit code.
fn print_positions(stacks: &[Stack], rig: &Rig, out: &Path, json: bool) -> ExitCode {
    let unit = rig
        .second_axis
        .as_ref()
        .map(|axis| axis.capabilities().unit.name().to_string())
        .expect("a run with a plan has a second axis");
    if json {
        let positions: Vec<_> = stacks
            .iter()
            .map(|stack| {
                let summary = &stack.outcome.summary;
                json!({
                    "index": stack.index,
                    "value": stack.second_axis,
                    "folder": stack.folder,
                    "shots": summary.total,
                    "taken": summary.taken,
                    "log": summary.log,
                    "coverage": stack.outcome.coverage,
                })
            })
            .collect();
        print_json(&json!({
            "status": "completed",
            "output": out,
            "second_axis_unit": unit,
            "positions": positions,
        }));
    } else {
        for stack in stacks {
            let summary = &stack.outcome.summary;
            println!(
                "position {} at {} {unit} {}",
                stack.index,
                stack.second_axis.expect("a plan's stack has a position"),
                reshoot::completed_line(summary, &summary.log),
            );
            if let Some(coverage) = &stack.outcome.coverage {
                print_coverage(coverage);
            }
        }
    }
    let gaps_remain = stacks.iter().any(|stack| {
        stack
            .outcome
            .coverage
            .as_ref()
            .is_some_and(|coverage| !coverage.complete())
    });
    if gaps_remain {
        ExitCode::from(EXIT_GAPS_REMAIN)
    } else {
        ExitCode::SUCCESS
    }
}

fn print_coverage(coverage: &Coverage) {
    for line in coverage.lines() {
        println!("{line}");
    }
}

fn run_search(args: &SearchArgs) -> ExitCode {
    let profile = match args.rig.profile() {
        Ok(profile) => profile,
        Err(message) => return crate::fail(message),
    };
    let settings = match mechanics(profile.as_ref(), &SEQUENCER_PARAMS, &args.set.set)
        .and_then(sequencer_settings)
    {
        Ok(settings) => settings,
        Err(message) => return crate::fail(message),
    };
    let sweep = mm_to_nm("--from", args.from).and_then(|from| {
        let to = mm_to_nm("--to", args.to)?;
        let step = mm_to_nm("--step", args.step)?;
        Ok((from, to, step))
    });
    let (from, to, step) = match sweep {
        Ok(sweep) => sweep,
        Err(message) => return crate::fail(message),
    };
    let sweep_dir = free_run_dir(&args.out, SWEEP_PREFIX, &ZonedDateTime::now());
    println!("output: {}", sweep_dir.display());
    let rig = match args.rig.open(
        profile.as_ref(),
        &sweep_dir,
        Some((from.min(to), from.max(to))),
    ) {
        Ok(rig) => rig,
        Err(err) => return crate::fail(open_message(&err)),
    };
    let signals = match signals::install(true, None) {
        Ok(signals) => signals,
        Err(message) => return crate::fail(message),
    };
    let control = RunControl::new(rig.axis.clone());
    let finished = AtomicBool::new(false);
    let result = std::thread::scope(|scope| {
        scope.spawn(|| forward_signals(&signals, &control, &finished));
        let result = search::run(
            &rig,
            from,
            to,
            step,
            &settings,
            &sweep_dir,
            &control,
            report_event,
        );
        finished.store(true, Ordering::Relaxed);
        result
    });
    let report = match result {
        Ok(report) => report,
        Err(SearchError::Sweep(err @ SequenceError::Stopped { .. })) => {
            eprintln!("{err}");
            return ExitCode::from(EXIT_STOPPED);
        }
        Err(err) => return crate::fail(err),
    };
    for visit in &report.visits {
        println!(
            "{} mm  {} subject cells  {}",
            exact_mm(visit.position_nm),
            visit.subject_cells,
            visit.frame.file_name().map_or_else(
                || visit.frame.display().to_string(),
                |name| name.to_string_lossy().into_owned()
            ),
        );
    }
    match report.range {
        Ok((start, end)) => {
            println!(
                "proposed range: --start {} --end {}",
                exact_mm(start),
                exact_mm(end)
            );
            ExitCode::SUCCESS
        }
        Err(none) => crate::fail(none),
    }
}

/// The target list of the range on the command line.
fn run_positions(args: &RunArgs) -> Result<Vec<i64>, String> {
    let given = |value: Option<f64>| value.expect("clap requires the range unless --resume");
    let start = mm_to_nm("--start", given(args.start))?;
    let end = mm_to_nm("--end", given(args.end))?;
    let step = mm_to_nm("--step", given(args.step))?;
    sequencer::positions(start, end, step).map_err(|err| err.to_string())
}

/// Stops or pauses the run when the process is signalled, until `finished`.
/// The cancel flag is only read: a second Ctrl-C must still end the process.
fn forward_signals(signals: &Signals, control: &RunControl, finished: &AtomicBool) {
    while !finished.load(Ordering::Relaxed) {
        if signals.cancel.load(Ordering::Relaxed) {
            if let Err(err) = control.stop() {
                eprintln!("warning: the axis did not acknowledge the stop: {err}");
            }
            return;
        }
        if signals.pause.swap(false, Ordering::Relaxed) {
            control.toggle_pause();
        }
        std::thread::sleep(SIGNAL_POLL);
    }
}

fn report_event(event: Event) {
    match event {
        Event::Paused => eprintln!("paused; send SIGUSR1 to resume"),
        Event::Resumed => eprintln!("resumed"),
        Event::Position {
            index,
            count,
            value,
            unit,
        } => eprintln!(
            "second axis position {} of {count}: {value} {unit}",
            index + 1
        ),
        Event::Shot {
            done,
            total,
            record,
            missed,
        } => eprintln!("{}", shot_line(done, total, &record, missed.as_deref())),
        Event::Scored { done, total } => {
            eprintln!("checking sharpness: frame {done} of {total}");
        }
        // The passes are printed once the run ends.
        Event::Gaps(_) => {}
        Event::Rejected(rejected) => {
            eprintln!("{}", rejected_line(&rejected.path, &rejected.reason));
        }
    }
}

/// A logged shot in words; `missed` is why no frame arrived for it.
fn shot_line(done: usize, total: usize, record: &ShotRecord, missed: Option<&str>) -> String {
    let pass = if record.pass > 0 {
        format!("re-shoot pass {}: ", record.pass)
    } else {
        String::new()
    };
    let frame = match (&record.frame, missed) {
        (Some(name), _) => format!(", {name}"),
        (None, Some(detail)) => format!(", no frame arrived ({detail})"),
        (None, None) => String::new(),
    };
    format!(
        "{pass}shot {done} of {total}: target {} nm, at {} nm{frame}",
        record.target_nm, record.reported_nm,
    )
}

/// `argv` with `--resume` and its name replaced by `--resume <run folder name>`.
fn resume_command(argv: &[String], run: &Path) -> String {
    let mut kept = Vec::with_capacity(argv.len());
    let mut rest = argv.iter().peekable();
    while let Some(arg) = rest.next() {
        if arg == "--resume" {
            rest.next_if(|name| !name.starts_with('-'));
        } else if !arg.starts_with("--resume=") {
            kept.push(arg.clone());
        }
    }
    format!("{} {}", job::resume_recipe(&kept), run_name(run))
}

/// The exit code and message of a failed run in `run`. A stop and a device
/// failure name the command that continues the run, when `unfinished` says
/// `--resume` can: a run whose shots are all taken is not unfinished.
fn failure(err: &SequenceError, argv: &[String], run: &Path, unfinished: bool) -> (u8, String) {
    let resumable = unfinished
        && matches!(
            err,
            SequenceError::Stopped { .. } | SequenceError::Device { .. }
        );
    let message = if resumable {
        format!("{err}; resume with: {}", resume_command(argv, run))
    } else {
        err.to_string()
    };
    match err {
        SequenceError::Stopped { .. } => (EXIT_STOPPED, message),
        _ => (1, message),
    }
}

impl DirArgs {
    /// `--profile-dir`, else the profile folder in the per-user configuration folder.
    fn resolve(&self) -> Result<PathBuf, String> {
        self.profile_dir
            .clone()
            .or_else(|| rig::profile_dir(focusforge_diagnostics::config_dir_from_env().as_deref()))
            .ok_or_else(|| "no per-user configuration folder; pass --profile-dir".to_string())
    }
}

impl RigArgs {
    /// The profile `--profile` names, if any.
    fn profile(&self) -> Result<Option<Profile>, String> {
        let Some(name) = &self.profile else {
            return Ok(None);
        };
        let dir = self.dir.resolve()?;
        profile::load(&dir, name)
            .map(Some)
            .map_err(|err| err.to_string())
    }

    /// Connects the backend and settings the flags and the profile select, a
    /// flag beating the profile, then attaches the profile's trigger and
    /// frame-source parts.
    fn open(
        &self,
        profile: Option<&Profile>,
        out: &Path,
        span_nm: Option<(i64, i64)>,
    ) -> Result<Rig, OpenError> {
        self.connect(
            profile,
            profile.and_then(|p| p.trigger.as_ref()),
            profile.and_then(|p| p.frames.as_ref()),
            out,
            span_nm,
        )
    }

    /// Connects the backend and settings the flags and the profile select,
    /// with the backend's own trigger and frame source.
    fn open_rail(
        &self,
        profile: Option<&Profile>,
        out: &Path,
        span_nm: Option<(i64, i64)>,
    ) -> Result<Rig, OpenError> {
        self.connect(profile, None, None, out, span_nm)
    }

    /// Opens the rig; a driver not yet confirmed is run only once
    /// `--confirm-driver` or the terminal answers yes, and is then remembered.
    fn connect(
        &self,
        profile: Option<&Profile>,
        trigger: Option<&Part>,
        frames: Option<&Part>,
        out: &Path,
        span_nm: Option<(i64, i64)>,
    ) -> Result<Rig, OpenError> {
        let backend = self
            .backend
            .as_deref()
            .or(profile.map(|p| p.backend.as_str()))
            .ok_or_else(|| OpenError::Settings {
                key: "backend".to_string(),
                detail: "give --backend or --profile".to_string(),
            })?;
        let mut settings = profile
            .map(|p| p.backend_settings.clone())
            .unwrap_or_default();
        if let Some(folder) = &self.simulator_frames {
            settings.insert(
                "frames".to_string(),
                toml::Value::String(folder.to_string_lossy().into_owned()),
            );
        }
        let list = rig::drivers_list(focusforge_diagnostics::config_dir_from_env().as_deref());
        let ctx = OpenContext {
            out_dir: out,
            span_nm,
            confirmed_drivers: list.as_deref(),
        };
        let open = || rig::open_rig(backend, &settings, trigger, frames, &ctx);
        match open() {
            #[cfg(feature = "capture-process")]
            Err(OpenError::UnconfirmedDriver { path, hash }) => {
                if !self.confirm_driver && !ask_to_run(&path, &hash) {
                    return Err(OpenError::UnconfirmedDriver { path, hash });
                }
                rig::confirm_driver(&ctx, path, hash)?;
                open()
            }
            opened => opened,
        }
    }
}

/// Asks on the terminal whether the driver may run; off a terminal the
/// answer is no.
#[cfg(feature = "capture-process")]
fn ask_to_run(path: &Path, hash: &str) -> bool {
    let stdin = std::io::stdin();
    if !stdin.is_terminal() {
        return false;
    }
    eprint!(
        "The driver {} (blake3 {hash}) has not run before.\n\
         It runs with your rights, without a sandbox. Run it and remember it? [y/N] ",
        path.display()
    );
    let mut answer = String::new();
    stdin.read_line(&mut answer).is_ok()
        && matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes")
}

fn open_message(err: &OpenError) -> String {
    match err {
        OpenError::Settings { key, .. } if key == "frames" => {
            format!(
                "{err}; pass --simulator-frames <DIR> or save it in the profile with --backend-set frames=<DIR>"
            )
        }
        OpenError::UnconfirmedDriver { .. } => {
            format!("{err}; pass --confirm-driver to run it and remember it")
        }
        _ => err.to_string(),
    }
}

/// The values of `schema` from the profile's mechanics, with `--set` over them.
fn mechanics(
    profile: Option<&Profile>,
    schema: &[ParamDesc],
    set: &[(String, String)],
) -> Result<ParamValues, String> {
    parse_settings(schema, set)
        .and_then(|flags| profile::layer_mechanics(profile, schema, flags))
        .map_err(|violations| {
            violations
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("\n")
        })
}

fn sequencer_settings(values: ParamValues) -> Result<Settings, String> {
    let resolved = params::resolve_in(&SEQUENCER_PARAMS, &values, None, &host::snapshot())
        .map_err(|err| err.to_string())?;
    Ok(Settings::from_values(&params::resolved_values(&resolved)))
}

/// The parameters of `capture run`: the sequencer's, the re-shoot limit and
/// the second-axis plan.
fn run_schema() -> Vec<ParamDesc> {
    SEQUENCER_PARAMS
        .iter()
        .chain(RESHOOT_PARAMS.iter())
        .chain(SECOND_AXIS_PARAMS.iter())
        .cloned()
        .collect()
}

fn reshoot_passes(values: &ParamValues) -> Result<u32, String> {
    let resolved = params::resolve_in(&RESHOOT_PARAMS, values, None, &host::snapshot())
        .map_err(|err| err.to_string())?;
    Ok(reshoot::passes_from_values(&params::resolved_values(
        &resolved,
    )))
}

fn second_axis_plan(values: &ParamValues) -> Result<Option<Plan>, String> {
    let resolved = params::resolve_in(&SECOND_AXIS_PARAMS, values, None, &host::snapshot())
        .map_err(|err| err.to_string())?;
    Ok(Plan::from_values(&params::resolved_values(&resolved)))
}

/// The one sequencer parameter `capture test` reads.
fn timeout_schema() -> Vec<ParamDesc> {
    SEQUENCER_PARAMS
        .iter()
        .filter(|desc| desc.id == "frame_timeout_s")
        .cloned()
        .collect()
}

fn step_json(step: &Step) -> serde_json::Value {
    let (status, detail) = match &step.status {
        StepStatus::Passed(detail) => ("passed", detail.clone()),
        StepStatus::Failed { outcome, detail } => ("failed", format!("{outcome}: {detail}")),
        StepStatus::NotChecked(why) => ("not-checked", why.clone()),
    };
    json!({"step": step.name, "status": status, "detail": detail})
}

fn run_test(args: &TestArgs) -> ExitCode {
    let profile = match args.rig.profile() {
        Ok(profile) => profile,
        Err(message) => return crate::fail(message),
    };
    let timeout = match mechanics(profile.as_ref(), &timeout_schema(), &args.set.set)
        .and_then(sequencer_settings)
    {
        Ok(settings) => settings.frame_timeout,
        Err(message) => return crate::fail(message),
    };
    let (out, scratch) = match &args.out {
        Some(dir) => (dir.clone(), false),
        None => (
            std::env::temp_dir().join(format!("focusforge-capture-test-{}", std::process::id())),
            true,
        ),
    };
    let result = match args.rig.open(profile.as_ref(), &out, None) {
        Ok(rig) => {
            let report = connection_test(&rig, timeout, |step| {
                if !args.json {
                    println!("{step}");
                }
            });
            Ok((
                report.steps,
                report.outcome,
                report.clock_offset_s,
                report.rejected,
            ))
        }
        Err(err) => match rig::connect_outcome(&err) {
            None => Err(open_message(&err)),
            Some(outcome) => {
                let step = Step {
                    name: "connect",
                    status: StepStatus::Failed {
                        outcome,
                        detail: err.to_string(),
                    },
                };
                if !args.json {
                    println!("{step}");
                }
                Ok((vec![step], outcome, None, Vec::new()))
            }
        },
    };
    if scratch {
        let _ = std::fs::remove_dir_all(&out);
    }
    let (steps, outcome, offset, rejected) = match result {
        Ok(done) => done,
        Err(message) => return crate::fail(message),
    };
    let mut saved = None;
    if outcome == Outcome::Ok
        && let Some(offset) = offset
        && let (Some(name), Some(profile)) = (&args.rig.profile, &profile)
        && profile
            .frames
            .as_ref()
            .is_some_and(|f| f.backend == "folder")
    {
        let rounded = (offset * 1000.0).round() / 1000.0;
        let written = args.rig.dir.resolve().and_then(|dir| {
            profile::set_frames_setting(&dir, name, "clock_offset_s", rounded.into())
                .map_err(|err| err.to_string())
        });
        match written {
            Ok(file) => saved = Some((name, rounded, file)),
            Err(message) => return crate::fail(message),
        }
    }
    let verdict = verdict(&steps, outcome);
    if args.json {
        let mut object = json!({
            "steps": steps.iter().map(step_json).collect::<Vec<_>>(),
            "summary": verdict.to_string(),
            "outcome": outcome.id(),
        });
        if let Some(offset) = offset {
            object["clock_offset_s"] = json!(offset);
        }
        if !rejected.is_empty() {
            object["rejected"] = rejected
                .iter()
                .map(|r| json!({"file": rejected_label(&r.path), "reason": r.reason}))
                .collect();
        }
        if let Some((_, _, file)) = &saved {
            object["saved_to"] = json!(file.display().to_string());
        }
        print_json(&object);
    } else {
        for r in &rejected {
            report_rejected(false, &r.path, &r.reason);
        }
        if let Some((name, value, _)) = &saved {
            println!("saved clock_offset_s = {value} in profile {name}");
        }
        println!("result: {verdict}");
        println!("outcome: {outcome}");
    }
    if outcome == Outcome::Ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn run_jog(args: &JogArgs) -> ExitCode {
    let profile = match args.rig.profile() {
        Ok(profile) => profile,
        Err(message) => return crate::fail(message),
    };
    let values = match mechanics(profile.as_ref(), &JOG_PARAMS, &args.set.set) {
        Ok(values) => values,
        Err(message) => return crate::fail(message),
    };
    let out = std::env::temp_dir().join(format!("focusforge-capture-jog-{}", std::process::id()));
    let rig = args.rig.open_rail(profile.as_ref(), &out, None);
    let _ = std::fs::remove_dir_all(&out);
    let rig = match rig {
        Ok(rig) => rig,
        Err(err) => return crate::fail(open_message(&err)),
    };
    match jog(&*rig.axis, args.by, jog_step_nm(&values, args.fine)) {
        Ok(moved) => {
            println!("position: {} nm (was {} nm)", moved.to_nm, moved.from_nm);
            if moved.raised {
                println!(
                    "note: the step was raised to the rail's minimum step of {} nm",
                    moved.step_nm
                );
            }
            ExitCode::SUCCESS
        }
        Err(err) => crate::fail(err),
    }
}

fn run_profile(command: ProfileCommand) -> ExitCode {
    let result = match command {
        ProfileCommand::Save(args) => save_profile(&args),
        ProfileCommand::List(dir) => dir.resolve().and_then(|dir| {
            let names = profile::list(&dir).map_err(|err| err.to_string())?;
            for name in names {
                println!("{name}");
            }
            Ok(())
        }),
        ProfileCommand::Show(args) => args.dir.resolve().and_then(|dir| {
            profile::load(&dir, &args.name).map_err(|err| err.to_string())?;
            let file = profile::path(&dir, &args.name).map_err(|err| err.to_string())?;
            let text = std::fs::read_to_string(&file)
                .map_err(|err| format!("{}: {err}", file.display()))?;
            print!("{text}");
            Ok(())
        }),
        ProfileCommand::Remove(args) => args.dir.resolve().and_then(|dir| {
            profile::remove(&dir, &args.name).map_err(|err| err.to_string())?;
            println!("removed {}", args.name);
            Ok(())
        }),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => crate::fail(message),
    }
}

fn save_profile(args: &SaveArgs) -> Result<(), String> {
    let schema = profile::mechanics_schema();
    let mechanics = parse_settings(&schema, &args.set.set).map_err(|violations| {
        violations
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n")
    })?;
    let backend_settings = args
        .backend_set
        .iter()
        .map(|(key, text)| (key.clone(), profile::setting_value(text)))
        .collect();
    let part = |id: &Option<String>, set: &[(String, String)]| {
        id.as_ref().map(|id| Part {
            backend: id.clone(),
            settings: set
                .iter()
                .map(|(key, text)| (key.clone(), profile::setting_value(text)))
                .collect(),
        })
    };
    let profile = Profile {
        backend: args.backend.clone(),
        backend_settings,
        trigger: part(&args.trigger, &args.trigger_set),
        frames: part(&args.frames, &args.frames_set),
        mechanics,
    };
    let dir = args.dir.resolve()?;
    let file = profile::save(&dir, &args.name, &profile).map_err(|err| err.to_string())?;
    println!("saved {}", file.display());
    Ok(())
}

#[cfg(all(test, feature = "capture-simulator"))]
mod tests {
    use super::*;
    use focusforge_capture::reshoot::Coverage;
    use focusforge_core::project::capture_log::PositionProvenance;

    const RESUME: &str = "resume with: focusforge-cli capture run -o out --resume live-stack-x";

    fn argv() -> Vec<String> {
        ["focusforge-cli", "capture", "run", "-o", "out"]
            .map(String::from)
            .to_vec()
    }

    /// Runs three shots on a simulated rig with `fault` armed through its
    /// `fault` setting.
    fn faulted_run(fault: &str) -> SequenceError {
        let out = tempfile::tempdir().expect("temporary folder");
        let frames = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/mantis-512/frames");
        let targets = [0, 100_000, 200_000];
        let settings: toml::Table = toml::from_str(&format!(
            "frames = {:?}\nfault = {fault:?}",
            frames.to_string_lossy()
        ))
        .expect("settings parse");
        let rig = rig::open_rig(
            "simulator",
            &settings,
            None,
            None,
            &OpenContext {
                out_dir: out.path(),
                span_nm: Some((0, 200_000)),
                confirmed_drivers: None,
            },
        )
        .expect("connects");
        let settings = Settings {
            settle: Duration::ZERO,
            prerun_nm: 100_000,
            post_shot: Duration::ZERO,
            frame_timeout: Duration::from_millis(200),
        };
        let control = RunControl::new(rig.axis.clone());
        sequencer::run(
            &rig,
            &targets,
            &settings,
            out.path(),
            false,
            &control,
            |_| {},
        )
        .expect_err("the armed fault ends the run")
    }

    #[test]
    fn capture_run_refused_move_exits_1_and_prints_the_resume_line() {
        let err = faulted_run("refuse-move");
        let (code, message) = failure(&err, &argv(), Path::new("out/live-stack-x"), true);
        assert_eq!(code, 1);
        assert!(message.contains("refused move"), "{message}");
        assert!(message.ends_with(RESUME), "{message}");
    }

    #[test]
    fn capture_run_trigger_failure_exits_1_and_prints_the_resume_line() {
        let err = faulted_run("trigger-failed");
        let (code, message) = failure(&err, &argv(), Path::new("out/live-stack-x"), true);
        assert_eq!(code, 1);
        assert!(message.contains("trigger failed"), "{message}");
        assert!(message.ends_with(RESUME), "{message}");
    }

    #[test]
    fn capture_run_frame_timeout_exits_1_and_prints_the_resume_line() {
        let err = faulted_run("no-frame-arrived");
        let (code, message) = failure(&err, &argv(), Path::new("out/live-stack-x"), true);
        assert_eq!(code, 1);
        assert!(message.contains("no frame arrived"), "{message}");
        assert!(message.ends_with(RESUME), "{message}");
    }

    #[test]
    fn capture_run_names_a_shot_without_a_frame() {
        let record = |pass, frame: Option<&str>| ShotRecord {
            index: 0,
            pass,
            target_nm: 2_000,
            reported_nm: 1_999,
            provenance: PositionProvenance::Counted,
            unix_ms: 0,
            frame: frame.map(str::to_string),
            second_axis: None,
        };
        let shot = "shot 3 of 5: target 2000 nm, at 1999 nm";
        assert_eq!(
            shot_line(3, 5, &record(0, None), Some("no frame within 1s")),
            format!("{shot}, no frame arrived (no frame within 1s)")
        );
        assert_eq!(
            shot_line(3, 5, &record(2, None), Some("late")),
            format!("re-shoot pass 2: {shot}, no frame arrived (late)")
        );
        assert_eq!(
            shot_line(3, 5, &record(0, Some("a.tif")), None),
            format!("{shot}, a.tif")
        );
        // A rig without a frame source.
        assert_eq!(shot_line(3, 5, &record(0, None), None), shot);

        // What the exit code asks: a missing frame alone leaves the run incomplete.
        let coverage = Coverage {
            passes: Vec::new(),
            remaining: Vec::new(),
            missing_nm: vec![2_000],
        };
        assert!(!coverage.complete());
    }

    #[test]
    fn capture_run_stop_exits_130_and_a_refusal_prints_no_resume_line() {
        let stopped = SequenceError::Stopped { done: 2, total: 5 };
        let (code, message) = failure(&stopped, &argv(), Path::new("out/live-stack-x"), true);
        assert_eq!(code, 130);
        assert!(
            message.starts_with("stopped after 2 of 5 shots"),
            "{message}"
        );
        assert!(message.ends_with(RESUME), "{message}");

        let refused = SequenceError::NoLog(PathBuf::from("out"));
        let (code, message) = failure(&refused, &argv(), Path::new("out/live-stack-x"), true);
        assert_eq!(code, 1);
        assert!(!message.contains("resume with"), "{message}");
    }

    #[test]
    fn capture_run_stop_after_the_main_pass_prints_no_resume_line() {
        let run = Path::new("out/live-stack-x");
        let stopped = SequenceError::Stopped { done: 5, total: 5 };
        let (code, message) = failure(&stopped, &argv(), run, false);
        assert_eq!(code, 130);
        assert_eq!(message, "stopped after 5 of 5 shots");

        let device = faulted_run("refuse-move");
        let (code, message) = failure(&device, &argv(), run, false);
        assert_eq!(code, 1);
        assert!(!message.contains("resume with"), "{message}");

        let (_, message) = failure(&stopped, &argv(), run, true);
        assert!(message.ends_with(RESUME), "{message}");
        let (_, message) = failure(&device, &argv(), run, true);
        assert!(message.ends_with(RESUME), "{message}");
    }
}

#[cfg(test)]
mod device_listing {
    use focusforge_capture_backends::{DeviceList, FoundDevice};

    use super::device_lines;

    fn device(value: &str, detail: &str, automatic: bool) -> FoundDevice {
        FoundDevice {
            value: value.to_string(),
            detail: detail.to_string(),
            automatic,
        }
    }

    #[test]
    fn capture_devices_marks_the_automatic_device_and_adds_no_reason_line() {
        let list = DeviceList {
            devices: vec![
                device("/dev/ttyUSB0", "0403:6001 · FT232R USB UART · FTDI", true),
                device("/dev/ttyUSB1", "1a86:7523", false),
            ],
            reason: None,
        };
        assert_eq!(
            device_lines(&list),
            [
                "/dev/ttyUSB0  0403:6001 · FT232R USB UART · FTDI  (automatic)",
                "/dev/ttyUSB1  1a86:7523",
            ]
        );
    }

    #[test]
    fn capture_devices_prints_why_none_is_automatic_after_the_devices() {
        let list = DeviceList {
            devices: vec![device("AA:00:00:00:00:01", "", false)],
            reason: Some("no WeMacro controller found over Bluetooth within 10 s; x".to_string()),
        };
        assert_eq!(
            device_lines(&list),
            [
                "AA:00:00:00:00:01",
                "no automatic choice: no WeMacro controller found over Bluetooth within 10 s; x",
            ]
        );
    }

    #[test]
    fn capture_devices_says_when_nothing_was_found() {
        let none = DeviceList {
            devices: Vec::new(),
            reason: None,
        };
        assert_eq!(device_lines(&none), ["no device found"]);
        let none = DeviceList {
            devices: Vec::new(),
            reason: Some("plug it in".to_string()),
        };
        assert_eq!(
            device_lines(&none),
            ["no device found", "no automatic choice: plug it in"]
        );
    }

    #[test]
    fn capture_devices_prints_a_list_without_mark_or_reason_as_the_ports_alone() {
        let list = DeviceList {
            devices: vec![device("COM3", "2341:0043 · Arduino LLC", false)],
            reason: None,
        };
        assert_eq!(device_lines(&list), ["COM3  2341:0043 · Arduino LLC"]);
    }
}
