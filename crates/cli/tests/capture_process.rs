// SPDX-License-Identifier: GPL-3.0-or-later

//! `capture test` through a `process` profile whose driver is this binary's
//! hidden simulator driver: the outcomes and the first-start confirmation.

#![cfg(all(feature = "capture-simulator", feature = "capture-process"))]

mod common;

use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};

fn path_arg(path: &Path) -> &str {
    path.to_str().expect("a UTF-8 path")
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// Runs the CLI with no input and `config` as the per-user configuration folder.
fn run(test: &str, config: &Path, args: &[&str]) -> Output {
    common::cli_bin(test)
        .env("FOCUSFORGE_CONFIG_DIR", config)
        .stdin(Stdio::null())
        .args(args)
        .output()
        .expect("the CLI binary starts")
}

/// Saves the profile `name`: this binary as the driver over the fixture
/// frames, with `driver_flags` after the simulator settings.
fn save(test: &str, config: &Path, dir: &Path, name: &str, driver_flags: &[&str]) {
    let frames = format!(
        "frames={}",
        path_arg(&common::mantis_512_dir().join("frames"))
    );
    let args: Vec<toml::Value> = ["capture", "simulator-driver", &frames]
        .into_iter()
        .chain(driver_flags.iter().copied())
        .map(|arg| toml::Value::String(arg.to_string()))
        .collect();
    let args = format!("args={}", toml::Value::Array(args));
    let command = format!("command={}", env!("CARGO_BIN_EXE_focusforge-cli"));
    let output = run(
        test,
        config,
        &[
            "capture",
            "profile",
            "save",
            name,
            "--profile-dir",
            path_arg(dir),
            "--backend",
            "process",
            "--backend-set",
            &command,
            "--backend-set",
            &args,
        ],
    );
    assert!(output.status.success(), "{}", stderr(&output));
}

fn test_with(test: &str, config: &Path, dir: &Path, name: &str, extra: &[&str]) -> Output {
    let mut args = vec![
        "capture",
        "test",
        "--profile",
        name,
        "--profile-dir",
        path_arg(dir),
    ];
    args.extend_from_slice(extra);
    run(test, config, &args)
}

fn last_line(output: &Output) -> String {
    stdout(output)
        .lines()
        .last()
        .expect("the command printed a line")
        .to_string()
}

#[test]
fn capture_process_test_runs_the_driver_and_remembers_the_confirmation() {
    let test = "capture_process_ok";
    let config = common::tmp_dir(test);
    let dir = config.join("profiles");
    save(test, &config, &dir, "simproc", &[]);

    let output = test_with(test, &config, &dir, "simproc", &["--confirm-driver"]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let text = stdout(&output);
    for step in ["move", "fire", "frame"] {
        assert!(
            text.lines().any(|line| line.starts_with(step)),
            "no {step} step in {text}"
        );
    }
    assert_eq!(last_line(&output), "outcome: ok");

    // The driver is on the per-user list, by path and hash.
    let list = std::fs::read_to_string(config.join("focusforge/capture-drivers.toml"))
        .expect("the confirmation is recorded");
    assert!(
        list.contains("[[driver]]") && list.contains("focusforge-cli"),
        "{list}"
    );
    assert!(list.contains("blake3 = \""), "{list}");

    // A second run needs no flag.
    let output = test_with(test, &config, &dir, "simproc", &[]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(last_line(&output), "outcome: ok");
}

#[test]
fn capture_process_test_refuses_an_unconfirmed_driver_off_a_terminal() {
    let test = "capture_process_refused";
    let config = common::tmp_dir(test);
    let dir = config.join("profiles");
    save(test, &config, &dir, "simproc", &[]);

    let output = test_with(test, &config, &dir, "simproc", &[]);
    assert_eq!(output.status.code(), Some(1), "{}", stdout(&output));
    assert!(
        stderr(&output).contains("--confirm-driver"),
        "{}",
        stderr(&output)
    );
    assert!(!stdout(&output).contains("outcome:"), "{}", stdout(&output));
    assert!(!config.join("focusforge/capture-drivers.toml").exists());
}

#[test]
fn capture_process_test_names_a_dying_driver() {
    let test = "capture_process_dies";
    let config = common::tmp_dir(test);
    let dir = config.join("profiles");
    save(test, &config, &dir, "simproc-die", &["--die-after", "1"]);

    let output = test_with(test, &config, &dir, "simproc-die", &["--confirm-driver"]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert_eq!(last_line(&output), "outcome: device-not-responding");
}

#[test]
fn capture_process_test_names_a_stopped_driver() {
    let test = "capture_process_stopped";
    let config = common::tmp_dir(test);
    let dir = config.join("profiles");
    let flags = ["--fail-with", "stopped"];
    save(test, &config, &dir, "simproc-stop", &flags);

    let output = test_with(test, &config, &dir, "simproc-stop", &["--confirm-driver"]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert_eq!(last_line(&output), "outcome: stopped");
    let text = stdout(&output);
    assert!(
        !text.lines().any(|line| line.starts_with("return")),
        "a return line in {text}"
    );

    let output = test_with(
        test,
        &config,
        &dir,
        "simproc-stop",
        &["--confirm-driver", "--json"],
    );
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).expect("one JSON object");
    assert_eq!(json["outcome"], "stopped");
    let steps: Vec<&str> = json["steps"]
        .as_array()
        .expect("the steps are listed")
        .iter()
        .map(|step| step["step"].as_str().expect("a step name"))
        .collect();
    assert_eq!(steps, ["capabilities", "move"]);
}

/// `capture run` of two second-axis positions through the profile `name`.
fn run_positions(test: &str, config: &Path, dir: &Path, name: &str, out: &Path) -> Output {
    run(
        test,
        config,
        &[
            "capture",
            "run",
            "--profile",
            name,
            "--profile-dir",
            path_arg(dir),
            "--confirm-driver",
            "--start",
            "0",
            "--end",
            "7",
            "--step",
            "1.1666667",
            "-o",
            path_arg(out),
            "--set",
            "second_axis_step=90",
            "--set",
            "second_axis_count=2",
            "--set",
            "reshoot_passes=0",
            "--set",
            "settle_s=0",
            "--set",
            "post_shot_s=0",
        ],
    )
}

fn position_folders(out: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(out) else {
        return Vec::new();
    };
    entries
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.is_dir()
                && path
                    .file_name()
                    .is_some_and(|n| n.to_string_lossy().starts_with("position-"))
        })
        .collect()
}

#[test]
fn capture_process_second_axis() {
    let test = "capture_process_second_axis";
    let config = common::tmp_dir(test);
    let dir = config.join("profiles");
    save(
        test,
        &config,
        &dir,
        "simturn",
        &["turntable_degrees=[0,360]"],
    );
    save(test, &config, &dir, "simflat", &[]);

    let out = config.join("turned");
    let output = run_positions(test, &config, &dir, "simturn", &out);
    let code = output.status.code();
    assert!(matches!(code, Some(0 | 3)), "{code:?}: {}", stderr(&output));
    assert!(
        stdout(&output).contains("second axis unit: degrees"),
        "{}",
        stdout(&output)
    );
    let folders = position_folders(&common::only_run_dir(&out, "live-stack"));
    assert_eq!(folders.len(), 2, "{folders:?}");
    for folder in folders {
        assert!(folder.join("capture-log.ndjson").is_file(), "{folder:?}");
        let frames = std::fs::read_dir(&folder)
            .unwrap()
            .filter(|e| {
                let path = e.as_ref().unwrap().path();
                path.extension().is_some_and(|x| x == "tif")
            })
            .count();
        assert!(frames > 0, "{folder:?} holds no frames");
    }

    let out = config.join("flat");
    let output = run_positions(test, &config, &dir, "simflat", &out);
    assert_eq!(output.status.code(), Some(1), "{}", stdout(&output));
    assert!(
        stderr(&output).contains("error: the backend has no second axis"),
        "{}",
        stderr(&output)
    );
    for run in common::run_dirs(&out, "live-stack") {
        assert!(position_folders(&run).is_empty(), "{run:?}");
    }
}
