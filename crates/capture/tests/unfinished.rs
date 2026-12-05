// SPDX-License-Identifier: GPL-3.0-or-later
//! Run folders under an output folder: the free name of a new one and the
//! reader that lists the runs a stop, a failure or a crash left unfinished.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use focusforge_capture::run_folder::{
    PLAN_FILE, RUN_PREFIX, RunScan, SWEEP_PREFIX, UnfinishedRun, free_run_dir, unfinished_runs,
};
use focusforge_capture::second_axis::Plan;
use focusforge_core::project::capture_log::{
    CAPTURE_LOG, CAPTURE_LOG_VERSION, CaptureRecord, PositionProvenance, ShotRecord,
};
use tempfile::TempDir;

const TARGETS: [i64; 3] = [0, 1_000_000, 2_000_000];

/// A log in `folder`: the run record, then one shot per `(index, pass)` taken
/// at `unix_ms + position in the list`.
fn write_log(folder: &Path, shots: &[(usize, u32)], unix_ms: u64) {
    fs::create_dir_all(folder).unwrap();
    let mut text = String::new();
    let run = CaptureRecord::Run {
        version: CAPTURE_LOG_VERSION,
        targets_nm: TARGETS.to_vec(),
    };
    text.push_str(&serde_json::to_string(&run).unwrap());
    text.push('\n');
    for (n, &(index, pass)) in shots.iter().enumerate() {
        let shot = CaptureRecord::Shot(ShotRecord {
            index,
            pass,
            target_nm: TARGETS[index],
            reported_nm: TARGETS[index],
            provenance: PositionProvenance::Read,
            unix_ms: unix_ms + n as u64,
            frame: None,
            second_axis: None,
        });
        text.push_str(&serde_json::to_string(&shot).unwrap());
        text.push('\n');
    }
    fs::write(folder.join(CAPTURE_LOG), text).unwrap();
}

fn main_pass(shots: usize) -> Vec<(usize, u32)> {
    (0..shots).map(|index| (index, 0)).collect()
}

fn write_plan(folder: &Path, count: u32) {
    fs::create_dir_all(folder).unwrap();
    let record = serde_json::json!({
        "plan": { "start": 0, "step": 90, "count": count },
        "targets_nm": TARGETS,
    });
    fs::write(folder.join(PLAN_FILE), record.to_string()).unwrap();
}

/// Every file under `dir` with its bytes, keyed by path relative to `dir`.
fn snapshot(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    fn walk(root: &Path, dir: &Path, into: &mut BTreeMap<PathBuf, Vec<u8>>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(root, &path, into);
            } else {
                into.insert(
                    path.strip_prefix(root).unwrap().to_path_buf(),
                    fs::read(&path).unwrap(),
                );
            }
        }
    }
    let mut into = BTreeMap::new();
    walk(dir, dir, &mut into);
    into
}

fn names(runs: &[UnfinishedRun]) -> Vec<String> {
    runs.iter()
        .map(|run| run.dir.file_name().unwrap().to_string_lossy().into_owned())
        .collect()
}

/// One run folder per state `unfinished_runs` tells apart, plus the folders it
/// ignores.
fn write_every_state(p: &Path) {
    // Listed, with names that sort the other way round from their start.
    write_log(&p.join("live-stack-b"), &main_pass(2), 1_000);
    write_log(&p.join("live-stack-a"), &main_pass(1), 9_000);
    // A re-shoot pass: shot 2 of pass 1 does not make the main pass complete.
    write_log(
        &p.join("live-stack-reshoot"),
        &[(0, 0), (1, 0), (2, 1)],
        5_000,
    );
    // A torn last line is ignored.
    write_log(&p.join("live-stack-torn"), &main_pass(1), 6_000);
    let torn = p.join("live-stack-torn").join(CAPTURE_LOG);
    let mut bytes = fs::read(&torn).unwrap();
    bytes.extend_from_slice(br#"{"record":"shot","index":1"#);
    fs::write(&torn, bytes).unwrap();
    // A plan run: two of three positions have their log.
    let plan2 = p.join("live-stack-plan-2of3");
    write_plan(&plan2, 3);
    write_log(&plan2.join("position-0-0-degrees"), &main_pass(3), 7_000);
    write_log(&plan2.join("position-1-90-degrees"), &main_pass(3), 7_100);

    // Not listed.
    write_log(&p.join("live-stack-finished"), &main_pass(3), 2_000);
    let plan3 = p.join("live-stack-plan-finished");
    write_plan(&plan3, 2);
    write_log(&plan3.join("position-0-0-degrees"), &main_pass(3), 2_000);
    write_log(&plan3.join("position-1-90-degrees"), &main_pass(3), 2_100);
    fs::create_dir_all(p.join("live-stack-unreadable-log")).unwrap();
    fs::write(
        p.join("live-stack-unreadable-log").join(CAPTURE_LOG),
        "not a log\n",
    )
    .unwrap();
    write_plan(&p.join("live-stack-unreadable-plan"), 3);
    fs::write(p.join("live-stack-unreadable-plan").join(PLAN_FILE), "{").unwrap();
    write_log(&p.join("search-2026-12-02-100000"), &main_pass(1), 3_000);
    write_log(&p.join("position-0-0-degrees"), &main_pass(1), 3_000);
    fs::create_dir_all(p.join("holiday")).unwrap();
    fs::write(p.join("holiday").join("IMG_0001.jpg"), b"jpeg").unwrap();
    fs::write(p.join("notes.txt"), b"notes").unwrap();
}

#[test]
fn unfinished_runs_finds_each_state() {
    let parent = TempDir::new().unwrap();
    let p = parent.path();

    assert!(unfinished_runs(&p.join("not-there")).is_empty());
    assert!(unfinished_runs(p).is_empty(), "an empty parent");

    write_every_state(p);
    let before = snapshot(p);
    let runs = unfinished_runs(p);
    assert_eq!(snapshot(p), before, "reading changes nothing");

    assert_eq!(
        names(&runs),
        [
            "live-stack-a",
            "live-stack-plan-2of3",
            "live-stack-torn",
            "live-stack-reshoot",
            "live-stack-b"
        ],
        "newest first by the first shot, not by name"
    );
    let progress = |run: &UnfinishedRun| (run.done, run.total);
    assert_eq!(progress(&runs[0]), (1, 3));
    assert_eq!(progress(&runs[1]), (6, 9), "plan: 2 positions of 3 stacks");
    assert_eq!(progress(&runs[2]), (1, 3), "the torn line does not count");
    assert_eq!(progress(&runs[3]), (2, 3), "pass 1 shots do not count");
    assert_eq!(progress(&runs[4]), (2, 3));
    assert_eq!(runs[0].dir, p.join("live-stack-a"));
    assert_eq!(runs[0].targets_nm, TARGETS);
    assert_eq!(runs[0].plan, None);
    assert_eq!(runs[0].started_unix_ms, 9_000);
    assert_eq!(
        runs[1].plan,
        Some(Plan {
            start: 0,
            step: 90,
            count: 3
        })
    );
    assert_eq!(runs[1].targets_nm, TARGETS);
    assert_eq!(runs[1].started_unix_ms, 7_000);

    // A log directly in a parent is that parent's own, older run.
    let legacy = TempDir::new().unwrap();
    write_log(legacy.path(), &main_pass(2), 4_000);
    fs::create_dir_all(legacy.path().join("position-0-0-degrees")).unwrap();
    let runs = unfinished_runs(legacy.path());
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].dir, legacy.path());
    assert_eq!(progress(&runs[0]), (2, 3));
}

#[test]
fn free_run_dir_takes_a_suffix_in_the_same_second() {
    let parent = TempDir::new().unwrap();
    let now = jiff::civil::date(2026, 12, 2)
        .at(14, 5, 9, 0)
        .in_tz("UTC")
        .unwrap();
    let stamp = "2026-12-02-140509";

    let first = free_run_dir(parent.path(), RUN_PREFIX, &now);
    assert_eq!(first, parent.path().join(format!("live-stack-{stamp}")));
    assert!(!first.exists(), "the name is picked, not created");
    fs::create_dir(&first).unwrap();
    let second = free_run_dir(parent.path(), RUN_PREFIX, &now);
    assert_eq!(second, parent.path().join(format!("live-stack-{stamp}-2")));
    fs::create_dir(&second).unwrap();
    let third = free_run_dir(parent.path(), RUN_PREFIX, &now);
    assert_eq!(third, parent.path().join(format!("live-stack-{stamp}-3")));

    let sweep = free_run_dir(parent.path(), SWEEP_PREFIX, &now);
    assert_eq!(sweep, parent.path().join(format!("search-{stamp}")));
}

/// A fixed modified time, so a rewrite can put it back.
fn long_ago() -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000)
}

/// Writes `shots` into `folder`'s log and sets the log's modified time.
fn write_log_at(folder: &Path, shots: &[(usize, u32)], unix_ms: u64) {
    write_log(folder, shots, unix_ms);
    fs::OpenOptions::new()
        .write(true)
        .open(folder.join(CAPTURE_LOG))
        .unwrap()
        .set_modified(long_ago())
        .unwrap();
}

/// Main pass done up to shot 1, and a re-shoot of shot 2: unfinished, and as
/// long in bytes as [`main_pass`]`(3)`, which is finished.
const UNFINISHED_SAME_LENGTH: [(usize, u32); 3] = [(0, 0), (1, 0), (2, 1)];

/// A scan through `scan` and a cold one agree on `p`, twice in a row.
fn assert_scans_agree(scan: &mut RunScan, p: &Path, after: &str) {
    let cold = unfinished_runs(p);
    assert_eq!(scan.scan(p), cold, "after {after}");
    assert_eq!(scan.scan(p), cold, "unchanged, after {after}");
}

#[test]
fn rescan_follows_folder_changes() {
    let parent = TempDir::new().unwrap();
    let p = parent.path();
    write_every_state(p);
    let mut scan = RunScan::default();
    assert_scans_agree(&mut scan, p, "the first scan");

    // Shots appended to an unfinished log until it finishes.
    for shots in [2, 3] {
        write_log(&p.join("live-stack-a"), &main_pass(shots), 9_000);
        assert_scans_agree(&mut scan, p, &format!("{shots} shots in live-stack-a"));
    }
    assert!(!names(&unfinished_runs(p)).contains(&"live-stack-a".to_string()));

    // A torn last line truncated away.
    let torn = p.join("live-stack-torn").join(CAPTURE_LOG);
    let torn_tail = br#"{"record":"shot","index":1"#.len() as u64;
    fs::OpenOptions::new()
        .write(true)
        .open(&torn)
        .unwrap()
        .set_len(fs::metadata(&torn).unwrap().len() - torn_tail)
        .unwrap();
    assert_scans_agree(&mut scan, p, "the torn line was cut");

    // A new run folder, then a removed one.
    write_log(&p.join("live-stack-new"), &main_pass(2), 20_000);
    assert_scans_agree(&mut scan, p, "a new run folder");
    fs::remove_dir_all(p.join("live-stack-b")).unwrap();
    assert_scans_agree(&mut scan, p, "a removed run folder");

    // A plan run: a position folder with no log yet, then its log, then a
    // log in a second position folder.
    let plan = p.join("live-stack-plan-2of3");
    fs::create_dir(plan.join("position-2-180-degrees")).unwrap();
    assert_scans_agree(&mut scan, p, "a position folder without a log");
    write_log(&plan.join("position-2-180-degrees"), &main_pass(1), 7_200);
    assert_scans_agree(&mut scan, p, "a position log added");
    write_log(&plan.join("position-3-270-degrees"), &main_pass(3), 7_300);
    assert_scans_agree(&mut scan, p, "a second position log added");

    // An unreadable log and an unreadable plan record, each replaced.
    write_log(&p.join("live-stack-unreadable-log"), &main_pass(1), 30_000);
    assert_scans_agree(&mut scan, p, "the unreadable log was replaced");
    write_plan(&p.join("live-stack-unreadable-plan"), 3);
    assert_scans_agree(&mut scan, p, "the unreadable plan record was replaced");

    fs::remove_dir_all(&plan).unwrap();
    assert_scans_agree(&mut scan, p, "a removed plan run");
}

#[test]
fn rescan_skips_unchanged_logs() {
    const RUNS: usize = 400;
    let parent = TempDir::new().unwrap();
    let p = parent.path();
    let run = |n: usize| p.join(format!("live-stack-{n:04}"));
    for n in 0..RUNS {
        write_log_at(&run(n), &main_pass(3), 1_000);
    }
    let mut scan = RunScan::default();
    assert!(scan.scan(p).is_empty(), "every run is finished");

    // Each log becomes that of an unfinished run, with the length and the
    // modified time it had: a scan that read it again would list every run.
    let length = fs::metadata(run(0).join(CAPTURE_LOG)).unwrap().len();
    for n in 0..RUNS {
        write_log_at(&run(n), &UNFINISHED_SAME_LENGTH, 1_000);
        assert_eq!(
            fs::metadata(run(n).join(CAPTURE_LOG)).unwrap().len(),
            length,
            "the rewrite keeps the length"
        );
    }

    let started = Instant::now();
    let warm = scan.scan(p);
    let warm_time = started.elapsed();
    let started = Instant::now();
    let cold = unfinished_runs(p);
    let cold_time = started.elapsed();
    println!("{RUNS} finished runs: cold {cold_time:?}, warm {warm_time:?}");

    assert_eq!(cold.len(), RUNS, "a cold scan reads the rewritten logs");
    assert!(warm.is_empty(), "the warm rescan did not read them");
}

#[test]
fn rescan_of_a_vanished_parent() {
    let dir = TempDir::new().unwrap();
    let parent = dir.path().join("output");
    let mut scan = RunScan::default();
    assert!(scan.scan(&parent).is_empty(), "a missing parent");

    write_log_at(&parent.join("live-stack-a"), &UNFINISHED_SAME_LENGTH, 1_000);
    assert_eq!(names(&scan.scan(&parent)), ["live-stack-a"]);
    fs::remove_dir_all(&parent).unwrap();
    assert!(scan.scan(&parent).is_empty(), "a removed parent");

    // The parent returns with a finished run of the same name, length and
    // modified time: nothing of the earlier result is reused.
    write_log_at(&parent.join("live-stack-a"), &main_pass(3), 1_000);
    assert!(
        scan.scan(&parent).is_empty(),
        "a restored parent is read fresh"
    );

    let file = dir.path().join("a-file");
    fs::write(&file, b"x").unwrap();
    assert!(scan.scan(&file).is_empty(), "a parent that is not a folder");
}
