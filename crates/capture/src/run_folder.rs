// SPDX-License-Identifier: GPL-3.0-or-later
//! Run folders: every capture lands in its own subfolder of the output folder,
//! and the runs a stop, a failure or a crash left unfinished are found again
//! from what they wrote to disk.

use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use focusforge_core::project::capture_log::{self, CAPTURE_LOG, CaptureLog};
pub use jiff::ZonedDateTime;
use serde::{Deserialize, Serialize};

use crate::second_axis::{POSITION_PREFIX, Plan};

/// Name prefix of a focus-stack run folder.
pub const RUN_PREFIX: &str = "live-stack";
/// Name prefix of a search sweep folder.
pub const SWEEP_PREFIX: &str = "search";
/// The file a second-axis run writes into its run folder.
pub const PLAN_FILE: &str = "second-axis-plan.json";

/// A second-axis run's plan and focus targets, as [`PLAN_FILE`] holds them.
#[derive(Debug, Serialize, Deserialize)]
struct PlanRecord {
    plan: Plan,
    targets_nm: Vec<i64>,
}

/// Writes [`PLAN_FILE`] into `dir`; a record already there is an error.
pub(crate) fn write_plan(dir: &Path, plan: &Plan, targets_nm: &[i64]) -> std::io::Result<()> {
    let record = serde_json::to_vec(&PlanRecord {
        plan: *plan,
        targets_nm: targets_nm.to_vec(),
    })
    .expect("a plan record serializes");
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dir.join(PLAN_FILE))?
        .write_all(&record)
}

/// `<parent>/<prefix>-<date-time>` for `now`, with `-2`, `-3`, … appended while
/// the name is taken. The folder is not created. The date-time carries no `:`,
/// so the name is valid on every platform.
pub fn free_run_dir(parent: &Path, prefix: &str, now: &ZonedDateTime) -> PathBuf {
    let stamp = now.strftime("%Y-%m-%d-%H%M%S");
    let plain = parent.join(format!("{prefix}-{stamp}"));
    std::iter::once(plain)
        .chain((2..).map(|n| parent.join(format!("{prefix}-{stamp}-{n}"))))
        .find(|candidate| !candidate.exists())
        .expect("an unbounded range has a free name")
}

/// A run that did not shoot every one of its shots.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnfinishedRun {
    /// The run folder; with a plan, the folder that holds the position folders.
    pub dir: PathBuf,
    /// Main-pass shots logged, over all positions of a plan.
    pub done: usize,
    /// Main-pass shots the run takes.
    pub total: usize,
    pub targets_nm: Vec<i64>,
    /// The second-axis plan of the run, if it had one.
    pub plan: Option<Plan>,
    /// When the first main-pass shot was taken, in Unix milliseconds; the log's
    /// or plan record's modification time while there is none.
    pub started_unix_ms: u64,
}

/// The unfinished runs in `parent` and its direct subfolders, newest first.
///
/// A folder holding a `capture-log.ndjson` is a single run; one holding
/// [`PLAN_FILE`] is a second-axis run whose logs lie in its `position-…`
/// folders. A sweep (`search-…`) and a position folder are not candidates; a
/// run with an unreadable log or plan record is not listed.
pub fn unfinished_runs(parent: &Path) -> Vec<UnfinishedRun> {
    RunScan::default().scan(parent)
}

/// Length and modified time of a file; `None` when it is absent or not a file.
type Stamp = Option<(u64, SystemTime)>;

/// What [`read_run`] found in a folder, with the stamps of the files it read.
#[derive(Debug)]
struct Entry {
    stamps: Vec<(PathBuf, Stamp)>,
    run: Option<UnfinishedRun>,
}

/// [`unfinished_runs`] that reads a folder's logs again only when one of them
/// changed, appeared or went. A file is unchanged when its length and modified
/// time are, so a same-length rewrite within one timestamp tick goes unseen.
#[derive(Debug, Default)]
pub struct RunScan {
    entries: HashMap<PathBuf, Entry>,
}

impl RunScan {
    /// The same list as [`unfinished_runs`]`(parent)`.
    pub fn scan(&mut self, parent: &Path) -> Vec<UnfinishedRun> {
        let Ok(entries) = fs::read_dir(parent) else {
            self.entries.clear();
            return Vec::new();
        };
        let sweep = format!("{SWEEP_PREFIX}-");
        let mut candidates = vec![parent.to_path_buf()];
        candidates.extend(
            entries
                .filter_map(Result::ok)
                .filter(|entry| {
                    let name = entry.file_name();
                    let name = name.to_string_lossy();
                    !name.starts_with(POSITION_PREFIX) && !name.starts_with(&sweep)
                })
                .map(|entry| entry.path())
                .filter(|path| path.is_dir()),
        );
        let mut kept = HashMap::with_capacity(candidates.len());
        let mut runs = Vec::new();
        for dir in candidates {
            let stamps = stamps_of(&dir);
            let cached = self.entries.remove(&dir);
            let entry = match (cached, stamps) {
                (Some(entry), Some(stamps)) if entry.stamps == stamps => entry,
                (_, Some(stamps)) => Entry {
                    stamps,
                    run: read_run(&dir),
                },
                // A modified time that cannot be read cannot be compared.
                (_, None) => {
                    runs.extend(read_run(&dir).filter(|run| run.done < run.total));
                    continue;
                }
            };
            runs.extend(entry.run.clone().filter(|run| run.done < run.total));
            kept.insert(dir, entry);
        }
        self.entries = kept;
        runs.sort_by(|a, b| {
            b.started_unix_ms
                .cmp(&a.started_unix_ms)
                .then_with(|| b.dir.cmp(&a.dir))
        });
        runs
    }
}

/// The stamps of every file [`read_run`] reads in `dir`: the plan file, then
/// the log, or for a plan run each position log. `None` when a modified time
/// is unavailable.
fn stamps_of(dir: &Path) -> Option<Vec<(PathBuf, Stamp)>> {
    let plan_file = dir.join(PLAN_FILE);
    let plan = stamp(&plan_file)?;
    let mut stamps = vec![(plan_file, plan)];
    if plan.is_none() {
        let log = dir.join(CAPTURE_LOG);
        let log_stamp = stamp(&log)?;
        stamps.push((log, log_stamp));
        return Some(stamps);
    }
    let mut positions = Vec::new();
    for entry in fs::read_dir(dir).ok()?.filter_map(Result::ok) {
        if !entry
            .file_name()
            .to_string_lossy()
            .starts_with(POSITION_PREFIX)
        {
            continue;
        }
        let log = entry.path().join(CAPTURE_LOG);
        let log_stamp = stamp(&log)?;
        if log_stamp.is_some() {
            positions.push((log, log_stamp));
        }
    }
    positions.sort_by(|a, b| a.0.cmp(&b.0));
    stamps.extend(positions);
    Some(stamps)
}

/// `Some(None)` for an absent file or a folder; `None` when the modified time
/// cannot be read.
fn stamp(path: &Path) -> Option<Stamp> {
    let Ok(meta) = fs::metadata(path) else {
        return Some(None);
    };
    if !meta.is_file() {
        return Some(None);
    }
    Some(Some((meta.len(), meta.modified().ok()?)))
}

fn read_run(dir: &Path) -> Option<UnfinishedRun> {
    let plan_file = dir.join(PLAN_FILE);
    if plan_file.is_file() {
        let record: PlanRecord = serde_json::from_slice(&fs::read(&plan_file).ok()?).ok()?;
        let mut done = 0;
        let mut started = None;
        for entry in fs::read_dir(dir).ok()?.filter_map(Result::ok) {
            let path = entry.path();
            let named = entry
                .file_name()
                .to_string_lossy()
                .starts_with(POSITION_PREFIX);
            if !named || !path.join(CAPTURE_LOG).is_file() {
                continue;
            }
            let log = capture_log::read(&path.join(CAPTURE_LOG)).ok()?;
            done += main_pass_done(&log);
            started = [started, first_main_shot(&log)].into_iter().flatten().min();
        }
        return Some(UnfinishedRun {
            dir: dir.to_path_buf(),
            done,
            total: record.plan.count as usize * record.targets_nm.len(),
            targets_nm: record.targets_nm,
            plan: Some(record.plan),
            started_unix_ms: started.unwrap_or_else(|| modified_ms(&plan_file)),
        });
    }
    let log_file = dir.join(CAPTURE_LOG);
    if !log_file.is_file() {
        return None;
    }
    let log = capture_log::read(&log_file).ok()?;
    Some(UnfinishedRun {
        dir: dir.to_path_buf(),
        done: main_pass_done(&log),
        total: log.targets_nm.len(),
        started_unix_ms: first_main_shot(&log).unwrap_or_else(|| modified_ms(&log_file)),
        targets_nm: log.targets_nm,
        plan: None,
    })
}

/// Distinct main-pass shot indices in `log`.
fn main_pass_done(log: &CaptureLog) -> usize {
    log.shots
        .iter()
        .filter(|shot| shot.pass == 0)
        .map(|shot| shot.index)
        .collect::<BTreeSet<_>>()
        .len()
}

fn first_main_shot(log: &CaptureLog) -> Option<u64> {
    log.shots
        .iter()
        .find(|shot| shot.pass == 0)
        .map(|shot| shot.unix_ms)
}

fn modified_ms(path: &Path) -> u64 {
    fs::metadata(path)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |since| since.as_millis() as u64)
}
