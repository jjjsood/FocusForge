// SPDX-License-Identifier: GPL-3.0-or-later

//! Rail positions from a capture log reach the project, and only the project.

mod common;

use std::path::{Path, PathBuf};

use focusforge_core::project::Project;
use focusforge_core::project::capture_log::{
    CAPTURE_LOG, CAPTURE_LOG_VERSION, CaptureRecord, PositionProvenance, ShotRecord,
};
use serde_json::Value;

fn run(dir: &Path, args: &[&str]) -> common::CliOutput {
    common::run_in(&mut common::cli_bin("rail_positions"), dir, args)
}

fn arg(path: &Path) -> &str {
    path.to_str().expect("test paths are UTF-8")
}

/// Copies the mantis frames into `<root>/frames` and returns that folder.
fn frames_copy(root: &Path) -> PathBuf {
    let frames = root.join("frames");
    std::fs::create_dir_all(&frames).unwrap();
    for entry in std::fs::read_dir(common::mantis_512_dir().join("frames")).unwrap() {
        let path = entry.unwrap().path();
        std::fs::copy(&path, frames.join(path.file_name().unwrap())).unwrap();
    }
    frames
}

fn frame_names(frames: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(frames)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// Writes `capture-log.ndjson` into `dir`: a run record, then one shot per
/// `(frame, reported_nm)`.
fn write_log(dir: &Path, shots: &[(&str, i64)]) {
    let mut text = serde_json::to_string(&CaptureRecord::Run {
        version: CAPTURE_LOG_VERSION,
        targets_nm: shots.iter().map(|s| s.1).collect(),
    })
    .unwrap()
        + "\n";
    for (index, (frame, reported_nm)) in shots.iter().enumerate() {
        text += &serde_json::to_string(&CaptureRecord::Shot(ShotRecord {
            index,
            pass: 0,
            target_nm: *reported_nm,
            reported_nm: *reported_nm,
            provenance: PositionProvenance::Counted,
            unix_ms: 1_700_000_000_000 + index as u64,
            frame: Some((*frame).to_string()),
            second_axis: None,
        }))
        .unwrap();
        text.push('\n');
    }
    std::fs::write(dir.join(CAPTURE_LOG), text).unwrap();
}

/// Position of frame `index` of a run that steps `step_nm` per frame.
fn log_for(names: &[String], start_nm: i64, step_nm: i64) -> Vec<(&str, i64)> {
    names
        .iter()
        .enumerate()
        .map(|(i, name)| (name.as_str(), start_nm + step_nm * i as i64))
        .collect()
}

fn stack(root: &Path, frames: &Path, out_name: &str) -> (common::CliOutput, PathBuf) {
    let out = root.join(out_name);
    std::fs::create_dir_all(&out).unwrap();
    let args = common::push_no_gpu(vec![
        "stack",
        arg(frames),
        "-o",
        arg(&out),
        "--algorithm",
        "laplacian",
        "--no-align",
        "--no-crop",
    ]);
    let output = run(root, &args);
    let project = std::fs::read_dir(&out)
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .find(|path| path.extension().is_some_and(|e| e == "ffp"))
        .unwrap_or_else(|| out.join("missing.ffp"));
    (output, project)
}

/// `(file name, position_nm)` for each source of the head fuse, in order.
fn stored_positions(project: &Path) -> Vec<(String, Option<i64>)> {
    let project = Project::open(project).unwrap();
    let fuse = project.fuse_state(&project.checkpoint().id).unwrap();
    fuse.sources
        .iter()
        .map(|source| {
            let name = Path::new(&source.path)
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned();
            (name, source.capture.as_ref().map(|c| c.position_nm))
        })
        .collect()
}

#[test]
fn rail_positions_leave_fingerprint_and_planes_unchanged() {
    let root = common::tmp_dir("rail_positions_planes");
    let plain = frames_copy(&root.join("plain"));
    let names = frame_names(&plain);

    let (output, plain_project) = stack(&root.join("plain"), &plain, "out");
    assert!(output.success, "stack: {}", output.stderr);
    let reference = Project::open(&plain_project).unwrap();

    for (case, start_nm, step_nm) in [
        ("ascending", 0, 250_000),
        ("descending", 1_750_000, -250_000),
    ] {
        let case_root = root.join(case);
        let frames = frames_copy(&case_root);
        write_log(&frames, &log_for(&names, start_nm, step_nm));
        let (output, project) = stack(&case_root, &frames, "out");
        assert!(output.success, "{case}: {}", output.stderr);
        assert!(
            !output.stderr.contains("warning:"),
            "{case}: {}",
            output.stderr
        );
        assert!(
            stored_positions(&project).iter().all(|(_, p)| p.is_some()),
            "{case}"
        );

        let logged = Project::open(&project).unwrap();
        assert_eq!(
            logged.manifest().stack_fingerprint,
            reference.manifest().stack_fingerprint,
            "{case}"
        );
        assert_eq!(
            logged.checkpoint().zmap_blob,
            reference.checkpoint().zmap_blob,
            "{case}"
        );
        let blob = |p: &Project| p.fuse_state(&p.checkpoint().id).unwrap().composite.blob;
        assert_eq!(blob(&logged), blob(&reference), "{case}");
    }
}

#[test]
fn capture_log_mismatch_warns_and_never_misattributes() {
    let root = common::tmp_dir("rail_positions_mismatch");
    let frames = frames_copy(&root);
    let names = frame_names(&frames);
    let log_path = frames.join(CAPTURE_LOG);

    // The log names 99.tif, and has no entry for 03.tif.
    let mut shots = log_for(&names, 0, 1_000_000);
    shots.retain(|(name, _)| *name != "03.tif");
    shots.push(("99.tif", 99_000_000));
    write_log(&frames, &shots);
    let (output, project) = stack(&root, &frames, "mismatch");
    assert!(output.success, "stack: {}", output.stderr);
    for expected in [
        format!(
            "warning: {}: no entry for frame 03.tif; it is stored without a rail position",
            log_path.display()
        ),
        format!(
            "warning: {}: names frame 99.tif, which is not in the folder",
            log_path.display()
        ),
    ] {
        assert!(
            output.stderr.contains(&expected),
            "missing `{expected}` in: {}",
            output.stderr
        );
    }
    let stored = stored_positions(&project);
    assert_eq!(stored.len(), names.len());
    for (index, (name, position)) in stored.iter().enumerate() {
        let expected = (name != "03.tif").then_some(index as i64 * 1_000_000);
        assert_eq!(*position, expected, "{name}");
    }

    // A log with an unparseable line stores no positions at all.
    let mut text = std::fs::read_to_string(&log_path).unwrap();
    text.insert_str(text.find('\n').unwrap() + 1, "this is not json\n");
    std::fs::write(&log_path, text).unwrap();
    let (output, project) = stack(&root, &frames, "bad-line");
    assert!(output.success, "stack: {}", output.stderr);
    let expected = format!("warning: {}: line 2:", log_path.display());
    assert!(
        output.stderr.contains(&expected),
        "missing `{expected}` in: {}",
        output.stderr
    );
    assert!(output.stderr.contains("no rail positions stored"));
    assert!(stored_positions(&project).iter().all(|(_, p)| p.is_none()));
}

#[test]
fn info_reports_rail_positions() {
    let root = common::tmp_dir("rail_positions_info");
    let logged = frames_copy(&root.join("logged"));
    let names = frame_names(&logged);
    write_log(&logged, &log_for(&names, 500_000, 250_000));
    let (output, logged_project) = stack(&root.join("logged"), &logged, "out");
    assert!(output.success, "stack: {}", output.stderr);
    let plain = frames_copy(&root.join("plain"));
    let (output, plain_project) = stack(&root.join("plain"), &plain, "out");
    assert!(output.success, "stack: {}", output.stderr);

    let json = run(&root, &["info", "--json", arg(&logged_project)]);
    assert!(json.success, "info: {}", json.stderr);
    let report: Value = serde_json::from_str(&json.stdout).unwrap();
    let sources = report["sources"].as_array().expect("a sources array");
    assert_eq!(sources.len(), names.len());
    for (index, source) in sources.iter().enumerate() {
        assert!(source["path"].as_str().unwrap().ends_with(&names[index]));
        assert_eq!(
            source["capture"],
            serde_json::json!({
                "position_nm": 500_000 + 250_000 * index as i64,
                "provenance": "counted",
            })
        );
    }
    let human = run(&root, &["info", arg(&logged_project)]);
    let last_nm = 500_000 + 250_000 * (names.len() as i64 - 1);
    assert!(
        human.stdout.contains(&format!(
            "  rail positions: 500000 to {last_nm} nm ({n} of {n} sources)",
            n = names.len()
        )),
        "{}",
        human.stdout
    );

    let json = run(&root, &["info", "--json", arg(&plain_project)]);
    let report: Value = serde_json::from_str(&json.stdout).unwrap();
    let sources = report["sources"].as_array().expect("a sources array");
    assert_eq!(sources.len(), names.len());
    assert!(sources.iter().all(|s| s["capture"].is_null()));
    let human = run(&root, &["info", arg(&plain_project)]);
    assert!(!human.stdout.contains("rail positions"), "{}", human.stdout);
}
