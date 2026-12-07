// SPDX-License-Identifier: GPL-3.0-only

//! `capture test`, `capture jog` and `capture profile` on the simulated rig:
//! outcomes and exit codes, profile files, and flag-beats-profile.

#![cfg(feature = "capture-simulator")]

mod common;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[path = "../../core/tests/common/exif_tiff.rs"]
mod exif_tiff;
use common::{CliOutput, path_arg, run};
use exif_tiff::{exif_text, write_tiff};

fn frames_dir() -> PathBuf {
    common::mantis_512_dir().join("frames")
}

/// Saves the profile `name` over the fixture frames; `extra` follows the flags.
fn save(test: &str, dir: &Path, name: &str, extra: &[&str]) {
    let frames = format!("frames={}", path_arg(&frames_dir()));
    let rest = [&["--backend-set", &frames], extra].concat();
    common::save_profile(&mut common::cli_bin(test), dir, name, "simulator", &rest);
}

fn test_with(test: &str, dir: &Path, rest: &[&str]) -> CliOutput {
    let mut args = vec!["capture", "test", "--profile-dir", path_arg(dir)];
    args.extend_from_slice(rest);
    run(test, &args)
}

fn last_line(output: &CliOutput) -> String {
    output
        .stdout
        .lines()
        .last()
        .expect("the command printed a line")
        .to_string()
}

#[test]
fn capture_test_ok_prints_a_line_per_step_and_exits_0() {
    let dir = common::tmp_dir("capture_test_ok");
    save("capture_test_ok", &dir, "sim", &[]);
    let output = test_with("capture_test_ok", &dir, &["--profile", "sim"]);
    assert_eq!(output.code, Some(0), "{}", output.stderr);
    let text = &output.stdout;
    let steps: Vec<&str> = text
        .lines()
        .map(|line| line.split(':').next().unwrap())
        .collect();
    assert_eq!(
        steps,
        [
            "capabilities",
            "move",
            "read-back",
            "fire",
            "frame",
            "return",
            "result",
            "outcome"
        ],
        "{text}"
    );
    assert_eq!(last_line(&output), "outcome: ok");
}

#[test]
fn capture_test_without_a_frame_source_passes_and_says_the_frame_was_not_checked() {
    let dir = common::tmp_dir("capture_test_blind");
    save(
        "capture_test_blind",
        &dir,
        "blind",
        &["--backend-set", "frame_source=false"],
    );
    let output = test_with("capture_test_blind", &dir, &["--profile", "blind"]);
    assert_eq!(output.code, Some(0), "{}", output.stderr);
    let text = &output.stdout;
    let lines: Vec<&str> = text.lines().collect();
    assert!(
        lines.contains(&"frame: not checked: no frame source"),
        "{text}"
    );
    assert_eq!(
        lines[lines.len() - 2],
        "result: Passed, frame not checked: this rig has no frame source"
    );
    assert_eq!(lines[lines.len() - 1], "outcome: ok");

    let output = test_with(
        "capture_test_blind",
        &dir,
        &["--profile", "blind", "--json"],
    );
    let json: serde_json::Value = serde_json::from_str(&output.stdout).expect("one JSON object");
    assert_eq!(json["outcome"], "ok");
    assert_eq!(json["steps"][4]["step"], "frame");
    assert_eq!(json["steps"][4]["status"], "not-checked");
    assert_eq!(json["steps"][4]["detail"], "no frame source");
    assert_eq!(
        json["summary"],
        "Passed, frame not checked: this rig has no frame source"
    );
}

#[test]
fn capture_test_names_the_outcome_of_each_fault_and_exits_1() {
    let dir = common::tmp_dir("capture_test_faults");
    for fault in [
        "device-not-found",
        "device-not-responding",
        "axis-did-not-move",
        "trigger-failed",
        "no-frame-arrived",
    ] {
        let name = format!("f-{fault}");
        save(
            "capture_test_faults",
            &dir,
            &name,
            &[
                "--backend-set",
                &format!("fault={fault}"),
                "--set",
                "frame_timeout_s=0.2",
            ],
        );
        let output = test_with("capture_test_faults", &dir, &["--profile", &name]);
        assert_eq!(output.code, Some(1), "{fault}: {}", output.stderr);
        assert_eq!(last_line(&output), format!("outcome: {fault}"));
    }

    let output = test_with(
        "capture_test_faults",
        &dir,
        &["--profile", "f-axis-did-not-move", "--json"],
    );
    let json: serde_json::Value = serde_json::from_str(&output.stdout).expect("one JSON object");
    assert_eq!(json["outcome"], "axis-did-not-move");
    assert_eq!(json["steps"][2]["status"], "failed");
}

#[test]
fn capture_test_flags_stand_in_for_a_profile_and_a_missing_one_is_listed() {
    let dir = common::tmp_dir("capture_test_flags");
    let output = test_with(
        "capture_test_flags",
        &dir,
        &[
            "--backend",
            "simulator",
            "--simulator-frames",
            path_arg(&frames_dir()),
        ],
    );
    assert_eq!(output.code, Some(0), "{}", output.stderr);

    save("capture_test_flags", &dir, "one", &[]);
    let output = test_with("capture_test_flags", &dir, &["--profile", "two"]);
    assert_eq!(output.code, Some(1));
    assert!(
        output.stderr.contains("existing profiles: one"),
        "{}",
        output.stderr
    );

    let output = test_with("capture_test_flags", &dir, &[]);
    assert_eq!(output.code, Some(1));
    assert!(output.stderr.contains("--profile"), "{}", output.stderr);
}

#[test]
fn capture_profile_save_list_show_remove() {
    let dir = common::tmp_dir("capture_profile_crud");
    save(
        "capture_profile_crud",
        &dir,
        "rail_1",
        &["--backend-set", "baud=115200", "--set", "prerun_mm=1.5"],
    );
    let list = |args: &[&str]| {
        let mut all = vec!["capture", "profile"];
        all.extend_from_slice(args);
        all.extend_from_slice(&["--profile-dir", path_arg(&dir)]);
        run("capture_profile_crud", &all)
    };
    assert_eq!(list(&["list"]).stdout, "rail_1\n");
    let shown = list(&["show", "rail_1"]).stdout;
    assert!(shown.starts_with("backend = \"simulator\""), "{shown}");
    assert!(shown.contains("baud = 115200"), "{shown}");
    assert!(shown.contains("prerun_mm = 1.5"), "{shown}");

    let refused = list(&["show", "../x"]);
    assert_eq!(refused.code, Some(1));
    let refused = run(
        "capture_profile_crud",
        &[
            "capture",
            "profile",
            "save",
            "bad",
            "--backend",
            "x",
            "--set",
            "prerun_mm=99",
            "--profile-dir",
            path_arg(&dir),
        ],
    );
    assert_eq!(refused.code, Some(1));
    assert!(refused.stderr.contains("prerun_mm"), "{}", refused.stderr);

    assert!(list(&["remove", "rail_1"]).success);
    assert_eq!(list(&["list"]).stdout, "");
}

#[test]
fn capture_profile_default_folder_sits_in_the_config_dir() {
    let config = common::tmp_dir("capture_profile_default");
    let output: CliOutput = common::cli_bin("capture_profile_default")
        .env("FOCUSFORGE_CONFIG_DIR", &*config)
        .args([
            "capture",
            "profile",
            "save",
            "home",
            "--backend",
            "simulator",
        ])
        .output()
        .expect("the CLI binary starts")
        .into();
    assert!(output.success, "{}", output.stderr);
    assert!(
        config
            .join("focusforge/capture-profiles/home.toml")
            .is_file()
    );
}

/// The Bluetooth transport is part of every build: with no system bus to
/// reach, connecting names the Bluetooth service, not a missing feature.
#[cfg(target_os = "linux")]
#[test]
fn bluetooth_without_a_system_bus_names_the_service() {
    let test = "bluetooth_without_a_system_bus";
    let dir = common::tmp_dir(test);
    common::save_profile(
        &mut common::cli_bin(test),
        &dir,
        "ble",
        "wemacro",
        &["--backend-set", "transport=bluetooth"],
    );
    let output: CliOutput = common::cli_bin(test)
        .env(
            "DBUS_SYSTEM_BUS_ADDRESS",
            format!("unix:path={}", dir.join("absent").display()),
        )
        .args(["capture", "test", "--profile", "ble", "--profile-dir"])
        .arg(&*dir)
        .output()
        .expect("the CLI binary starts")
        .into();
    let (stdout, stderr) = (output.stdout, output.stderr);
    assert_eq!(output.code, Some(1), "{stdout}{stderr}");
    assert!(
        stdout.contains("cannot reach the Bluetooth service"),
        "{stdout}{stderr}"
    );
    assert!(!(stdout + &stderr).contains("feature"));
}

#[test]
fn capture_profile_mechanics_reach_test_jog_and_run_and_a_flag_beats_them() {
    let dir = common::tmp_dir("capture_profile_precedence");
    let name = "mech";
    save(
        "capture_profile_precedence",
        &dir,
        name,
        &[
            "--backend-set",
            "fault=no-frame-arrived",
            "--set",
            "frame_timeout_s=1",
            "--set",
            "fine_jog_step_um=4",
            "--set",
            "prerun_mm=20",
        ],
    );

    // test: the profile's timeout, then --set over it.
    let began = Instant::now();
    let output = test_with("capture_profile_precedence", &dir, &["--profile", name]);
    assert_eq!(last_line(&output), "outcome: no-frame-arrived");
    assert!(
        began.elapsed() >= Duration::from_secs(1),
        "{:?}",
        began.elapsed()
    );
    let began = Instant::now();
    let output = test_with(
        "capture_profile_precedence",
        &dir,
        &["--profile", name, "--set", "frame_timeout_s=0.2"],
    );
    assert_eq!(last_line(&output), "outcome: no-frame-arrived");
    assert!(
        began.elapsed() < Duration::from_millis(900),
        "{:?}",
        began.elapsed()
    );

    // jog: 3 fine steps of 4 um, then of 10 um.
    let jog = |extra: &[&str]| {
        let mut args = vec![
            "capture",
            "jog",
            "--profile",
            name,
            "--profile-dir",
            path_arg(&dir),
            "--fine",
        ];
        args.extend_from_slice(extra);
        run("capture_profile_precedence", &args)
    };
    let output = jog(&["--by", "3"]);
    assert!(
        output.stdout.starts_with("position: -9988000 nm"),
        "{} {}",
        output.stdout,
        output.stderr
    );
    let output = jog(&["--by", "3", "--set", "fine_jog_step_um=10"]);
    assert!(
        output.stdout.starts_with("position: -9970000 nm"),
        "{}",
        output.stdout
    );

    // run: a prerun of 20 mm leaves the travel; --set brings it back.
    save(
        "capture_profile_precedence",
        &dir,
        "prerun",
        &["--set", "prerun_mm=20"],
    );
    let out = common::tmp_dir("capture_profile_precedence_out");
    let run_with = |extra: &[&str]| {
        let mut args = vec![
            "capture",
            "run",
            "--profile",
            "prerun",
            "--profile-dir",
            path_arg(&dir),
            "--start",
            "0",
            "--end",
            "0.2",
            "--step",
            "0.1",
            "-o",
            path_arg(&out),
            "--set",
            "settle_s=0",
            "--set",
            "post_shot_s=0",
        ];
        args.extend_from_slice(extra);
        run("capture_profile_precedence", &args)
    };
    let output = run_with(&[]);
    assert_eq!(output.code, Some(1));
    assert!(output.stderr.contains("prerun"), "{}", output.stderr);
    let output = run_with(&["--set", "prerun_mm=0.1"]);
    assert!(output.success, "{}", output.stderr);
}

#[test]
fn capture_jog_steps_clamps_and_refuses() {
    let dir = common::tmp_dir("capture_jog");
    save(
        "capture_jog",
        &dir,
        "sim",
        &["--set", "fine_jog_step_um=0.5"],
    );
    let jog = |extra: &[&str]| {
        let mut args = vec![
            "capture",
            "jog",
            "--profile",
            "sim",
            "--profile-dir",
            path_arg(&dir),
        ];
        args.extend_from_slice(extra);
        run("capture_jog", &args)
    };
    // The default fine step is 2 um; the profile's 0.5 um is raised to the 1 um minimum.
    let output = jog(&["--by", "3", "--fine"]);
    assert!(output.success, "{}", output.stderr);
    let text = &output.stdout;
    assert!(
        text.starts_with("position: -9997000 nm (was -10000000 nm)"),
        "{text}"
    );
    assert!(
        text.contains("note: the step was raised to the rail's minimum step of 1000 nm"),
        "{text}"
    );

    let output = jog(&["--by", "2", "--set", "jog_step_um=100"]);
    assert!(
        output.stdout.starts_with("position: -9800000 nm"),
        "{}",
        output.stdout
    );

    let output = jog(&["--by", "-1"]);
    assert_eq!(output.code, Some(1));
    assert!(
        output.stderr.contains("leave the axis travel"),
        "{}",
        output.stderr
    );
}

#[test]
fn capture_profile_parts_save_and_attach() {
    let test = "capture_profile_parts";
    let dir = common::tmp_dir(test);
    save(
        test,
        &dir,
        "rig",
        &[
            "--trigger",
            "nonesuch",
            "--trigger-set",
            "port=usb:001,004",
            "--frames",
            "nonesuch",
        ],
    );
    let profile = |args: &[&str]| {
        let mut all = vec!["capture", "profile"];
        all.extend_from_slice(args);
        all.extend_from_slice(&["--profile-dir", path_arg(&dir)]);
        run(test, &all)
    };
    let shown = profile(&["show", "rig"]).stdout;
    let trigger = shown.find("[trigger]").expect(&shown);
    let settings = shown.find("[trigger.settings]").expect(&shown);
    let frames = shown.find("[frames]").expect(&shown);
    assert!(trigger < settings && settings < frames, "{shown}");
    assert!(shown.contains("port = \"usb:001,004\""), "{shown}");
    assert_eq!(
        shown.matches("backend = \"nonesuch\"").count(),
        2,
        "{shown}"
    );
    assert!(!shown.contains("[frames.settings]"), "{shown}");

    // A part's settings flag needs the part; nothing is written.
    for (set, part) in [("--trigger-set", "--trigger"), ("--frames-set", "--frames")] {
        let refused = run(
            test,
            &[
                "capture",
                "profile",
                "save",
                "lonely",
                "--backend",
                "simulator",
                set,
                "port=x",
                "--profile-dir",
                path_arg(&dir),
            ],
        );
        assert_eq!(refused.code, Some(2), "{}", refused.stderr);
        assert!(refused.stderr.contains(part), "{}", refused.stderr);
    }
    assert_eq!(profile(&["list"]).stdout, "rig\n");

    // `test` attaches the parts, and an id no build has ends it.
    let output = test_with(test, &dir, &["--profile", "rig"]);
    assert_eq!(output.code, Some(1), "{}", output.stderr);
    assert_eq!(last_line(&output), "outcome: backend-not-available");

    // `jog` opens the rail alone.
    let output = run(
        test,
        &[
            "capture",
            "jog",
            "--profile",
            "rig",
            "--profile-dir",
            path_arg(&dir),
            "--by",
            "1",
        ],
    );
    assert!(output.success, "{}", output.stderr);
    assert!(output.stdout.starts_with("position:"), "{}", output.stdout);
}

/// A small TIFF whose capture time reads now plus `shift_s`, moved into `drop`
/// whole so a watcher never sees it half written.
fn drop_frame(drop: &Path, name: &str, shift_s: i64) {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs_f64()
        + shift_s as f64;
    write_tiff(
        &drop.join(name),
        Some(&exif_text(now.floor() as i64)),
        Some(&format!("{:03}", (now.fract() * 1000.0) as u32)),
        None,
    );
}

/// Drops a frame every 250 ms for a while, so one lands after the watch starts.
fn drop_frames_meanwhile(drop: &Path, shift_s: i64, prefix: &str) -> std::thread::JoinHandle<()> {
    let (drop, prefix) = (drop.to_path_buf(), prefix.to_string());
    std::thread::spawn(move || {
        for n in 0..10 {
            std::thread::sleep(Duration::from_millis(250));
            drop_frame(&drop, &format!("{prefix}{n:03}.tif"), shift_s);
        }
    })
}

#[test]
fn capture_test_measures_and_stores_the_drop_folder_clock_offset() {
    let test = "capture_test_drop_offset";
    for shift_s in [3600i64, -3600] {
        let dir = common::tmp_dir(&format!("{test}{shift_s}"));
        let drop = dir.join("drop");
        std::fs::create_dir_all(&drop).unwrap();
        save(
            test,
            &dir,
            "drop",
            &[
                "--frames",
                "folder",
                "--frames-set",
                &format!("dir={}", path_arg(&drop)),
            ],
        );
        let profile_file = dir.join("drop.toml");
        let before = std::fs::read_to_string(&profile_file).unwrap();

        // A test that ends without a frame stores nothing.
        let none = test_with(
            test,
            &dir,
            &["--profile", "drop", "--set", "frame_timeout_s=1"],
        );
        assert!(!none.success, "{}", none.stdout);
        assert!(
            last_line(&none).contains("no-frame-arrived"),
            "{}",
            none.stdout
        );
        assert_eq!(std::fs::read_to_string(&profile_file).unwrap(), before);

        let dropper = drop_frames_meanwhile(&drop, shift_s, "json");
        let json = test_with(
            test,
            &dir,
            &["--profile", "drop", "--set", "frame_timeout_s=8", "--json"],
        );
        assert!(json.success, "{}{}", json.stdout, json.stderr);
        let report: serde_json::Value = serde_json::from_str(json.stdout.trim()).unwrap();
        assert_eq!(report["outcome"], "ok");
        let offset = report["clock_offset_s"]
            .as_f64()
            .expect("the offset is measured");
        assert!((offset - shift_s as f64).abs() < 3.0, "{shift_s}: {offset}");
        assert!(report["saved_to"].as_str().unwrap().ends_with("drop.toml"));
        let after = std::fs::read_to_string(&profile_file).unwrap();
        let rounded = (offset * 1000.0).round() / 1000.0;
        assert!(after.contains("clock_offset_s = "), "{after}");
        assert!(
            after.contains(&format!("{rounded}")),
            "{after} vs {rounded}"
        );
        assert!(after.starts_with(before.trim_end().lines().next().unwrap()));
        // The folder's line stays as saved, however TOML quotes the path.
        let folder_line = before
            .lines()
            .find(|l| l.starts_with("dir = "))
            .expect("the saved profile names the folder");
        assert!(after.contains(folder_line), "{after}");
        dropper.join().unwrap();

        // The text run: the offset in the frame step, the files left behind as one line.
        let dropper = drop_frames_meanwhile(&drop, shift_s, "text");
        let text = test_with(
            test,
            &dir,
            &["--profile", "drop", "--set", "frame_timeout_s=8"],
        );
        let out = text.stdout;
        assert!(text.success, "{out}{}", text.stderr);
        assert!(out.contains("s from this computer"), "{out}");
        assert!(out.contains("saved clock_offset_s = "), "{out}");
        assert!(
            out.contains("files were already in the folder and are ignored"),
            "{out}"
        );
        let note = out
            .lines()
            .find(|l| l.contains("were already in the folder"))
            .unwrap();
        assert!(
            note.starts_with("note: "),
            "a summary, not a per-file refusal: {note}"
        );
        dropper.join().unwrap();
    }
}
