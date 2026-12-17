// SPDX-License-Identifier: GPL-3.0-only

//! Process-level coverage of `stack`'s grouping: the printed proposal, the
//! grouping file and its three rejection modes, the multi-group run's four
//! observable contracts, the superset property -- a lone-group proposal
//! runs identically to an ungrouped run -- `--explain`, and the groups a
//! batch leaves out.
//!
//! Trees are **built by the test** from `focusforge_core::io::test_frames`,
//! reachable here because `crates/cli/Cargo.toml`'s dev-dependency already
//! enables `focusforge-core/test-algorithms`, or are the capture scenarios
//! under `fixtures/stack-detection/`, which are only read.
//!
//! `dummy-stack` everywhere a composite is actually produced: this file is
//! about the grouping seam, not about fusion numerics, and `laplacian` on a
//! real fixture costs ~25 s per run.
//!
//! Every test isolates `.scratch/` with its own per-process temp directory
//! and `.current_dir(cwd)`: `stack`'s scratch tree is cwd-relative, so
//! concurrent test runs sharing one `target/` -- or two tests in the same
//! run under cargo's default parallel execution -- must never share a
//! working directory either. The working directory a spawned process runs
//! in is never a directory a test also feeds in as input, names as `-o`, or
//! enumerates; it holds only the test's own named children and `.scratch/`.
//! A test that uses one directory as both input and `-o` keeps it as a
//! fixed-name child of its cwd, so its basename is stable.

use crate::common;
use crate::raw_dng;

use std::path::{Path, PathBuf};

use focusforge_core::io::test_frames::write_frame_with_capture_time;
use focusforge_core::io::{GroupSignal, TiffStack, propose};
use raw_dng::{DngSpec, write_dng};

use common::{CliOutput, bin, export_composite};

fn run_cli_in(dir: &Path, args: &[&str]) -> CliOutput {
    common::run_in(&mut bin(), dir, args)
}

fn frame(dir: &Path, name: &str, when: Option<&str>) {
    std::fs::create_dir_all(dir).unwrap();
    write_frame_with_capture_time(&dir.join(name), 8, 8, when).expect("test frame must write");
}

/// A flat card dump holding two subjects twenty minutes apart.
fn card_dump(name: &str) -> common::TmpDir {
    let dir = common::tmp_dir(name);
    for (file, when) in [
        ("IMG_9801.tif", "2026:08:29 18:42:41"),
        ("IMG_9802.tif", "2026:08:29 18:42:42"),
        ("IMG_9910.tif", "2026:08:29 19:02:55"),
        ("IMG_9911.tif", "2026:08:29 19:02:56"),
    ] {
        frame(&dir, file, Some(when));
    }
    dir
}

fn read_whole(path: &Path) -> Vec<u16> {
    let stack = TiffStack::open_files(&[path.to_path_buf()]).expect("output must reopen");
    let (w, h) = stack.dimensions();
    stack
        .read_tile(0, focusforge_core::io::Rect::new(0, 0, w, h))
        .expect("read must succeed")
        .samples
}

// --- the proposal ----------------------------------------------------------

#[test]
fn grouping_is_printed_before_work_starts() {
    let dump = card_dump("groups_cli_printed_first");
    let out_dir = common::tmp_dir("groups_cli_printed_first_out");
    let cwd = common::tmp_dir("groups_cli_printed_first_cwd");
    let result = run_cli_in(
        &cwd,
        &[
            "stack",
            dump.to_str().unwrap(),
            "-o",
            out_dir.to_str().unwrap(),
            "--algorithm",
            "dummy-stack",
            "--no-align",
            "--no-crop",
        ],
    );
    assert!(result.success, "stderr: {}", result.stderr);

    let grouping_at = result
        .stderr
        .find("grouping ")
        .expect("the proposal must be printed on stderr");
    assert!(
        result.stderr.contains("IMG_9801-9802"),
        "the proposal must name each group: {}",
        result.stderr
    );
    // The first unit of work announces itself with a `fuse ...` progress
    // line; the proposal must precede it.
    let first_work = result
        .stderr
        .find("fuse ")
        .expect("a progress line must be printed for a real run");
    assert!(
        grouping_at < first_work,
        "the grouping must be printed before any work starts:\n{}",
        result.stderr
    );
}

/// `--quiet` suppresses the group proposal; `--no-progress` is separate.
#[test]
fn grouping_is_suppressed_under_quiet() {
    let dump = card_dump("groups_cli_quiet");
    let out_dir = common::tmp_dir("groups_cli_quiet_out");
    let cwd = common::tmp_dir("groups_cli_quiet_cwd");
    let result = run_cli_in(
        &cwd,
        &[
            "stack",
            dump.to_str().unwrap(),
            "-o",
            out_dir.to_str().unwrap(),
            "--algorithm",
            "dummy-stack",
            "--no-align",
            "--no-crop",
            "--quiet",
        ],
    );
    assert!(result.success, "stderr: {}", result.stderr);
    assert!(
        !result.stderr.contains("grouping "),
        "--quiet must remove the proposal: {:?}",
        result.stderr
    );
    assert!(
        result.stderr.contains("fuse "),
        "--quiet must not remove progress: {:?}",
        result.stderr
    );
}

#[test]
fn only_skips_are_suppressed_under_quiet() {
    let dump = card_dump("groups_cli_only_quiet");
    let cwd = common::tmp_dir("groups_cli_only_quiet_cwd");
    for (quiet, name) in [(false, "normal"), (true, "quiet")] {
        let out = cwd.join(name);
        std::fs::create_dir(&out).unwrap();
        let mut args = vec![
            "stack",
            dump.to_str().unwrap(),
            "-o",
            out.to_str().unwrap(),
            "--algorithm",
            "dummy-stack",
            "--no-align",
            "--no-crop",
            "--only",
            "IMG_9801-9802",
        ];
        if quiet {
            args.push("--quiet");
        }
        let result = run_cli_in(&cwd, &args);
        assert!(result.success, "stderr: {}", result.stderr);
        assert_eq!(
            result
                .stderr
                .contains("skipped (not named by --only): IMG_9910-9911"),
            !quiet,
            "stderr: {}",
            result.stderr
        );
    }
}

// --- the superset property -------------------------------------------------

/// A single stack runs identically to ungrouped frames -- compared byte for
/// byte against a composite produced from the same frames named
/// individually, the path that never went through grouping at all.
#[test]
fn single_stack_directory_matches_the_plain_invocation() {
    let cwd = common::tmp_dir("groups_cli_single_stack");
    // Input and `-o` are deliberately the same directory here -- the whole
    // property under test -- so it is a fixed-name child of the cwd, never
    // the cwd itself.
    let dir = cwd.join("groups_cli_single_stack");
    std::fs::create_dir_all(&dir).unwrap();
    for (file, when) in [
        ("00.tif", "2026:08:29 18:42:41"),
        ("01.tif", "2026:08:29 18:42:42"),
        ("02.tif", "2026:08:29 18:42:43"),
    ] {
        frame(&dir, file, Some(when));
    }
    // The project is named after the **group**, and this directory's frames
    // share no basename range, so the naming rule falls back to the
    // directory's own basename.
    let grouped = dir.join("groups_cli_single_stack.ffp");
    let result = run_cli_in(
        &cwd,
        &[
            "stack",
            dir.to_str().unwrap(),
            "-o",
            dir.to_str().unwrap(),
            "--algorithm",
            "dummy-stack",
            "--json",
            "--no-align",
            "--no-crop",
        ],
    );
    assert!(result.success, "stderr: {}", result.stderr);

    let report: serde_json::Value =
        serde_json::from_str(&result.stdout).expect("--json must parse as one document");
    assert_eq!(report["frame_count"], 3);
    assert_eq!(report["input"], dir.to_str().unwrap());
    assert_eq!(
        report["outputs"][0],
        grouped.to_str().unwrap(),
        "a one-group run writes its project into -o exactly as a many-group run does"
    );
    assert!(
        report.get("groups").is_none(),
        "a one-group run's document is a StackReport, never the wrapper: {report}"
    );

    // The library oracle: the same three frames, fused directly.
    let plain = dir.join("plain.tif");
    let stack =
        TiffStack::open(&dir).expect("the same directory must open through the plain enumeration");
    let algo = focusforge_core::registry::find_stack("dummy-stack").expect("registered");
    let (width, height) = stack.dimensions();
    let spp = stack.header(0).samples_per_pixel;
    let ctx = focusforge_core::params::StackContext::new(stack.len(), width, height, spp);
    let resolved = focusforge_core::params::resolve(
        algo.params(),
        &focusforge_core::params::ParamValues::new(),
        &ctx,
    )
    .expect("resolve");
    let values = focusforge_core::params::resolved_values(&resolved);
    // The scheduler's own in-process scratch, distinct from `.scratch/` the
    // spawned CLI process writes -- a child of this test's cwd, not the
    // shared `target/`.
    let options = focusforge_core::tile::TileSchedulerOptions::new(cwd.join("scratch"));
    let scheduler = focusforge_core::tile::TileScheduler::new(&stack, ctx, spp, &options)
        .expect("scheduler must build");
    let consumer = focusforge_core::fuse::FusionConsumer::create(
        algo,
        values,
        &plain,
        None,
        focusforge_core::fuse::FusionGeometry {
            width,
            height,
            samples_per_pixel: spp,
            frame_count: stack.len() as u32,
            crop: None,
            description: None,
        },
    )
    .expect("consumer must create");
    scheduler.run(&consumer).expect("run must succeed");
    consumer.finish().expect("finish must succeed");

    assert_eq!(
        read_whole(&export_composite(&cwd, &grouped)),
        read_whole(&plain),
        "a grouped one-stack run must produce the same composite, byte for byte"
    );
}

// --- the grouping file -----------------------------------------------------

#[test]
fn write_groups_then_groups_round_trips() {
    let dump = card_dump("groups_cli_round_trip");
    let out_dir = common::tmp_dir("groups_cli_round_trip_out");
    let cwd = common::tmp_dir("groups_cli_round_trip_cwd");
    let file = out_dir.join("groups.toml");
    let first = run_cli_in(
        &cwd,
        &[
            "stack",
            dump.to_str().unwrap(),
            "-o",
            out_dir.to_str().unwrap(),
            "--algorithm",
            "dummy-stack",
            "--no-align",
            "--no-crop",
            "--write-groups",
            file.to_str().unwrap(),
            "--dry-run",
        ],
    );
    assert!(first.success, "stderr: {}", first.stderr);

    let text = std::fs::read_to_string(&file).expect("--write-groups must write the file");
    assert!(!text.contains("format ="), "{text}");
    assert!(text.contains("[[group]]"), "{text}");
    assert!(text.contains("IMG_9801.tif"), "{text}");

    let second = run_cli_in(
        &cwd,
        &[
            "stack",
            dump.to_str().unwrap(),
            "-o",
            out_dir.to_str().unwrap(),
            "--algorithm",
            "dummy-stack",
            "--no-align",
            "--no-crop",
            "--groups",
            file.to_str().unwrap(),
            "--dry-run",
        ],
    );
    assert!(second.success, "stderr: {}", second.stderr);

    let proposed = grouping_lines(&first.stderr);
    let from_file = grouping_lines(&second.stderr);
    assert_eq!(
        proposed[1..],
        from_file[1..],
        "feeding back the unedited file must reproduce the proposal exactly"
    );
    assert!(
        from_file[0].contains("from "),
        "the header line names the file it came from: {}",
        from_file[0]
    );
}

#[test]
fn mixed_raw_tiff_groups_round_trip_with_names_order_and_count() {
    let input = common::tmp_dir("groups_cli_mixed_round_trip_input");
    let out_dir = common::tmp_dir("groups_cli_mixed_round_trip_out");
    let cwd = common::tmp_dir("groups_cli_mixed_round_trip_cwd");
    let raw = write_dng(
        &DngSpec::new(12, 64, 4095, [0, 1, 1, 2], vec![64; 64]),
        true,
    );
    std::fs::copy(raw.path(), input.join("00.dng")).expect("copy RAW frame");
    frame(&input, "01.tif", Some("2026:08:29 18:42:41"));
    let groups = out_dir.join("mixed.toml");
    let first = run_cli_in(
        &cwd,
        &[
            "stack",
            input.to_str().unwrap(),
            "-o",
            out_dir.to_str().unwrap(),
            "--algorithm",
            "dummy-stack",
            "--no-align",
            "--no-crop",
            "--write-groups",
            groups.to_str().unwrap(),
            "--dry-run",
        ],
    );
    assert!(first.success, "stderr: {}", first.stderr);
    let group_text = std::fs::read_to_string(&groups).expect("written groups");
    assert_eq!(group_text.matches("[[group]]").count(), 2, "{group_text}");
    assert!(group_text.contains("name = \"00\""), "{group_text}");
    assert!(group_text.contains("name = \"01\""), "{group_text}");
    assert!(
        group_text.find("00.dng").expect("RAW frame")
            < group_text.find("01.tif").expect("TIFF frame"),
        "RAW partition must remain first: {group_text}"
    );

    let second = run_cli_in(
        &cwd,
        &[
            "stack",
            input.to_str().unwrap(),
            "-o",
            out_dir.to_str().unwrap(),
            "--algorithm",
            "dummy-stack",
            "--no-align",
            "--no-crop",
            "--groups",
            groups.to_str().unwrap(),
            "--dry-run",
        ],
    );
    assert!(second.success, "stderr: {}", second.stderr);
    let proposed = grouping_lines(&first.stderr);
    let from_file = grouping_lines(&second.stderr);
    assert_eq!(proposed[1..], from_file[1..]);
    assert_eq!(proposed.len(), 3, "one header and two groups: {proposed:?}");
    assert!(proposed[1].contains("raw/"), "{proposed:?}");
    assert!(proposed[2].contains("tiff/"), "{proposed:?}");
}

#[test]
fn dry_run_writes_no_run_manifest() {
    let single = common::tmp_dir("groups_cli_dry_run_no_manifest_single");
    frame(&single, "01.tif", Some("2026:08:29 18:42:41"));
    let mixed = common::tmp_dir("groups_cli_dry_run_no_manifest_mixed");
    let raw = write_dng(
        &DngSpec::new(12, 64, 4095, [0, 1, 1, 2], vec![64; 64]),
        true,
    );
    std::fs::copy(raw.path(), mixed.join("00.dng")).expect("copy RAW frame");
    frame(&mixed, "01.tif", Some("2026:08:29 18:42:41"));

    for (label, input) in [("single", &single), ("mixed", &mixed)] {
        let out_dir = common::tmp_dir(&format!("groups_cli_dry_run_no_manifest_{label}_out"));
        let cwd = common::tmp_dir(&format!("groups_cli_dry_run_no_manifest_{label}_cwd"));
        let out = run_cli_in(
            &cwd,
            &[
                "stack",
                input.to_str().unwrap(),
                "-o",
                out_dir.to_str().unwrap(),
                "--algorithm",
                "dummy-stack",
                "--no-align",
                "--no-crop",
                "--dry-run",
            ],
        );
        assert_eq!(out.code, Some(0), "{label}: stderr: {}", out.stderr);
        assert!(
            !out_dir.join("manifest.json").exists(),
            "{label}: a dry run writes no run manifest"
        );
    }
}

/// The proposal block of a captured stderr: the `grouping ` line and every
/// indented line under it.
fn grouping_lines(stderr: &str) -> Vec<String> {
    stderr
        .lines()
        .skip_while(|l| !l.starts_with("grouping "))
        .take_while(|l| l.starts_with("grouping ") || l.starts_with("  "))
        .map(str::to_string)
        .collect()
}

#[test]
fn groups_file_with_a_format_key_is_refused() {
    let dump = card_dump("groups_cli_format_key");
    let out_dir = common::tmp_dir("groups_cli_format_key_out");
    let cwd = common::tmp_dir("groups_cli_format_key_cwd");
    let file = out_dir.join("groups.toml");
    std::fs::write(
        &file,
        "format = 1\n\n[[group]]\nname = \"everything\"\nframes = [\"IMG_9801.tif\", \"IMG_9802.tif\", \"IMG_9910.tif\", \"IMG_9911.tif\"]\n",
    )
    .unwrap();

    let result = run_cli_in(
        &cwd,
        &[
            "stack",
            dump.to_str().unwrap(),
            "-o",
            out_dir.to_str().unwrap(),
            "--algorithm",
            "dummy-stack",
            "--no-align",
            "--no-crop",
            "--groups",
            file.to_str().unwrap(),
        ],
    );
    assert!(!result.success);
    assert_eq!(result.code, Some(1));
    assert!(
        result.stderr.contains(file.to_str().unwrap()),
        "{}",
        result.stderr
    );
    assert!(result.stderr.contains("format"), "{}", result.stderr);
}

#[test]
fn groups_file_overrides_the_proposal() {
    let dump = card_dump("groups_cli_override");
    let out_dir = common::tmp_dir("groups_cli_override_out");
    let cwd = common::tmp_dir("groups_cli_override_cwd");
    let file = out_dir.join("groups.toml");
    // One group holding all four frames -- the opposite of what the
    // heuristic proposes for this tree.
    std::fs::write(
        &file,
        "[[group]]\nname = \"everything\"\nframes = [\"IMG_9801.tif\", \
         \"IMG_9802.tif\", \"IMG_9910.tif\", \"IMG_9911.tif\"]\n",
    )
    .unwrap();

    let output = out_dir.join("everything.ffp");
    let result = run_cli_in(
        &cwd,
        &[
            "stack",
            dump.to_str().unwrap(),
            "-o",
            out_dir.to_str().unwrap(),
            "--algorithm",
            "dummy-stack",
            "--no-align",
            "--no-crop",
            "--groups",
            file.to_str().unwrap(),
            "--json",
        ],
    );
    assert!(result.success, "stderr: {}", result.stderr);
    assert!(
        result.stderr.contains("everything") && result.stderr.contains("1 group ("),
        "the file's grouping must be obeyed and printed: {}",
        result.stderr
    );
    let report: serde_json::Value = serde_json::from_str(&result.stdout).expect("--json");
    assert_eq!(report["frame_count"], 4, "the file's one group ran as one");
    assert!(output.is_file());
}

#[test]
fn groups_file_with_a_missing_frame_is_refused() {
    let dump = card_dump("groups_cli_missing_frame");
    let out_dir = common::tmp_dir("groups_cli_missing_frame_out");
    let cwd = common::tmp_dir("groups_cli_missing_frame_cwd");
    let file = out_dir.join("groups.toml");
    std::fs::write(
        &file,
        "[[group]]\nname = \"a\"\nframes = [\"IMG_9801.tif\", \"IMG_9802.tif\", \
         \"IMG_9910.tif\", \"IMG_9911.tif\", \"IMG_0000.tif\"]\n",
    )
    .unwrap();

    let result = run_cli_in(
        &cwd,
        &[
            "stack",
            dump.to_str().unwrap(),
            "-o",
            out_dir.to_str().unwrap(),
            "--algorithm",
            "dummy-stack",
            "--no-align",
            "--groups",
            file.to_str().unwrap(),
        ],
    );
    assert!(!result.success);
    assert_eq!(result.code, Some(1));
    assert!(
        result.stderr.contains("IMG_0000.tif"),
        "the refusal must name the frame: {}",
        result.stderr
    );
}

#[test]
fn groups_file_duplicate_or_orphan_frame_is_refused() {
    let dump = card_dump("groups_cli_duplicate_frame");
    let out_dir = common::tmp_dir("groups_cli_duplicate_frame_out");
    let cwd = common::tmp_dir("groups_cli_duplicate_frame_cwd");

    let duplicate = out_dir.join("duplicate.toml");
    std::fs::write(
        &duplicate,
        "[[group]]\nname = \"a\"\nframes = [\"IMG_9801.tif\", \"IMG_9802.tif\", \
         \"IMG_9910.tif\", \"IMG_9911.tif\"]\n\n[[group]]\nname = \"b\"\nframes = \
         [\"IMG_9801.tif\"]\n",
    )
    .unwrap();
    let result = run_cli_in(
        &cwd,
        &[
            "stack",
            dump.to_str().unwrap(),
            "-o",
            out_dir.to_str().unwrap(),
            "--algorithm",
            "dummy-stack",
            "--no-align",
            "--groups",
            duplicate.to_str().unwrap(),
        ],
    );
    assert!(!result.success);
    assert!(
        result.stderr.contains("IMG_9801.tif") && result.stderr.contains("twice"),
        "the refusal must name the doubly-listed frame: {}",
        result.stderr
    );

    let orphan = out_dir.join("orphan.toml");
    std::fs::write(
        &orphan,
        "[[group]]\nname = \"a\"\nframes = [\"IMG_9801.tif\", \"IMG_9802.tif\", \
         \"IMG_9910.tif\"]\n",
    )
    .unwrap();
    let result = run_cli_in(
        &cwd,
        &[
            "stack",
            dump.to_str().unwrap(),
            "-o",
            out_dir.to_str().unwrap(),
            "--algorithm",
            "dummy-stack",
            "--no-align",
            "--groups",
            orphan.to_str().unwrap(),
        ],
    );
    assert!(!result.success);
    assert!(
        result.stderr.contains("IMG_9911.tif") && result.stderr.contains("in no group"),
        "the refusal must name the ungrouped frame: {}",
        result.stderr
    );
}

#[test]
fn empty_directory_fails_clearly() {
    let cwd = common::tmp_dir("groups_cli_empty");
    // Input and `-o` are deliberately the same directory here, so it is a
    // fixed-name child of the cwd, never the cwd itself.
    let dir = cwd.join("groups_cli_empty");
    std::fs::create_dir_all(dir.join("nothing-here")).unwrap();
    let result = run_cli_in(
        &cwd,
        &[
            "stack",
            dir.to_str().unwrap(),
            "-o",
            dir.to_str().unwrap(),
            "--algorithm",
            "dummy-stack",
            "--no-align",
        ],
    );
    assert!(!result.success, "stdout: {}", result.stdout);
    assert_eq!(result.code, Some(1));
    assert!(
        result.stderr.contains("no TIFF frames") || result.stderr.contains("no frames"),
        "a tree with no frames must fail clearly rather than report success: {}",
        result.stderr
    );
    assert!(result.stdout.is_empty(), "no document for a failed run");
}

// --- the multi-group run ---------------------------------------------------

#[test]
fn status_and_manifest_have_one_entry_per_group() {
    let dump = card_dump("groups_cli_status_manifest");
    let out_dir = common::tmp_dir("groups_cli_status_manifest_out");
    let cwd = common::tmp_dir("groups_cli_status_manifest_cwd");
    let status = out_dir.join("status.ndjson");
    let result = run_cli_in(
        &cwd,
        &[
            "stack",
            dump.to_str().unwrap(),
            "-o",
            out_dir.to_str().unwrap(),
            "--algorithm",
            "dummy-stack",
            "--no-align",
            "--no-crop",
            "--status",
            status.to_str().unwrap(),
        ],
    );
    assert!(result.success, "stderr: {}", result.stderr);

    let records: Vec<serde_json::Value> = std::fs::read_to_string(&status)
        .expect("--status must be written")
        .lines()
        .map(|l| serde_json::from_str(l).expect("each line must be one JSON record"))
        .collect();
    assert_eq!(records.len(), 2, "one record per group: {records:?}");
    assert_eq!(records[0]["identity"], "IMG_9801-9802");
    assert_eq!(records[1]["identity"], "IMG_9910-9911");
    for record in &records {
        assert_eq!(record["outcome"], "completed");
        assert_eq!(record["command"], "stack");
    }

    let manifest: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(out_dir.join("manifest.json"))
            .expect("a multi-group run writes one manifest into the -o directory"),
    )
    .expect("the manifest must parse");
    assert!(manifest.get("format").is_none());
    assert_eq!(manifest["groups"].as_array().unwrap().len(), 2);
    assert_eq!(manifest["groups"][0]["name"], "IMG_9801-9802");
    assert_eq!(manifest["groups"][0]["frame_count"], 2);
    assert_eq!(manifest["groups"][0]["outcome"], "completed");
    assert!(
        out_dir.join("IMG_9801-9802.ffp").is_file() && out_dir.join("IMG_9910-9911.ffp").is_file(),
        "each group's project is named after the group"
    );
}

/// A failed stack is a **listed failure**, never a missing file: the run
/// carries on, records the failure, and exits 1.
#[test]
fn a_failing_group_does_not_abort_the_run() {
    let dump = card_dump("groups_cli_failing_group");
    // A frame of a different size in the second group: the strict
    // uniformity guard refuses that group and only that group.
    write_frame_with_capture_time(
        &dump.join("IMG_9912.tif"),
        16,
        8,
        Some("2026:08:29 19:02:57"),
    )
    .unwrap();
    let out_dir = common::tmp_dir("groups_cli_failing_group_out");
    let cwd = common::tmp_dir("groups_cli_failing_group_cwd");
    let status = out_dir.join("status.ndjson");
    let result = run_cli_in(
        &cwd,
        &[
            "stack",
            dump.to_str().unwrap(),
            "-o",
            out_dir.to_str().unwrap(),
            "--algorithm",
            "dummy-stack",
            "--no-align",
            "--no-crop",
            "--status",
            status.to_str().unwrap(),
        ],
    );
    assert!(!result.success, "one group failed, so the run exits 1");
    assert_eq!(result.code, Some(1));
    assert!(
        out_dir.join("IMG_9801-9802.ffp").is_file(),
        "the healthy group must still have been written"
    );

    let manifest: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(out_dir.join("manifest.json"))
            .expect("a manifest must be written"),
    )
    .unwrap();
    let groups = manifest["groups"].as_array().unwrap();
    assert_eq!(groups.len(), 2, "every attempted group is listed");
    assert_eq!(groups[0]["outcome"], "completed");
    assert_eq!(groups[1]["outcome"], "failed");
    assert!(
        groups[1]["error"].as_str().is_some_and(|e| !e.is_empty()),
        "the failure is named, not merely flagged: {}",
        groups[1]
    );

    let records = std::fs::read_to_string(&status).unwrap();
    assert_eq!(records.lines().count(), 2, "one record per attempted group");
}

/// A schema-level refusal fires **once**, before the first group runs.
#[test]
fn a_bad_set_refuses_before_any_group_runs() {
    let dump = card_dump("groups_cli_bad_set");
    let out_dir = common::tmp_dir("groups_cli_bad_set_out");
    let cwd = common::tmp_dir("groups_cli_bad_set_cwd");
    let status = out_dir.join("status.ndjson");
    let result = run_cli_in(
        &cwd,
        &[
            "stack",
            dump.to_str().unwrap(),
            "-o",
            out_dir.to_str().unwrap(),
            "--algorithm",
            "dummy-stack",
            "--set",
            "no-such-parameter=1",
            "--no-align",
            "--status",
            status.to_str().unwrap(),
        ],
    );
    assert!(!result.success);
    assert_eq!(result.code, Some(1));
    assert!(
        result.stderr.contains("no-such-parameter"),
        "stderr: {}",
        result.stderr
    );
    assert!(
        !result.stderr.contains("grouping "),
        "a schema refusal fires before the grouping is even computed: {}",
        result.stderr
    );
    let records = std::fs::read_to_string(&status).expect("one record even for a refusal");
    assert_eq!(
        records.lines().count(),
        1,
        "exactly one refusal, not one per group: {records}"
    );
}

#[test]
fn json_shape_is_unchanged_for_one_group_and_wrapped_for_many() {
    let dump = card_dump("groups_cli_json_shape");
    let out_dir = common::tmp_dir("groups_cli_json_shape_out");
    let cwd = common::tmp_dir("groups_cli_json_shape_cwd");
    let many = run_cli_in(
        &cwd,
        &[
            "stack",
            dump.to_str().unwrap(),
            "-o",
            out_dir.to_str().unwrap(),
            "--algorithm",
            "dummy-stack",
            "--no-align",
            "--no-crop",
            "--json",
        ],
    );
    assert!(many.success, "stderr: {}", many.stderr);
    let wrapped: serde_json::Value =
        serde_json::from_str(&many.stdout).expect("one document, never N concatenated");
    assert!(wrapped.get("format").is_none());
    let groups = wrapped["groups"].as_array().expect("a groups array");
    assert_eq!(groups.len(), 2);
    assert_eq!(groups[0]["frame_count"], 2);
    assert!(
        wrapped.get("frame_count").is_none(),
        "the wrapper is not itself a StackReport: {wrapped}"
    );

    // Input and `-o` are deliberately the same directory here too, so it is
    // a fixed-name child of the shared cwd, never the cwd itself.
    let single = cwd.join("groups_cli_json_shape_single");
    frame(&single, "00.tif", Some("2026:08:29 18:42:41"));
    frame(&single, "01.tif", Some("2026:08:29 18:42:42"));
    let one = run_cli_in(
        &cwd,
        &[
            "stack",
            single.to_str().unwrap(),
            "-o",
            single.to_str().unwrap(),
            "--algorithm",
            "dummy-stack",
            "--no-align",
            "--no-crop",
            "--json",
        ],
    );
    assert!(one.success, "stderr: {}", one.stderr);
    let report: serde_json::Value = serde_json::from_str(&one.stdout).unwrap();
    assert_eq!(report["frame_count"], 2);
    assert!(
        report.get("groups").is_none() && report.get("format").is_none(),
        "a one-group run's document is exactly today's StackReport: {report}"
    );
}

/// `-o` is a project-writing **directory** for every proposal size, and its
/// refusal fires before the grouping is computed.
#[test]
fn an_output_file_is_refused_by_name() {
    let dump = card_dump("groups_cli_output_placement");
    let out_dir = common::tmp_dir("groups_cli_output_placement_out");
    let cwd = common::tmp_dir("groups_cli_output_placement_cwd");

    let as_file = run_cli_in(
        &cwd,
        &[
            "stack",
            dump.to_str().unwrap(),
            "-o",
            out_dir.join("out.tif").to_str().unwrap(),
            "--algorithm",
            "dummy-stack",
            "--no-align",
        ],
    );
    assert!(!as_file.success);
    assert_eq!(as_file.code, Some(1), "never clap's exit 2");
    assert!(
        as_file.stderr.contains("existing directory"),
        "the refusal must say what -o has to be: {}",
        as_file.stderr
    );
    assert!(
        as_file.stderr.contains("focusforge-cli export"),
        "an -o <file> refusal must name the replacement: {}",
        as_file.stderr
    );
    assert!(
        !as_file.stderr.contains("grouping "),
        "the refusal fires before the grouping is computed: {}",
        as_file.stderr
    );
}

/// The committed fixture tree: one group, on the directory signal alone (no
/// fixture frame carries a date tag), collected into `-o` as one project --
/// and a manifest too, single-group included.
#[test]
fn a_one_group_run_writes_a_manifest_too() {
    let out_dir = common::tmp_dir("groups_cli_fixture_single");
    let cwd = common::tmp_dir("groups_cli_fixture_single_cwd");
    let result = run_cli_in(
        &cwd,
        &[
            "stack",
            common::fixtures_dir().join("mantis-512").to_str().unwrap(),
            "-o",
            out_dir.to_str().unwrap(),
            "--algorithm",
            "dummy-stack",
            "--no-align",
            "--no-crop",
        ],
    );
    assert!(result.success, "stderr: {}", result.stderr);
    assert!(
        result.stderr.contains("1 group ("),
        "a `frames/` layout is one stack, `golden/` beside it is not a second: {}",
        result.stderr
    );
    assert!(
        out_dir.join("mantis-512.ffp").is_file(),
        "the project is named after the group, which falls back to the directory basename"
    );
    assert!(
        std::fs::read_dir(&*out_dir)
            .unwrap()
            .flatten()
            .all(|e| e.path().extension().is_none_or(|x| x != "tif")),
        "a run writes no image at all"
    );
    let manifest: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(out_dir.join("manifest.json"))
            .expect("a one-group run writes a manifest too"),
    )
    .expect("the manifest must parse");
    assert!(manifest.get("format").is_none());
    let groups = manifest["groups"].as_array().unwrap();
    assert_eq!(groups.len(), 1, "exactly one entry for the one group");
    assert_eq!(groups[0]["outcome"], "completed");
}

/// Every group document in the `groups` wrapper carries its own frame count
/// and the process-wide counters as they stand at the end of that group; a
/// failed run prints no document.
#[test]
fn groups_json_carries_trace_accounting_per_group() {
    let dump = common::tmp_dir("groups_cli_trace_accounting");
    for (file, when) in [
        ("IMG_9801.tif", "2026:08:29 18:42:41"),
        ("IMG_9802.tif", "2026:08:29 18:42:42"),
        ("IMG_9910.tif", "2026:08:29 19:02:55"),
        ("IMG_9911.tif", "2026:08:29 19:02:56"),
        ("IMG_9912.tif", "2026:08:29 19:02:57"),
    ] {
        frame(&dump, file, Some(when));
    }
    let out_dir = common::tmp_dir("groups_cli_trace_accounting_out");
    let cwd = common::tmp_dir("groups_cli_trace_accounting_cwd");
    let out = run_cli_in(
        &cwd,
        &[
            "stack",
            dump.to_str().unwrap(),
            "-o",
            out_dir.to_str().unwrap(),
            "--algorithm",
            "dummy-stack",
            "--no-align",
            "--no-crop",
            "--json",
            "--trace-accounting",
        ],
    );
    assert!(out.success, "stderr: {}", out.stderr);
    let wrapped: serde_json::Value = serde_json::from_str(&out.stdout).expect("one document");
    let groups = wrapped["groups"].as_array().expect("a groups array");
    let counts: Vec<u64> = groups
        .iter()
        .map(|g| g["frame_count"].as_u64().expect("frame_count"))
        .collect();
    assert_eq!(counts, [2, 3], "each group reports its own frame count");
    let decoded: Vec<u64> = groups
        .iter()
        .map(|g| {
            g["trace_accounting"]["decoded_bytes"]
                .as_u64()
                .unwrap_or_else(|| panic!("trace_accounting per group: {g}"))
        })
        .collect();
    assert!(
        decoded.windows(2).all(|w| w[0] <= w[1]),
        "the counters are cumulative: {decoded:?}"
    );

    let missing = run_cli_in(
        &cwd,
        &[
            "stack",
            cwd.join("no-such-input").to_str().unwrap(),
            "-o",
            out_dir.to_str().unwrap(),
            "--algorithm",
            "dummy-stack",
            "--json",
            "--trace-accounting",
        ],
    );
    assert_eq!(missing.code, Some(1), "stderr: {}", missing.stderr);
    assert!(
        missing.stdout.is_empty(),
        "a failed run prints no document: {}",
        missing.stdout
    );
}

/// Every group's records carry its own identity and its position among the
/// groups the run processes, and the file is emptied once, at the start.
#[test]
fn progress_file_spans_every_group() {
    let dump = card_dump("groups_cli_progress_file");
    let out_dir = common::tmp_dir("groups_cli_progress_file_out");
    let cwd = common::tmp_dir("groups_cli_progress_file_cwd");
    let status = out_dir.join("status.ndjson");
    let progress = out_dir.join("progress.ndjson");
    std::fs::write(&progress, "left over from an earlier run\n").unwrap();
    let result = run_cli_in(
        &cwd,
        &[
            "stack",
            dump.to_str().unwrap(),
            "-o",
            out_dir.to_str().unwrap(),
            "--algorithm",
            "dummy-stack",
            "--no-align",
            "--no-crop",
            "--status",
            status.to_str().unwrap(),
            "--progress-file",
            progress.to_str().unwrap(),
        ],
    );
    assert!(result.success, "stderr: {}", result.stderr);

    let read = |path: &Path| -> Vec<serde_json::Value> {
        std::fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).expect("every line must be one JSON object"))
            .collect()
    };
    let verdicts = read(&status);
    let records = read(&progress);
    let per_group: Vec<(&str, u64)> = records
        .iter()
        .map(|r| {
            (
                r["identity"].as_str().unwrap(),
                r["group"].as_u64().unwrap(),
            )
        })
        .collect();
    assert!(
        records.iter().all(|r| r["groups"] == 2),
        "groups is the run's group count: {records:?}"
    );
    assert_eq!(verdicts.len(), 2);
    let first = per_group
        .iter()
        .position(|(_, group)| *group == 2)
        .expect("the second group writes records");
    assert!(first > 0, "the first group's records come first");
    for (i, (identity, group)) in per_group.iter().enumerate() {
        let expected = usize::from(i >= first);
        assert_eq!(
            (*identity, *group),
            (
                verdicts[expected]["identity"].as_str().unwrap(),
                expected as u64 + 1
            ),
            "record {i} in group order: {records:?}"
        );
    }
    assert_eq!(
        records[0]["stage"], "fuse",
        "the first record is the first group's first stage, with nothing left over"
    );
}

/// Under `--only`, `group` counts the groups the run processes, not the
/// proposal's, so the one selected group is group 1 of 1.
#[test]
fn progress_file_numbers_only_the_selected_groups() {
    let dump = card_dump("groups_cli_progress_only");
    let out_dir = common::tmp_dir("groups_cli_progress_only_out");
    let cwd = common::tmp_dir("groups_cli_progress_only_cwd");
    let progress = out_dir.join("progress.ndjson");
    let result = run_cli_in(
        &cwd,
        &[
            "stack",
            dump.to_str().unwrap(),
            "-o",
            out_dir.to_str().unwrap(),
            "--algorithm",
            "dummy-stack",
            "--no-align",
            "--no-crop",
            "--only",
            "IMG_9910-9911",
            "--progress-file",
            progress.to_str().unwrap(),
        ],
    );
    assert!(result.success, "stderr: {}", result.stderr);

    let records: Vec<serde_json::Value> = std::fs::read_to_string(&progress)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).expect("every line must be one JSON object"))
        .collect();
    assert!(!records.is_empty(), "the selected group writes records");
    for record in &records {
        assert_eq!(
            (
                record["identity"].as_str(),
                &record["group"],
                &record["groups"]
            ),
            (Some("IMG_9910-9911"), &1.into(), &1.into()),
            "record: {record}"
        );
    }
}

// --- --explain --------------------------------------------------------------

fn scenario(name: &str) -> PathBuf {
    common::fixtures_dir().join("stack-detection").join(name)
}

fn listing(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// The frame rows of an `--explain` table, each split into its cells.
fn rows(stdout: &str) -> Vec<Vec<&str>> {
    stdout
        .lines()
        .filter(|line| line.starts_with("  "))
        .skip(1) // the column headers
        .map(|line| {
            line.split("  ")
                .map(str::trim)
                .filter(|cell| !cell.is_empty())
                .collect()
        })
        .collect()
}

#[test]
fn explain_prints_one_row_per_frame_and_writes_nothing() {
    let dir = scenario("om-mixed-day");
    let proposal = propose(&dir).expect("the scenario proposes");
    let frames: usize = proposal.groups.iter().map(|g| g.frames.len()).sum();
    let mut cuts: Vec<String> = proposal
        .boundaries
        .iter()
        .map(|b| format!("cut: {}", b.reason))
        .collect();
    cuts.sort();
    assert!(!cuts.is_empty(), "the scenario must hold a cut");
    let before = listing(&dir);

    let cwd = common::tmp_dir("groups_cli_explain_cwd");
    let args = ["stack", dir.to_str().unwrap(), "--explain"];
    let loud = run_cli_in(&cwd, &args);
    assert!(loud.success, "stderr: {}", loud.stderr);
    let table = rows(&loud.stdout);
    assert_eq!(table.len(), frames, "{}", loud.stdout);
    let mut shown: Vec<&str> = table
        .iter()
        .map(|row| *row.last().unwrap())
        .filter(|decision| decision.starts_with("cut: "))
        .collect();
    shown.sort();
    assert_eq!(shown, cuts, "{}", loud.stdout);
    assert!(!loud.stderr.contains("grouping "), "{}", loud.stderr);

    let quiet = run_cli_in(&cwd, &[args[0], args[1], args[2], "--quiet"]);
    assert!(quiet.success, "stderr: {}", quiet.stderr);
    assert_eq!(quiet.stdout, loud.stdout);
    assert_eq!(listing(&cwd), Vec::<String>::new());
    assert_eq!(listing(&dir), before);

    let written = run_cli_in(
        &cwd,
        &[args[0], args[1], args[2], "--write-groups", "groups.toml"],
    );
    assert!(written.success, "stderr: {}", written.stderr);
    assert_eq!(listing(&cwd), ["groups.toml"]);
    assert_eq!(listing(&dir), before);
}

#[test]
fn explain_refuses_and_falls_back() {
    let cwd = common::tmp_dir("groups_cli_explain_refuses_cwd");
    let untimed = scenario("no-capture-time");
    let result = run_cli_in(&cwd, &["stack", untimed.to_str().unwrap(), "--explain"]);
    assert!(result.success, "stderr: {}", result.stderr);
    assert!(
        result
            .stdout
            .contains("no frame carries a readable capture time"),
        "{}",
        result.stdout
    );
    let table = rows(&result.stdout);
    assert!(!table.is_empty(), "{}", result.stdout);
    for row in table {
        assert_eq!(row[0], "-", "{}", result.stdout);
    }

    let empty = common::tmp_dir("groups_cli_explain_empty");
    for dir in [cwd.join("missing"), empty.to_path_buf()] {
        let dir = dir.to_str().unwrap();
        let explained = run_cli_in(&cwd, &["stack", dir, "--explain", "--status", "s.ndjson"]);
        let run = run_cli_in(
            &cwd,
            &["stack", dir, "--algorithm", "dummy-stack", "--dry-run"],
        );
        assert_eq!(explained.code, Some(1), "stderr: {}", explained.stderr);
        assert_eq!(explained.stderr, run.stderr);
        assert!(explained.stdout.is_empty(), "{}", explained.stdout);
    }

    for flag in [
        &["--groups", "g.toml"][..],
        &["--only", "a"],
        &["--resume"],
        &["--dry-run"],
        &["--json"],
    ] {
        let mut args = vec!["stack", untimed.to_str().unwrap(), "--explain"];
        args.extend(flag);
        let result = run_cli_in(&cwd, &args);
        assert_eq!(result.code, Some(2), "{flag:?}: {}", result.stderr);
        for named in ["--explain", flag[0]] {
            assert!(result.stderr.contains(named), "{}", result.stderr);
        }
    }
    assert_eq!(listing(&cwd), Vec::<String>::new());
}

// --- the groups a batch leaves out -------------------------------------------

/// Plans a `stack` run of `dir` and returns the identities it would run, one
/// per status record, beside the output.
fn planned(cwd: &Path, dir: &Path, extra: &[&str]) -> (Vec<String>, CliOutput) {
    let status = cwd.join("status.ndjson");
    let _ = std::fs::remove_file(&status);
    let mut args = vec![
        "stack",
        dir.to_str().unwrap(),
        "--algorithm",
        "dummy-stack",
        "--dry-run",
        "--status",
        "status.ndjson",
    ];
    args.extend(extra);
    let result = run_cli_in(cwd, &args);
    let identities = std::fs::read_to_string(&status)
        .unwrap_or_default()
        .lines()
        .map(|line| {
            let record: serde_json::Value = serde_json::from_str(line).expect("one JSON record");
            record["identity"]
                .as_str()
                .expect("an identity")
                .to_string()
        })
        .collect();
    (identities, result)
}

#[test]
fn batch_skips_singles_and_composites_unless_picked() {
    for (name, signal, kind) in [
        ("singles-and-stack", GroupSignal::Singles, "singles"),
        (
            "om-in-camera-composite",
            GroupSignal::CameraComposite,
            "in-camera stacked",
        ),
    ] {
        let dir = scenario(name);
        let groups = propose(&dir).expect("the scenario proposes").groups;
        assert_eq!(groups.len(), 2, "{name}");
        let (left_out, stacks): (Vec<_>, Vec<_>) = groups.iter().partition(|g| g.signal == signal);
        let (left_out, stack) = (left_out[0].name.clone(), stacks[0].name.clone());
        let skip = format!("skipped ({kind}, not a stack): {left_out}");
        let cwd = common::tmp_dir(&format!("groups_cli_batch_{name}"));

        let (ran, result) = planned(&cwd, &dir, &["--write-groups", "groups.toml"]);
        assert!(result.success, "stderr: {}", result.stderr);
        assert_eq!(ran, std::slice::from_ref(&stack), "{}", result.stderr);
        assert_eq!(result.stderr.matches(&skip).count(), 1, "{}", result.stderr);

        let (ran, result) = planned(&cwd, &dir, &["--quiet"]);
        assert_eq!(ran, [stack], "{}", result.stderr);
        assert!(!result.stderr.contains("skipped ("), "{}", result.stderr);

        let (ran, result) = planned(&cwd, &dir, &["--only", &left_out]);
        assert!(result.success, "stderr: {}", result.stderr);
        assert_eq!(ran, std::slice::from_ref(&left_out), "{}", result.stderr);
        assert!(!result.stderr.contains("not a stack"), "{}", result.stderr);

        let (ran, result) = planned(&cwd, &dir, &["--groups", "groups.toml"]);
        assert!(result.success, "stderr: {}", result.stderr);
        assert_eq!(ran.len(), 2, "{}", result.stderr);
        assert!(ran.contains(&left_out), "{ran:?}");
        assert!(!result.stderr.contains("not a stack"), "{}", result.stderr);
    }

    // Two shots half an hour apart: nothing here is a stack.
    let dir = common::tmp_dir("groups_cli_batch_nothing");
    frame(&dir, "IMG_0001.tif", Some("2026:08:29 18:00:00"));
    frame(&dir, "IMG_0002.tif", Some("2026:08:29 18:30:00"));
    let identity = dir.display().to_string();
    let cwd = common::tmp_dir("groups_cli_batch_nothing_cwd");
    let (_, result) = planned(&cwd, &dir, &["--quiet"]);
    assert_eq!(result.code, Some(1), "stderr: {}", result.stderr);
    assert!(
        result.stderr.contains(&format!("--only: {identity}")),
        "{}",
        result.stderr
    );
    let (ran, result) = planned(&cwd, &dir, &["--only", &identity]);
    assert!(result.success, "stderr: {}", result.stderr);
    assert_eq!(ran, [identity]);
}
