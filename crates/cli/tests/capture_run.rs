// SPDX-License-Identifier: GPL-3.0-or-later

//! `capture run` on the simulated rig: refusals, the position log, the
//! summary, the help listing, and an interrupted run that resumes.

#![cfg(feature = "capture-simulator")]

mod common;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Output;

use focusforge_capture::sequencer::SEQUENCER_PARAMS;
use focusforge_core::params::ParamValue;
use focusforge_core::project::capture_log::{self, CAPTURE_LOG, CaptureLog};

/// No waiting: the shots of a series follow each other at the rail's speed.
const QUICK: [&str; 6] = [
    "--set",
    "settle_s=0",
    "--set",
    "prerun_mm=0.1",
    "--set",
    "post_shot_s=0",
];

/// Prefix of the run folder a `capture run` makes in its output folder.
const RUN: &str = "live-stack";

fn run_dir(parent: &Path) -> PathBuf {
    common::only_run_dir(parent, RUN)
}

fn frames_dir() -> PathBuf {
    common::mantis_512_dir().join("frames")
}

fn path_arg(path: &Path) -> &str {
    path.to_str().expect("a UTF-8 path")
}

fn series(out: &Path, range: [&str; 3], rest: &[&str]) -> Vec<String> {
    let [start, end, step] = range;
    let mut args: Vec<String> = [
        "capture",
        "run",
        "--backend",
        "simulator",
        "--simulator-frames",
        path_arg(&frames_dir()),
        "--start",
        start,
        "--end",
        end,
        "--step",
        step,
        "-o",
        path_arg(out),
    ]
    .map(String::from)
    .to_vec();
    args.extend(rest.iter().map(ToString::to_string));
    args
}

fn run(test: &str, args: &[&str]) -> Output {
    common::cli_bin(test)
        .args(args)
        .output()
        .expect("the CLI binary starts")
}

fn run_series(test: &str, out: &Path, range: [&str; 3], rest: &[&str]) -> Output {
    common::cli_bin(test)
        .args(series(out, range, rest))
        .output()
        .expect("the CLI binary starts")
}

fn quick_and(extra: &'static str) -> Vec<&'static str> {
    [&QUICK[..], &[extra]].concat()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn log_of(out: &Path) -> CaptureLog {
    capture_log::read(&out.join(CAPTURE_LOG)).expect("the capture log parses")
}

fn frame_files(out: &Path) -> BTreeSet<String> {
    std::fs::read_dir(out)
        .expect("the output folder exists")
        .filter_map(Result::ok)
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with("frame-"))
        .collect()
}

fn golden_targets() -> Vec<i64> {
    (0..=20).map(|i| i * 100_000).collect()
}

#[test]
fn capture_run_help_lists_every_parameter() {
    let output = run("capture_run_help", &["capture", "run", "--help"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let text = String::from_utf8_lossy(&output.stdout).into_owned();
    for flag in [
        "--backend",
        "--start",
        "--end",
        "--step",
        "--out",
        "--simulator-frames",
        "--set",
        "--resume",
        "--json",
    ] {
        assert!(text.contains(flag), "missing `{flag}` in:\n{text}");
    }
    assert!(text.contains("--resume [NAME]"), "{text}");
    assert!(text.contains("live-stack-"), "{text}");
    assert!(!text.contains("restart"), "{text}");
    for desc in SEQUENCER_PARAMS.iter() {
        let ParamValue::Float(default) = desc.default else {
            panic!("{} is a float", desc.id);
        };
        let line = text
            .lines()
            .find(|l| l.trim_start().starts_with(&desc.id))
            .unwrap_or_else(|| panic!("no line for {} in:\n{text}", desc.id));
        assert!(line.contains(&desc.label), "{line}");
        assert!(line.contains(&format!("default {default}")), "{line}");
    }
}

#[test]
fn capture_run_takes_the_golden_range_and_reports_it() {
    let out = common::tmp_dir("capture_run_golden");
    let output = run_series(
        "capture_run_golden",
        &out,
        ["0", "2", "0.1"],
        &quick_and("--json"),
    );
    assert!(output.status.success(), "{}", stderr(&output));

    let summary: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("stdout is one JSON object");
    assert_eq!(summary["status"], "completed");
    assert_eq!(summary["shots"], 21);
    assert_eq!(summary["total"], 21);
    let run = run_dir(&out);
    assert_eq!(summary["output"], path_arg(&run));
    assert_eq!(summary["log"], path_arg(&run.join(CAPTURE_LOG)));

    let log = log_of(&run);
    assert_eq!(log.targets_nm, golden_targets());
    assert_eq!(log.shots.len(), 21);
    assert_eq!(frame_files(&run).len(), 21);
    for (i, shot) in log.shots.iter().enumerate() {
        assert_eq!(shot.index, i);
        assert_eq!(shot.target_nm, golden_targets()[i]);
        assert_eq!(
            shot.frame.as_deref(),
            Some(format!("frame-{i:04}.tif").as_str())
        );
    }
    let progress = stderr(&output);
    assert!(progress.contains("shot 21 of 21"), "{progress}");
}

#[test]
fn capture_run_prints_a_text_summary_without_json() {
    let out = common::tmp_dir("capture_run_text");
    let output = run_series("capture_run_text", &out, ["0", "0.2", "0.1"], &QUICK);
    assert!(output.status.success(), "{}", stderr(&output));
    let text = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(text.contains("completed: 3 of 3 shots"), "{text}");
}

#[test]
fn capture_run_takes_one_shot_when_start_equals_end() {
    let out = common::tmp_dir("capture_run_single");
    let output = run_series("capture_run_single", &out, ["1", "1", "0.1"], &QUICK);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(log_of(&run_dir(&out)).targets_nm, [1_000_000]);
    assert_eq!(frame_files(&run_dir(&out)).len(), 1);
}

#[test]
fn capture_run_descends_from_a_negative_start() {
    let out = common::tmp_dir("capture_run_descending");
    let output = run_series("capture_run_descending", &out, ["-1", "-2", "0.5"], &QUICK);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(
        log_of(&run_dir(&out)).targets_nm,
        [-1_000_000, -1_500_000, -2_000_000]
    );
}

#[test]
fn capture_run_refuses_what_the_axis_cannot_run_before_any_move() {
    let cases: [([&str; 3], &[&str], &str); 6] = [
        (["0", "1", "0"], &QUICK, "step must be positive"),
        (["0", "1", "-0.1"], &QUICK, "step must be positive"),
        (
            ["0", "1", "0.0005"],
            &QUICK,
            "below the axis's minimum step",
        ),
        (["0", "200", "50"], &QUICK, "outside the axis travel"),
        (
            ["-9.9", "-9", "0.3"],
            &["--set", "prerun_mm=0.5", "--set", "settle_s=0"],
            "prerun point",
        ),
        (["0", "nan", "0.1"], &QUICK, "finite"),
    ];
    for (i, (range, rest, expected)) in cases.iter().enumerate() {
        let name = format!("capture_run_refusal_{i}");
        let out = common::tmp_dir(&name);
        let output = run_series(&name, &out, *range, rest);
        let message = stderr(&output);
        assert_eq!(output.status.code(), Some(1), "{range:?}: {message}");
        assert!(message.contains(expected), "{range:?}: {message}");
        for dir in common::run_dirs(&out, RUN) {
            assert!(!dir.join(CAPTURE_LOG).exists(), "{range:?} wrote a log");
            assert!(frame_files(&dir).is_empty(), "{range:?} moved and shot");
        }
    }
}

#[test]
fn capture_run_refuses_a_bad_backend_and_missing_frames() {
    let out = common::tmp_dir("capture_run_backend");
    let range = [
        "--start",
        "0",
        "--end",
        "1",
        "--step",
        "0.1",
        "-o",
        path_arg(&out),
    ];
    let output = run(
        "capture_run_backend",
        &[&["capture", "run", "--backend", "nonesuch"][..], &range].concat(),
    );
    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    assert!(stderr(&output).contains("simulator"), "{}", stderr(&output));

    let output = run(
        "capture_run_no_frames",
        &[&["capture", "run", "--backend", "simulator"][..], &range].concat(),
    );
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert!(
        stderr(&output).contains("--simulator-frames"),
        "{}",
        stderr(&output)
    );
}

#[cfg(unix)]
#[test]
fn capture_run_interrupt_exits_130_and_the_resume_line_finishes_the_series() {
    use std::io::{BufRead, BufReader};
    use std::process::{Command, Stdio};
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    let out = common::tmp_dir("capture_run_sigint");
    let args = series(
        &out,
        ["0", "2", "0.1"],
        &["--set", "settle_s=0.2", "--set", "prerun_mm=0.1"],
    );
    let mut child = common::cli_bin("capture_run_sigint")
        .args(&args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("the CLI binary starts");
    let stderr_pipe = child.stderr.take().expect("stderr is piped");
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stderr_pipe).lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    let mut lines = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(60);
    while !lines.iter().any(|l: &String| l.starts_with("shot 3 of 21")) {
        let left = deadline.saturating_duration_since(Instant::now());
        lines.push(rx.recv_timeout(left).expect("the third shot is reported"));
    }
    let signalled = Command::new("kill")
        .args(["-INT", &child.id().to_string()])
        .status()
        .expect("kill starts");
    assert!(signalled.success());
    let status = child.wait().expect("the run ends");
    lines.extend(rx.iter());
    assert_eq!(status.code(), Some(130), "{lines:?}");

    let resume = lines
        .iter()
        .find_map(|l| {
            l.split_once("resume with: ")
                .map(|(_, rest)| rest.to_string())
        })
        .unwrap_or_else(|| panic!("no resume line in {lines:?}"));
    let run = run_dir(&out);
    let name = run.file_name().unwrap().to_string_lossy().into_owned();
    assert!(resume.ends_with(&format!(" --resume {name}")), "{resume}");
    let partial = log_of(&run).shots.len();
    assert!(
        (3..21).contains(&partial),
        "{partial} shots before the resume"
    );

    let mut words = resume.split_whitespace();
    let program = words.next().expect("the recipe names the program");
    let finished = Command::new(program)
        .args(words)
        .env("FOCUSFORGE_DATA_DIR", out.join("data"))
        .output()
        .expect("the resume line runs");
    assert!(finished.status.success(), "{}", stderr(&finished));

    let log = log_of(&run);
    let targets: Vec<i64> = log.shots.iter().map(|s| s.target_nm).collect();
    assert_eq!(targets, golden_targets());
    assert_eq!(frame_files(&run).len(), 21);
}

/// Saves the profile `gap` over frames laid on 0.1 to 7.1 mm, so the seven
/// shots of `0..7` step 1.1666667 skip fixture frame 4.
fn gap_profile(test: &str, profiles: &Path, extra: &[&str]) {
    let mut args = vec![
        "capture".to_string(),
        "profile".to_string(),
        "save".to_string(),
        "gap".to_string(),
        "--profile-dir".to_string(),
        path_arg(profiles).to_string(),
        "--backend".to_string(),
        "simulator".to_string(),
        "--backend-set".to_string(),
        format!("frames={}", path_arg(&frames_dir())),
        "--backend-set".to_string(),
        "frames_span_mm=[0.1,7.1]".to_string(),
    ];
    for setting in extra {
        args.extend(["--backend-set".to_string(), (*setting).to_string()]);
    }
    let saved = common::cli_bin(test)
        .args(&args)
        .output()
        .expect("the CLI binary starts");
    assert!(saved.status.success(), "{}", stderr(&saved));
}

fn gap_run(test: &str, profiles: &Path, out: &Path, rest: &[&str]) -> Output {
    common::cli_bin(test)
        .args([
            "capture",
            "run",
            "--profile",
            "gap",
            "--profile-dir",
            path_arg(profiles),
            "--start",
            "0",
            "--end",
            "7",
            "--step",
            "1.1666667",
            "-o",
            path_arg(out),
            "--set",
            "settle_s=0",
            "--set",
            "post_shot_s=0",
        ])
        .args(rest)
        .output()
        .expect("the CLI binary starts")
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn highest_pass(out: &Path) -> u32 {
    log_of(&run_dir(out))
        .shots
        .iter()
        .map(|s| s.pass)
        .max()
        .unwrap()
}

#[test]
fn capture_reshoot_retry_limit() {
    let test = "capture_reshoot_retry_limit";
    let base = common::tmp_dir(test);
    let (closing, persisting) = (base.join("closing"), base.join("persisting"));
    gap_profile(test, &closing, &[]);
    gap_profile(test, &persisting, &["defocus_after=7"]);

    for value in ["reshoot_passes=11", "reshoot_passes=-1"] {
        let out = base.join("refused");
        let output = gap_run(test, &closing, &out, &["--set", value]);
        assert_eq!(output.status.code(), Some(1), "{value}");
        assert!(
            stderr(&output).contains("reshoot_passes"),
            "{}",
            stderr(&output)
        );
        for dir in common::run_dirs(&out, RUN) {
            assert!(!dir.join(CAPTURE_LOG).exists(), "{value} wrote a log");
        }
    }

    let off = base.join("off");
    let output = gap_run(test, &closing, &off, &["--set", "reshoot_passes=0"]);
    assert_eq!(output.status.code(), Some(3), "{}", stderr(&output));
    let text = stdout(&output);
    assert!(text.contains("step too large between"), "{text}");
    assert!(
        text.contains("focus gaps remain after 0 re-shoot passes"),
        "{text}"
    );
    assert!(!text.contains("re-shoot pass 1"), "{text}");
    assert_eq!(highest_pass(&off), 0);

    let closed = base.join("closed");
    let output = gap_run(test, &closing, &closed, &[]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let text = stdout(&output);
    assert!(text.contains("re-shoot pass 1: "), "{text}");
    assert!(text.contains("focus gaps closed"), "{text}");
    let log = stderr(&output);
    let lines: Vec<&str> = log.lines().collect();
    let line_of = |from: usize, prefix: &str| {
        lines[from..]
            .iter()
            .position(|l| l.starts_with(prefix))
            .map(|at| from + at)
            .unwrap_or_else(|| panic!("no `{prefix}` line after {from} in:\n{log}"))
    };
    let last_main_shot = lines.iter().rposition(|l| l.starts_with("shot ")).unwrap();
    let check = line_of(last_main_shot, "checking sharpness: frame 1 of");
    let pass_shot = line_of(check, "re-shoot pass 1: shot 1 of");
    line_of(pass_shot, "checking sharpness: frame 1 of");
    assert_eq!(highest_pass(&closed), 1);

    let stuck = base.join("stuck");
    let output = gap_run(test, &persisting, &stuck, &["--json"]);
    assert_eq!(output.status.code(), Some(3), "{}", stderr(&output));
    let summary: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("stdout is one JSON object");
    assert_eq!(summary["coverage"]["passes"].as_array().unwrap().len(), 3);
    assert!(
        !summary["coverage"]["remaining"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert_eq!(highest_pass(&stuck), 3);
}

#[test]
fn capture_reshoot_persisting_gap_names_each_remaining_gap() {
    let test = "capture_reshoot_persisting_gap";
    let base = common::tmp_dir(test);
    gap_profile(test, &base.join("profiles"), &["defocus_after=7"]);
    let output = gap_run(test, &base.join("profiles"), &base.join("out"), &[]);
    assert_eq!(output.status.code(), Some(3), "{}", stderr(&output));
    let text = stdout(&output);
    assert!(text.contains("(rail "), "{text}");
    assert!(
        text.contains("focus gaps remain after 3 re-shoot passes"),
        "{text}"
    );
}

#[test]
fn capture_reshoot_help() {
    let output = run("capture_reshoot_help", &["capture", "run", "--help"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let text = stdout(&output);
    let line = text
        .lines()
        .find(|l| l.trim_start().starts_with("reshoot_passes"))
        .unwrap_or_else(|| panic!("no reshoot_passes line in:\n{text}"));
    assert!(line.contains("default 3"), "{line}");
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(
        flat.contains("Exits 0 when no focus gap remains and every position has a frame, else 3"),
        "{flat}"
    );
}

#[test]
fn capture_second_axis_help() {
    let output = run("capture_second_axis_help", &["capture", "run", "--help"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let text = stdout(&output);
    for id in ["second_axis_start", "second_axis_step", "second_axis_count"] {
        let line = text
            .lines()
            .find(|l| l.trim_start().starts_with(id))
            .unwrap_or_else(|| panic!("no {id} line in:\n{text}"));
        assert!(line.contains("default 0"), "{line}");
    }
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(
        flat.contains("in the second axis's own unit, as the backend reports it"),
        "{flat}"
    );
}

#[test]
fn capture_reshoot_refuses_a_negative_defocus_after() {
    let test = "capture_reshoot_defocus_after";
    let base = common::tmp_dir(test);
    gap_profile(test, &base.join("profiles"), &["defocus_after=-1"]);
    let output = gap_run(test, &base.join("profiles"), &base.join("out"), &[]);
    assert_eq!(output.status.code(), Some(1));
    assert!(
        stderr(&output).contains("defocus_after"),
        "{}",
        stderr(&output)
    );
}

/// `capture run` of the simulator into `out`, resuming `name` (or the one
/// unfinished run) with the range left out.
fn resume_run(test: &str, out: &Path, name: Option<&str>, rest: &[&str]) -> Output {
    let frames = frames_dir();
    let mut args = vec![
        "capture",
        "run",
        "--backend",
        "simulator",
        "--simulator-frames",
        path_arg(&frames),
        "-o",
        path_arg(out),
        "--resume",
    ];
    args.extend(name);
    args.extend(QUICK);
    args.extend(rest);
    run(test, &args)
}

/// Shoots a three-shot run into a new folder of `parent` and returns it.
fn shoot_run(test: &str, parent: &Path) -> PathBuf {
    let before = common::run_dirs(parent, RUN);
    let output = run_series(test, parent, ["0", "0.2", "0.1"], &QUICK);
    assert!(output.status.success(), "{}", stderr(&output));
    common::run_dirs(parent, RUN)
        .into_iter()
        .find(|dir| !before.contains(dir))
        .expect("the run made its folder")
}

/// Cuts the log of `run` back to its first shot, as a stopped run leaves it.
fn cut_to_first_shot(run: &Path) {
    let log = std::fs::read_to_string(run.join(CAPTURE_LOG)).unwrap();
    let cut: String = log.split_inclusive('\n').take(2).collect();
    std::fs::write(run.join(CAPTURE_LOG), cut).unwrap();
}

fn name_of(dir: &Path) -> String {
    dir.file_name().unwrap().to_string_lossy().into_owned()
}

fn main_pass_shots(run: &Path) -> usize {
    log_of(run).shots.iter().filter(|s| s.pass == 0).count()
}

#[test]
fn capture_run_makes_a_subfolder_every_time() {
    let out = common::tmp_dir("capture_run_subfolders");
    std::fs::write(out.join("notes.txt"), b"notes").unwrap();
    std::fs::create_dir(out.join("holiday")).unwrap();
    std::fs::write(out.join("holiday").join("IMG_0001.jpg"), b"jpeg").unwrap();

    let mut printed = Vec::new();
    for round in ["first", "second"] {
        let output = run_series(
            &format!("capture_run_subfolders_{round}"),
            &out,
            ["0", "0.2", "0.1"],
            &QUICK,
        );
        assert!(output.status.success(), "{}", stderr(&output));
        let text = stdout(&output);
        let line = text
            .lines()
            .find_map(|line| line.strip_prefix("output: "))
            .unwrap_or_else(|| panic!("no output line in:\n{text}"));
        printed.push(PathBuf::from(line));
    }

    let runs = common::run_dirs(&out, RUN);
    assert_eq!(runs.len(), 2, "{runs:?}");
    printed.sort();
    assert_eq!(printed, runs, "stdout names each run folder");
    for run in &runs {
        assert_eq!(log_of(run).shots.len(), 3, "{run:?}");
        assert_eq!(frame_files(run).len(), 3, "{run:?}");
    }
    assert!(!out.join(CAPTURE_LOG).exists(), "no log in the parent");
    assert!(frame_files(&out).is_empty(), "no frame in the parent");
    assert_eq!(std::fs::read(out.join("notes.txt")).unwrap(), b"notes");
    assert_eq!(
        std::fs::read(out.join("holiday").join("IMG_0001.jpg")).unwrap(),
        b"jpeg"
    );
}

#[test]
fn capture_run_resume_picks_or_lists() {
    let test = "capture_run_resume_picks";
    // Nothing to resume: refused before the rig opens (the frames are not named).
    let empty = common::tmp_dir("capture_run_resume_none");
    let none = run(
        test,
        &[
            "capture",
            "run",
            "--backend",
            "simulator",
            "-o",
            path_arg(&empty),
            "--resume",
        ],
    );
    assert_eq!(none.status.code(), Some(1), "{}", stderr(&none));
    assert!(
        stderr(&none).contains("there is no unfinished run to resume"),
        "{}",
        stderr(&none)
    );
    assert!(common::run_dirs(&empty, RUN).is_empty());

    // One unfinished run, resumed without a range and with another range.
    let out = common::tmp_dir("capture_run_resume_one");
    let finished = shoot_run(test, &out);
    let first = shoot_run(test, &out);
    cut_to_first_shot(&first);
    let resumed = resume_run(test, &out, None, &[]);
    assert!(resumed.status.success(), "{}", stderr(&resumed));
    assert_eq!(log_of(&first).targets_nm, [0, 100_000, 200_000]);
    assert_eq!(main_pass_shots(&first), 3);
    assert_eq!(
        main_pass_shots(&finished),
        3,
        "a finished run is left alone"
    );

    cut_to_first_shot(&first);
    let other = resume_run(
        test,
        &out,
        None,
        &["--start", "5", "--end", "6", "--step", "0.5"],
    );
    assert!(other.status.success(), "{}", stderr(&other));
    assert_eq!(log_of(&first).targets_nm, [0, 100_000, 200_000]);
    assert_eq!(main_pass_shots(&first), 3);

    // Two unfinished runs: listed, then picked by name.
    let second = shoot_run(test, &out);
    cut_to_first_shot(&first);
    cut_to_first_shot(&second);
    let listed = resume_run(test, &out, None, &[]);
    assert_eq!(listed.status.code(), Some(1), "{}", stderr(&listed));
    let message = stderr(&listed);
    for run in [&first, &second] {
        let line = format!("{}  1 of 3 shots", name_of(run));
        assert!(message.contains(&line), "{line} not in:\n{message}");
    }
    assert_eq!(main_pass_shots(&first), 1, "nothing was shot");

    let picked = resume_run(test, &out, Some(&name_of(&first)), &[]);
    assert!(picked.status.success(), "{}", stderr(&picked));
    assert_eq!(main_pass_shots(&first), 3);
    assert_eq!(
        main_pass_shots(&second),
        1,
        "the other run stays unfinished"
    );

    let unknown = resume_run(test, &out, Some("live-stack-nonesuch"), &[]);
    assert_eq!(unknown.status.code(), Some(1), "{}", stderr(&unknown));
    let message = stderr(&unknown);
    assert!(message.contains("live-stack-nonesuch"), "{message}");
    assert!(
        message.contains(&format!("{}  1 of 3 shots", name_of(&second))),
        "{message}"
    );
    assert_eq!(main_pass_shots(&second), 1);

    // A log directly in the parent is resumed in place.
    let legacy = common::tmp_dir("capture_run_resume_legacy");
    let run = shoot_run(test, &legacy);
    for entry in std::fs::read_dir(&run).unwrap().flatten() {
        std::fs::rename(entry.path(), legacy.join(entry.file_name())).unwrap();
    }
    std::fs::remove_dir(&run).unwrap();
    cut_to_first_shot(&legacy);
    let resumed = resume_run(test, &legacy, None, &[]);
    assert!(resumed.status.success(), "{}", stderr(&resumed));
    assert_eq!(main_pass_shots(&legacy), 3);
}

#[test]
fn capture_status_lists_unfinished_runs() {
    let test = "capture_status_lists";
    let out = common::tmp_dir(test);
    std::fs::write(out.join("notes.txt"), b"notes").unwrap();
    let finished = shoot_run(test, &out);
    let older = shoot_run(test, &out);
    let newer = shoot_run(test, &out);
    cut_to_first_shot(&older);
    cut_to_first_shot(&newer);
    let before = std::fs::read(newer.join(CAPTURE_LOG)).unwrap();

    let status = |extra: &[&str]| {
        let mut args = vec!["capture", "status", "-o", path_arg(&out)];
        args.extend(extra);
        run(test, &args)
    };
    let output = status(&[]);
    assert!(output.status.success(), "{}", stderr(&output));
    let lines: Vec<String> = stdout(&output).lines().map(String::from).collect();
    assert_eq!(
        lines,
        [
            format!("{}  1 of 3 shots", name_of(&newer)),
            format!("{}  1 of 3 shots", name_of(&older)),
        ],
        "newest first, the finished run left out"
    );

    let output = status(&["--json"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).expect("one JSON object");
    let listed = json["unfinished"].as_array().expect("a list");
    assert_eq!(listed.len(), 2, "{json}");
    assert_eq!(listed[0]["folder"], path_arg(&newer));
    assert_eq!(
        (listed[0]["done"].as_u64(), listed[0]["total"].as_u64()),
        (Some(1), Some(3))
    );
    assert!(listed[0]["started_unix_ms"].as_u64().unwrap() > 0, "{json}");
    assert_eq!(listed[1]["folder"], path_arg(&older));

    assert_eq!(std::fs::read(newer.join(CAPTURE_LOG)).unwrap(), before);
    assert_eq!(main_pass_shots(&finished), 3);
    assert_eq!(common::run_dirs(&out, RUN).len(), 3, "no folder was made");

    let none = common::tmp_dir("capture_status_none");
    let output = run(test, &["capture", "status", "-o", path_arg(&none)]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(stdout(&output).trim(), "no unfinished run");
}
