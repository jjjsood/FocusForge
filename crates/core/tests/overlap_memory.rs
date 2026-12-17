// SPDX-License-Identifier: GPL-3.0-only

//! Its own test binary: a counting `#[global_allocator]` is process-wide, so a
//! sibling test in the same binary would inflate the reading.
//!
//! Safety: `GlobalAlloc` is an `unsafe trait` and measuring live heap needs
//! it; the allow is local to this test binary.
#![allow(unsafe_code)]

mod common;

use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use focusforge_core::align::align_overlap_bytes;
use focusforge_core::io::TiffStack;
use focusforge_core::job::{JobControl, JobProgress};
use focusforge_core::params::{ParamValue, ParamValues, StackContext};
use focusforge_core::pipeline::{
    AlignRequest, FuseOutcome, FuseOutput, FuseReport, FuseRequest, RunStage, StageObserver,
};
use focusforge_core::registry;

#[path = "common/counting_alloc.rs"]
mod counting_alloc;
use counting_alloc::{LIVE, peak_since_reset, reset_peak};

#[global_allocator]
static ALLOCATOR: counting_alloc::ProcessWide = counting_alloc::ProcessWide;

/// Serializes memory-measuring tests in this binary against each other.
static SERIAL: Mutex<()> = Mutex::new(());

const FRAMES: usize = 6;

/// Notes whether a tile had work before the fuse stage was announced: the
/// fuse job runs beside the alignment.
#[derive(Default)]
struct OverlapSeen {
    fuse_announced: AtomicBool,
    tiles_before_fuse: AtomicBool,
}

impl StageObserver for OverlapSeen {
    fn stage(&self, stage: RunStage) {
        if matches!(stage, RunStage::Fuse) {
            self.fuse_announced.store(true, Ordering::SeqCst);
        }
    }

    fn tick(&self, progress: &JobProgress) {
        if !self.fuse_announced.load(Ordering::SeqCst) && progress.unit_total > 0 {
            self.tiles_before_fuse.store(true, Ordering::SeqCst);
        }
    }
}

fn frames() -> Vec<PathBuf> {
    let mut frames: Vec<PathBuf> = std::fs::read_dir(common::mantis_512_dir().join("frames"))
        .expect("the fixture's frames directory exists")
        .flatten()
        .map(|entry| entry.path())
        .collect();
    frames.sort();
    frames.truncate(FRAMES);
    frames
}

fn align_values(policy: &str, reference: &str) -> ParamValues {
    let mut values = ParamValues::new();
    values.insert(
        "reference-policy".to_string(),
        ParamValue::Enum(policy.to_string()),
    );
    values.insert(
        "reference-frame".to_string(),
        ParamValue::Enum(reference.to_string()),
    );
    // The shipped iteration count costs seconds this memory shape does not need.
    values.insert("max-iterations".to_string(), ParamValue::Int(40));
    values
}

fn request(label: &str, (policy, reference): (&str, &str), max_host_memory: u64) -> FuseRequest {
    let root = common::tmp_dir(&format!("overlap_memory_{label}"));
    FuseRequest {
        frames: frames(),
        output: FuseOutput::Hold(root.join("held")),
        scratch_root: root.join("scratch"),
        staging_key: label.to_string(),
        algorithm: registry::find_stack("weighted-average")
            .expect("weighted-average is registered"),
        explicit: ParamValues::new(),
        align: Some(AlignRequest {
            algorithm: registry::find_align("pyramidal-ecc").expect("pyramidal-ecc is registered"),
            explicit: align_values(policy, reference),
            // The fixture's frames do not converge; a failed frame keeps the identity.
            lax: true,
        }),
        crop: false,
        equalize: None,
        defects: None,
        // Below the 512 px frame, so several tiles are in flight.
        tile_size: Some(256),
        max_host_memory: Some(max_host_memory),
        backend: None,
        align_backend: None,
        resume: false,
        cache: false,
        poll: Duration::from_millis(5),
        free_space: None,
        raw_precision: Default::default(),
    }
}

struct Measured {
    report: FuseReport,
    /// Live heap the run added above what was live before it started.
    peak: u64,
    overlapped: bool,
}

fn measure(request: &FuseRequest) -> Measured {
    let seen = OverlapSeen::default();
    let before = LIVE.load(Ordering::SeqCst);
    reset_peak();
    let outcome = focusforge_core::pipeline::run(request, &seen, JobControl::new(), None)
        .expect("the run completes");
    let peak = (peak_since_reset() - before) as u64;
    let FuseOutcome::Completed(report) = outcome else {
        panic!("the run was cancelled");
    };
    Measured {
        report: *report,
        peak,
        overlapped: seen.tiles_before_fuse.load(Ordering::SeqCst),
    }
}

/// The host bytes one align worker needs under `(policy, reference)`, as the
/// run itself computes them.
fn worker_bytes((policy, reference): (&str, &str)) -> Option<u64> {
    let stack = TiffStack::open_files(&frames()).expect("the frames open");
    let (width, height) = stack.dimensions();
    let ctx = StackContext::new(
        stack.len(),
        width,
        height,
        stack.header(0).samples_per_pixel,
    );
    let mut cfg = common::align::resolved_defaults(&ctx);
    cfg.extend(align_values(policy, reference));
    align_overlap_bytes(&cfg, ctx, &stack)
}

/// Align workers and in-flight tiles are accounted inside the one host
/// budget, and the live heap an overlapped run reaches stays inside that
/// accounting. A sequential run of the same budget gives the whole of it to
/// the alignment, so the overlap never accounts more bytes or runs more
/// workers for it. Peaks are not compared across runs: two chain directions
/// from the middle frame peak higher than one from the last, and how far
/// concurrent workers' buffers coincide varies from run to run.
#[test]
fn overlapped_peak_live_heap_stays_inside_the_host_budget() {
    let _guard = SERIAL.lock().unwrap();
    let budget = 768 << 20;

    for pass in [("anchor", "first"), ("chain", "middle")] {
        let what = format!("{}/{}", pass.0, pass.1);
        let run = measure(&request(&format!("overlapped_{}", pass.0), pass, budget));
        assert!(
            run.overlapped,
            "{what}: a tile had work before the alignment returned"
        );
        assert_eq!(run.report.align_source, "computed", "{what}");
        let accounted = run.report.accounted_bytes_in_flight
            + run
                .report
                .align_accounted_bytes
                .expect("a computed alignment accounts its bytes");
        assert!(
            accounted <= budget,
            "{what}: {} B of tiles and {:?} B of align workers exceed the {budget} B budget",
            run.report.accounted_bytes_in_flight,
            run.report.align_accounted_bytes
        );
        assert!(
            run.peak <= accounted,
            "{what}: peak live heap {} B exceeds the accounted {accounted} B",
            run.peak
        );

        // The same chain alignment composed last starts its fuse after it.
        if pass.0 == "chain" {
            let sequential = measure(&request("sequential_chain", ("chain", "last"), budget));
            assert!(
                !sequential.overlapped,
                "{what}: chain/last stays sequential"
            );
            assert!(
                run.report.align_workers <= sequential.report.align_workers,
                "{what}: {:?} overlapped workers exceed {:?} sequential ones",
                run.report.align_workers,
                sequential.report.align_workers
            );
            assert!(
                run.report.align_accounted_bytes <= sequential.report.align_accounted_bytes,
                "{what}: {:?} B of overlapped align workers exceed the sequential {:?} B",
                run.report.align_accounted_bytes,
                sequential.report.align_accounted_bytes
            );
        }
    }
}

/// A budget that holds one align worker and nothing beside the tiles runs
/// sequentially: one worker, and the live heap stays inside that budget.
#[test]
fn a_budget_for_one_worker_alone_runs_sequentially() {
    let _guard = SERIAL.lock().unwrap();

    for pass in [("anchor", "first"), ("chain", "middle")] {
        let what = format!("{}/{}", pass.0, pass.1);
        let budget = worker_bytes(pass).expect("this alignment can overlap");
        let run = measure(&request(&format!("one_worker_{}", pass.0), pass, budget));
        assert!(
            !run.overlapped,
            "{what}: no tile has work before the alignment returns"
        );
        assert_eq!(run.report.align_workers, Some(1), "{what}");
        assert_eq!(run.report.align_accounted_bytes, Some(budget), "{what}");
        assert!(
            run.peak <= budget,
            "{what}: peak live heap {} B exceeds the {budget} B budget",
            run.peak
        );
    }
}

/// Align workers are sized from what the tiles leave of the budget, not from
/// the whole of it: a budget one byte short of two workers beside the tiles
/// runs one, where the whole budget would hold more.
#[test]
fn align_workers_get_the_budget_the_tiles_leave() {
    let _guard = SERIAL.lock().unwrap();

    for pass in [("anchor", "first"), ("chain", "middle")] {
        let what = format!("{}/{}", pass.0, pass.1);
        // The roomy run gives the tiles' share and the cost of one more worker.
        let roomy = measure(&request(&format!("roomy_{}", pass.0), pass, 768 << 20));
        let tiles = roomy.report.accounted_bytes_in_flight;
        let workers = roomy.report.align_workers.expect("the alignment ran");
        let all = roomy
            .report
            .align_accounted_bytes
            .expect("a computed alignment accounts its bytes");
        assert!(workers >= 2, "{what}: {workers} workers at 768 MiB");
        let one = worker_bytes(pass).expect("this alignment can overlap");
        let per_worker = (all - one) / (workers as u64 - 1);

        let budget = tiles + one + per_worker - 1;
        let run = measure(&request(&format!("tight_{}", pass.0), pass, budget));
        assert!(
            run.overlapped,
            "{what}: a tile had work before the alignment returned"
        );
        assert_eq!(
            run.report.accounted_bytes_in_flight, tiles,
            "{what}: the tiles' share is thread-bound at both budgets"
        );
        assert_eq!(run.report.align_workers, Some(1), "{what}");
        let align = run
            .report
            .align_accounted_bytes
            .expect("a computed alignment accounts its bytes");
        assert!(
            tiles + align <= budget,
            "{what}: {tiles} B of tiles and {align} B of align workers exceed the {budget} B budget"
        );
        assert!(
            run.peak <= tiles + align,
            "{what}: peak live heap {} B exceeds the accounted {} B",
            run.peak,
            tiles + align
        );
    }
}
