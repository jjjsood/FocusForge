// SPDX-License-Identifier: GPL-3.0-or-later

//! `capture search` on the simulated rig: the position table, the proposed
//! range, its refusals and the help text.

#![cfg(feature = "capture-simulator")]

mod common;

use std::path::Path;
use std::process::Output;

use tempfile::TempDir;

const QUICK: [&str; 6] = [
    "--set",
    "settle_s=0",
    "--set",
    "prerun_mm=0",
    "--set",
    "post_shot_s=0",
];

fn path_arg(path: &Path) -> &str {
    path.to_str().expect("a UTF-8 path")
}

fn run(test: &str, args: &[&str]) -> Output {
    common::cli_bin(test)
        .args(args)
        .output()
        .expect("the CLI binary starts")
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// A profile whose simulator lays its frames over 2 to 5 mm.
fn profile(test: &str, dir: &TempDir) -> String {
    let frames = common::mantis_512_dir().join("frames");
    let profiles = dir.path().join("profiles");
    let output = run(
        test,
        &[
            "capture",
            "profile",
            "save",
            "sim",
            "--backend",
            "simulator",
            "--backend-set",
            &format!("frames={}", path_arg(&frames)),
            "--backend-set",
            "frames_span_mm=[2.0,5.0]",
            "--profile-dir",
            path_arg(&profiles),
        ],
    );
    assert!(output.status.success(), "{}", text(&output.stderr));
    path_arg(&profiles).to_string()
}

fn search(test: &str, profiles: &str, out: &Path, span: [&str; 2]) -> Output {
    search_with(test, profiles, out, span, &[])
}

fn search_with(test: &str, profiles: &str, out: &Path, span: [&str; 2], extra: &[&str]) -> Output {
    let mut args = vec![
        "capture",
        "search",
        "--profile",
        "sim",
        "--profile-dir",
        profiles,
        "--from",
        span[0],
        "--to",
        span[1],
        "--step",
        "0.5",
        "-o",
        path_arg(out),
    ];
    args.extend(QUICK);
    args.extend(extra);
    run(test, &args)
}

#[test]
fn capture_search_prints_the_table_and_a_range_capture_run_accepts() {
    let test = "capture_search_table";
    let dir = TempDir::new().unwrap();
    let profiles = profile(test, &dir);
    let out = dir.path().join("sweep");
    let output = search(test, &profiles, &out, ["0", "7"]);
    let stdout = text(&output.stdout);
    assert!(
        output.status.success(),
        "{stdout}\n{}",
        text(&output.stderr)
    );

    let mut rows = 0;
    for line in stdout.lines().filter(|l| l.contains("subject cell")) {
        rows += 1;
        let mm: f64 = line.split_whitespace().next().unwrap().parse().unwrap();
        let cells: usize = line
            .split_whitespace()
            .nth(2)
            .unwrap()
            .parse()
            .expect("the cell count follows the position");
        assert!(line.contains("frame-"), "{line}");
        if !(2.0..=5.0).contains(&mm) {
            assert_eq!(cells, 0, "{line}");
        }
    }
    assert_eq!(rows, 15, "{stdout}");
    let progress = text(&output.stderr);
    for k in 1..=rows {
        let line = format!("checking sharpness: frame {k} of 15");
        assert!(progress.contains(&line), "no `{line}` in:\n{progress}");
    }

    let last = stdout.lines().last().unwrap();
    let range = last
        .strip_prefix("proposed range: --start ")
        .unwrap_or_else(|| panic!("{stdout}"));
    let (start, end) = range.split_once(" --end ").expect("both ends are printed");
    let (start_mm, end_mm): (f64, f64) = (start.parse().unwrap(), end.parse().unwrap());
    assert!((1.5..=2.5).contains(&start_mm), "{start}");
    assert!((4.5..=5.5).contains(&end_mm), "{end}");

    let capture = dir.path().join("capture");
    let output = run(
        test,
        &[
            "capture",
            "run",
            "--profile",
            "sim",
            "--profile-dir",
            &profiles,
            "--start",
            start,
            "--end",
            end,
            "--step",
            "0.5",
            "-o",
            path_arg(&capture),
            "--set",
            "settle_s=0",
            "--set",
            "prerun_mm=0",
            "--set",
            "post_shot_s=0",
        ],
    );
    assert!(output.status.success(), "{}", text(&output.stderr));
}

#[test]
fn capture_search_makes_a_subfolder_every_time() {
    let test = "capture_search_subfolders";
    let dir = TempDir::new().unwrap();
    let profiles = profile(test, &dir);
    let out = dir.path().join("sweeps");
    std::fs::create_dir(&out).unwrap();
    std::fs::write(out.join("notes.txt"), b"notes").unwrap();
    // A span holding part of the subject proposes no range, yet leaves its log.
    let first = search(test, &profiles, &out, ["2", "3"]);
    let second = search(test, &profiles, &out, ["2", "3"]);

    let sweeps = common::run_dirs(&out, "search");
    assert_eq!(sweeps.len(), 2, "{sweeps:?}");
    for (output, sweep) in [&first, &second].iter().zip(&sweeps) {
        assert!(sweep.join("capture-log.ndjson").is_file(), "{sweep:?}");
        let printed = text(&output.stdout);
        assert!(
            printed.lines().any(|l| l.starts_with("output: ")),
            "{printed}"
        );
        let refusal = text(&output.stderr);
        assert!(!refusal.contains("already exists"), "{refusal}");
    }
    let printed: Vec<String> = [&first, &second]
        .iter()
        .map(|o| text(&o.stdout))
        .filter_map(|t| {
            t.lines()
                .find_map(|l| l.strip_prefix("output: ").map(String::from))
        })
        .collect();
    assert_eq!(printed.len(), 2);
    assert_ne!(printed[0], printed[1]);
    assert!(
        !out.join("capture-log.ndjson").exists(),
        "no log in the parent"
    );
    assert_eq!(std::fs::read(out.join("notes.txt")).unwrap(), b"notes");
}

#[test]
fn capture_search_reports_no_subject() {
    let test = "capture_search_reports_no_subject";
    let dir = TempDir::new().unwrap();
    let profiles = profile(test, &dir);
    let output = search(test, &profiles, &dir.path().join("sweep"), ["7", "9"]);
    assert_eq!(output.status.code(), Some(1));
    let (stdout, stderr) = (text(&output.stdout), text(&output.stderr));
    assert_eq!(stdout.matches("subject cell").count(), 5, "{stdout}");
    assert!(stderr.contains("no subject found"), "{stderr}");
    assert!(!stdout.contains("proposed range"), "{stdout}");

    let output = search(test, &profiles, &dir.path().join("past"), ["2", "7"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(
        text(&output.stderr).contains("the subject extends past the span at 2 mm"),
        "{}",
        text(&output.stderr)
    );
}

#[test]
fn capture_search_help_says_the_sweep_stays_in_its_folder() {
    let output = run("capture_search_help", &["capture", "search", "--help"]);
    assert!(output.status.success());
    let help = text(&output.stdout).replace('\n', " ");
    let help = help.split_whitespace().collect::<Vec<_>>().join(" ");
    for flag in ["--from", "--to", "--step", "--out", "--profile", "--set"] {
        assert!(help.contains(flag), "missing `{flag}`");
    }
    assert!(
        help.contains("not part of any capture. Shoot the capture into another folder."),
        "{help}"
    );
    assert!(help.contains("search-<date-time>"), "{help}");
    assert!(!help.contains("restart"), "{help}");
}
