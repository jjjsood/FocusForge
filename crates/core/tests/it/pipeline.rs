// SPDX-License-Identifier: GPL-3.0-only

//! `focusforge_core::pipeline::run` on its own, over `fixtures/mantis-512`:
//! parameter resolution against the frames the driver actually opens, the
//! `Cancelling` interval during alignment, and the pause/resume segment
//! contract. `focusforge-cli` and `focusforge-gui` are this driver's two
//! callers; this file exercises the driver directly, through neither.

use crate::common;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::ThreadId;
use std::time::{Duration, Instant};

use crate::raw_dng::{DngSpec, write_dng};
use focusforge_core::algorithm::{
    AlgorithmError, AlignAlgorithm, AlignContext, AlignOutcome, AlignStatus, ReadBuf, ReadReq,
    StackAlgorithm, TileCtx, TileOutput, TileReader,
};
use focusforge_core::align::warp::WarpedTile;
use focusforge_core::align::{AlignError, FailurePolicy, Transform, TransformSlots};
use focusforge_core::defect_mask::DefectMask;
use focusforge_core::defect_repair::{DEMOSAIC_REACH, DefectReport, DefectSettings};
use focusforge_core::display::{PreviewCost, PreviewKind, PreviewKinds, StagePreview};
use focusforge_core::equalize::{EqualizeSettings, UNIT_GAIN};
use focusforge_core::fuse::laplacian::Laplacian;
use focusforge_core::gpu::{AlignBackend, BackendInfo, FuseMethod, RunRate, TileBackend};
use focusforge_core::io::{FrameDesc, FrameReader, TiffHeader, TiffSpec, TiffWriter};
use focusforge_core::job::{
    AlignIdentity, ControlState, FrameFingerprint, JobControl, JobProgress, JobStage,
    StackFingerprint, StageCache, StageKey,
};
use focusforge_core::params::{ParamDesc, ParamValue, ParamValues, Provenance};
use focusforge_core::pipeline::{
    self, ALIGN_RERUN_NOTICE, AlignRequest, FreeSpaceProbe, FuseOutcome, FuseOutput, FuseProduct,
    FuseReport, FuseRequest, PipelineError, PrepareSource, RunStage, StageObserver,
    VolumeShortfall, VolumeSpace,
};
use focusforge_core::project::{self, Project};
use focusforge_core::registry;
use focusforge_core::test_algorithms::Renamed;
use focusforge_core::tile::{
    Rect, SampleFormat, Tile, TileError, TilePlan, TileSchedulerOptions, TileSizeSource,
};
use focusforge_core::zmap::ZMapReader;

fn mantis_frames(count: usize) -> Vec<PathBuf> {
    let dir = common::mantis_512_dir().join("frames");
    let mut entries: Vec<PathBuf> = std::fs::read_dir(&dir)
        .expect("frames dir must exist")
        .flatten()
        .map(|e| e.path())
        .collect();
    entries.sort();
    entries.truncate(count);
    entries
}

/// `count` frames from `fixtures/mantis-64`, its three frames in order and
/// repeated when `count` exceeds three.
fn mantis_64_frames(count: usize) -> Vec<PathBuf> {
    let dir = common::fixtures_dir().join("mantis-64/frames");
    let mut entries: Vec<PathBuf> = std::fs::read_dir(&dir)
        .expect("frames dir must exist")
        .flatten()
        .map(|e| e.path())
        .collect();
    entries.sort();
    entries.into_iter().cycle().take(count).collect()
}

fn scratch(label: &str) -> PathBuf {
    let dir = std::path::absolute(env!("CARGO_TARGET_TMPDIR"))
        .expect("the tmp dir is absolutizable")
        .join(format!("pipeline_{label}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir must be creatable");
    dir
}

/// Seals `held` as the root of a new project at `target`.
fn seal_chain_alone(target: &Path, held: &project::HeldCheckpoint) {
    let entry = project::InMemoryCheckpoint {
        kind: project::InMemoryKind::Fused(held.clone()),
        parent: None,
    };
    project::seal_in_memory(target, &[entry], &[], None, false)
        .expect("the held checkpoint must seal");
}

/// A request over `frames`, no alignment, the golden tile geometry unless
/// overridden by the caller.
fn base_request(label: &str, frames: Vec<PathBuf>, explicit: ParamValues) -> FuseRequest {
    let root = scratch(label);
    FuseRequest {
        frames,
        output: FuseOutput::Seal(root.join("project.ffp")),
        scratch_root: root.join("scratch"),
        staging_key: label.to_string(),
        algorithm: registry::find_stack("laplacian").expect("laplacian must be registered"),
        explicit,
        align: None,
        crop: false,
        equalize: None,
        defects: None,
        tile_size: Some(448),
        max_host_memory: None,
        backend: None,
        align_backend: None,
        resume: false,
        cache: true,
        poll: Duration::from_millis(5),
        free_space: None,
        raw_precision: Default::default(),
    }
}

#[derive(Default)]
struct NoopObserver;
impl StageObserver for NoopObserver {}

/// Every path is on the volume `name` with `free` bytes free.
fn volume(name: &str, free: u64) -> std::io::Result<VolumeSpace> {
    Ok(VolumeSpace {
        volume: name.into(),
        free,
    })
}

/// A probe answering through `answer` that records every path it is asked about.
fn recording_probe(
    answer: impl Fn(&Path) -> std::io::Result<VolumeSpace> + Send + Sync + 'static,
) -> (FreeSpaceProbe, Arc<Mutex<Vec<PathBuf>>>) {
    let asked = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&asked);
    let probe: FreeSpaceProbe = Arc::new(move |path: &Path| {
        log.lock().expect("probe log").push(path.to_path_buf());
        answer(path)
    });
    (probe, asked)
}

/// Everything under `out_dir` is the volume "output", everything else "scratch".
fn two_volumes(out_dir: &Path, scratch_free: u64, output_free: u64) -> FreeSpaceProbe {
    let out_dir = out_dir.to_path_buf();
    recording_probe(move |path| {
        if path.starts_with(&out_dir) {
            volume("output", output_free)
        } else {
            volume("scratch", scratch_free)
        }
    })
    .0
}

fn run_plain(request: &FuseRequest) -> Result<FuseOutcome, PipelineError> {
    focusforge_core::pipeline::run(request, &NoopObserver, JobControl::new(), None)
}

/// The shortfalls `request` is refused with under `probe`.
fn refusal(request: &mut FuseRequest, probe: FreeSpaceProbe) -> Vec<VolumeShortfall> {
    request.free_space = Some(probe);
    match run_plain(request) {
        Err(PipelineError::DiskSpace(shortfalls)) => shortfalls,
        Err(other) => panic!("expected a disk-space refusal, got {other:?}"),
        Ok(_) => panic!("a volume that is short must refuse the run"),
    }
}

/// The one shortfall `request` is refused with when its single volume has
/// nothing free.
fn needed_on_one_volume(request: &mut FuseRequest) -> u64 {
    let shortfalls = refusal(request, recording_probe(|_| volume("only", 0)).0);
    assert_eq!(shortfalls.len(), 1, "{shortfalls:?}");
    shortfalls[0].needed
}

/// A request whose result goes to a directory of its own, apart from the
/// scratch root; returns that directory and the run directory.
fn split_request(label: &str, file: &str) -> (FuseRequest, PathBuf, PathBuf) {
    let mut request = base_request(label, mantis_frames(2), ParamValues::new());
    let out_dir = scratch(&format!("{label}_out"));
    request.output = FuseOutput::Seal(out_dir.join(file));
    let root = request
        .scratch_root
        .parent()
        .expect("run directory")
        .to_path_buf();
    (request, root, out_dir)
}

fn hold_beside_scratch(request: &mut FuseRequest) {
    request.output = FuseOutput::Hold(request.scratch_root.with_file_name("held"));
}

#[test]
fn run_space_staged_bytes_cover_written_staging() {
    for (frames, tile_size) in [(2, 448), (3, 448), (2, 256), (3, 256)] {
        let label = format!("space_staged_{frames}_{tile_size}");
        let make = || {
            // Three levels keep the 256-pixel tile larger than the support margin.
            let mut explicit = ParamValues::new();
            explicit.insert("levels".to_string(), ParamValue::Int(3));
            let mut request = base_request(&label, mantis_frames(frames), explicit);
            request.tile_size = Some(tile_size);
            hold_beside_scratch(&mut request);
            request
        };
        let needed = needed_on_one_volume(&mut make());
        let FuseOutcome::Completed(report) = run_plain(&make()).expect("the hold run completes")
        else {
            panic!("expected a completed run");
        };
        let FuseProduct::Held(held) = report.product else {
            panic!("a hold request reports a held checkpoint");
        };
        let written: u64 = [&held.composite, &held.zmap]
            .iter()
            .map(|file| std::fs::metadata(file).expect("held plane").len())
            .sum();
        assert!(
            needed >= written && needed - written < 256 * 1024,
            "{frames} frames, tile {tile_size}: needed {needed}, staged {written}"
        );
    }
}

#[test]
fn tiff_run_refuses_when_run_space_is_short() {
    let label = "space_short";
    let needed = needed_on_one_volume(&mut base_request(
        label,
        mantis_frames(2),
        ParamValues::new(),
    ));
    for free in [needed - 1, 0] {
        let mut request = base_request(label, mantis_frames(2), ParamValues::new());
        let root = request
            .scratch_root
            .parent()
            .expect("run directory")
            .to_path_buf();
        request.free_space = Some(recording_probe(move |_| volume("only", free)).0);
        let Err(error) = run_plain(&request) else {
            panic!("a run that does not fit must be refused");
        };
        let PipelineError::DiskSpace(shortfalls) = &error else {
            panic!("expected a disk-space refusal, got {error:?}");
        };
        assert_eq!(
            shortfalls.as_slice(),
            [VolumeShortfall {
                dirs: vec![request.scratch_root.clone(), root.clone()],
                path: root,
                needed,
                free
            }]
        );
        let text = error.to_string();
        for want in [
            format!("{needed} bytes"),
            format!("{free} bytes"),
            format!("{:.1} GB", needed as f64 / 1e9),
            format!("{:.1} GB", free as f64 / 1e9),
        ] {
            assert!(text.contains(&want), "{want:?} missing from {text}");
        }
        assert!(!request.scratch_root.join("projects").exists());
        assert!(!request.scratch_root.join("resume").exists());
    }
}

#[test]
fn run_space_is_summed_per_volume() {
    // Two volumes: one shortfall each, carrying only its own term.
    let (mut request, root, out_dir) = split_request("space_volumes", "project.ffp");
    let split = refusal(&mut request, two_volumes(&out_dir, 0, 0));
    assert_eq!(split.len(), 2, "{split:?}");
    let term = |dir: &Path| {
        split
            .iter()
            .find(|shortfall| shortfall.path == dir)
            .unwrap_or_else(|| panic!("{dir:?} missing from {split:?}"))
            .needed
    };
    let (scratch_term, output_term) = (term(&root), term(&out_dir));
    assert!(scratch_term > 0 && output_term > 0);
    for shortfall in &split {
        let want = if shortfall.path == root {
            vec![request.scratch_root.clone()]
        } else {
            vec![out_dir.clone()]
        };
        assert_eq!(
            shortfall.dirs, want,
            "each volume lists only its own directory"
        );
    }

    // One volume: the single shortfall carries the sum, at the first path.
    let (mut request, root, out_dir) = split_request("space_volumes", "project.ffp");
    let scratch_dir = request.scratch_root.clone();
    let one = refusal(&mut request, recording_probe(|_| volume("only", 0)).0);
    assert_eq!(
        one,
        [VolumeShortfall {
            dirs: vec![scratch_dir.clone(), out_dir.clone()],
            path: root,
            needed: scratch_term + output_term,
            free: 0
        }]
    );

    // Only the output volume short: only it is named, with its own bytes.
    let (mut request, _, out_dir) = split_request("space_volumes", "project.ffp");
    let only_output = refusal(&mut request, two_volumes(&out_dir, u64::MAX, 0));
    assert_eq!(
        only_output,
        [VolumeShortfall {
            dirs: vec![out_dir.clone()],
            path: out_dir,
            needed: output_term,
            free: 0
        }]
    );

    // A hold asks about the scratch root alone.
    let (mut request, root, _) = split_request("space_volumes", "project.ffp");
    hold_beside_scratch(&mut request);
    let (probe, asked) = recording_probe(|_| volume("only", 0));
    refusal(&mut request, probe);
    assert_eq!(asked.lock().expect("probe log").as_slice(), [root]);
}

#[test]
fn run_proceeds_when_run_space_suffices() {
    let held = |free: Option<u64>| {
        let mut request = base_request("space_proceeds", mantis_64_frames(2), ParamValues::new());
        hold_beside_scratch(&mut request);
        request.free_space = free.map(|free| recording_probe(move |_| volume("only", free)).0);
        let FuseOutcome::Completed(report) = run_plain(&request).expect("the run completes") else {
            panic!("expected a completed run");
        };
        let FuseProduct::Held(held) = report.product else {
            panic!("a hold request reports a held checkpoint");
        };
        std::fs::read(&held.composite).expect("composite is readable")
    };
    let mut request = base_request("space_proceeds", mantis_64_frames(2), ParamValues::new());
    hold_beside_scratch(&mut request);
    let needed = needed_on_one_volume(&mut request);
    assert_eq!(held(Some(needed)), held(None));

    // A sealed run whose two volumes each hold exactly their term.
    let (mut request, _, out_dir) = split_request("space_proceeds_seal", "project.ffp");
    request.frames = mantis_64_frames(2);
    let split = refusal(&mut request, two_volumes(&out_dir, 0, 0));
    let exact = |dir: &Path| split.iter().find(|s| s.path == dir).expect("volume").needed;
    let (mut request, root, out_dir) = split_request("space_proceeds_seal", "project.ffp");
    request.frames = mantis_64_frames(2);
    request.free_space = Some(two_volumes(&out_dir, exact(&root), exact(&out_dir)));
    assert!(matches!(
        run_plain(&request).expect("a run that exactly fits completes"),
        FuseOutcome::Completed(_)
    ));
}

#[test]
fn run_space_query_failure_refuses_the_run() {
    let (mut request, _, out_dir) = split_request("space_query", "a/b/project.ffp");
    let failing = out_dir.clone();
    let (probe, asked) = recording_probe(move |path| {
        if path.starts_with(&failing) {
            Err(std::io::Error::other("output volume refused"))
        } else {
            volume("scratch", u64::MAX)
        }
    });
    request.free_space = Some(probe);
    let Err(error) = run_plain(&request) else {
        panic!("an unanswered query must refuse the run");
    };
    let PipelineError::DiskSpaceQuery { path, .. } = &error else {
        panic!("expected a query failure, got {error:?}");
    };
    assert_eq!(path, &out_dir);
    let text = error.to_string();
    assert!(text.contains("output volume refused"), "{text}");
    assert!(text.contains(&out_dir.display().to_string()), "{text}");
    assert_eq!(
        asked
            .lock()
            .expect("probe log")
            .iter()
            .filter(|path| path.starts_with(&out_dir))
            .collect::<Vec<_>>(),
        [&out_dir]
    );
    assert!(!request.scratch_root.join("projects").exists());
    assert!(!request.scratch_root.join("resume").exists());
}

#[test]
fn check_free_space_sums_destinations_per_volume_for_any_caller() {
    let dir = scratch("free-space-direct");
    let (first, second) = (dir.join("first"), dir.join("second"));
    let destinations = [(first.as_path(), 10), (second.as_path(), 5)];

    let (probe, asked) = recording_probe(|_| volume("one", 14));
    let Err(PipelineError::DiskSpace(short)) =
        pipeline::check_free_space(Some(&probe), &destinations)
    else {
        panic!("15 bytes on a volume with 14 free must be refused");
    };
    assert_eq!(short.len(), 1, "{short:?}");
    assert_eq!((short[0].needed, short[0].free), (15, 14));
    assert_eq!(
        short[0].dirs,
        [first.clone(), second.clone()],
        "both destinations summed on the volume are listed"
    );
    assert_eq!(asked.lock().expect("probe log").len(), 2);

    let (probe, _) = recording_probe(|_| volume("one", 15));
    pipeline::check_free_space(Some(&probe), &destinations).expect("15 bytes fit 15 free");
    pipeline::check_free_space(None, &[(dir.as_path(), 1)])
        .expect("the system answers for one byte");
}

#[test]
fn free_space_measures_nearest_existing_ancestor() {
    let dir = scratch("free-space-ancestor");
    let missing = dir.join("not/yet/there");
    let (probe, asked) = recording_probe(|_| volume("one", 123));
    for target in [dir.as_path(), missing.as_path()] {
        assert_eq!(
            pipeline::free_space(Some(&probe), target).expect("the probe answers"),
            123,
            "{target:?}"
        );
    }
    let asked = asked.lock().expect("probe log");
    assert_eq!(
        *asked,
        [dir.clone(), dir.clone()],
        "a missing folder is measured where its nearest existing ancestor lives"
    );

    let failing = recording_probe(|_| Err(std::io::ErrorKind::PermissionDenied.into())).0;
    let error = pipeline::free_space(Some(&failing), &missing).expect_err("the probe refuses");
    assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
    assert!(
        pipeline::free_space(None, &missing).is_ok(),
        "the system answers for a missing folder too"
    );
}

#[test]
fn run_resolves_params_against_the_frames_it_opens() {
    // An explicit value wins over what `auto` would derive.
    let mut explicit = ParamValues::new();
    explicit.insert("levels".to_string(), ParamValue::Int(3));
    let request = base_request("resolves_explicit", mantis_frames(4), explicit);
    let outcome = focusforge_core::pipeline::run(&request, &NoopObserver, JobControl::new(), None)
        .expect("an explicit-levels run over four frames must complete");
    let FuseOutcome::Completed(report) = outcome else {
        panic!("expected a completed run");
    };
    assert_eq!(
        report.frame_count, 4,
        "the report must count the frames it actually opened"
    );
    let levels = report
        .stack_params
        .get("levels")
        .expect("levels must be resolved");
    assert_eq!(levels.value, ParamValue::Int(3));
    assert_eq!(levels.provenance, Provenance::Explicit);

    // With nothing explicit, `auto` derives its value from the stack this
    // call opens (512x512, the fixture's own crop) -- never from a context
    // built earlier or elsewhere.
    let request = base_request("resolves_auto", mantis_frames(4), ParamValues::new());
    let outcome = focusforge_core::pipeline::run(&request, &NoopObserver, JobControl::new(), None)
        .expect("an auto-levels run over four frames must complete");
    let FuseOutcome::Completed(report) = outcome else {
        panic!("expected a completed run");
    };
    let levels = report
        .stack_params
        .get("levels")
        .expect("levels must be resolved");
    assert_eq!(
        levels.value,
        ParamValue::Int(5),
        "auto_levels over the fixture's 512x512 crop must derive 5"
    );
    assert_eq!(levels.provenance, Provenance::Auto);
}

#[derive(Default)]
struct StageLog {
    stages: Mutex<Vec<&'static str>>,
}

impl StageObserver for StageLog {
    fn stage(&self, stage: RunStage) {
        let label = match stage {
            RunStage::Develop { .. } => "develop",
            RunStage::Prepare { .. } => "prepare",
            RunStage::Align { .. } => "align",
            RunStage::Fuse => "fuse",
            RunStage::Seal => "seal",
            RunStage::Finished => "finished",
        };
        self.stages
            .lock()
            .expect("no panic while logging")
            .push(label);
    }
}

#[test]
fn cancel_before_the_first_fuse_unit_reports_align_stage() {
    let align = AlignRequest {
        algorithm: registry::find_align("dummy-align").expect("dummy-align must be registered"),
        explicit: ParamValues::new(),
        lax: false,
    };
    let mut request = base_request("cancel_align", mantis_frames(2), ParamValues::new());
    request.align = Some(align);
    request.tile_size = Some(480); // the ragged variant: 512 does not divide evenly.

    let control = JobControl::new();
    // Requested before the driver ever runs: the align stage is still
    // reported, and the cancel lands before its first registration.
    control.cancel();
    assert_eq!(control.state(), ControlState::CancelRequested);

    let observer = StageLog::default();
    let outcome = focusforge_core::pipeline::run(&request, &observer, control, None)
        .expect("a pre-cancelled run must not error");

    match outcome {
        FuseOutcome::Cancelled {
            units_done,
            unit_total,
        } => {
            assert_eq!(units_done, 0);
            assert_eq!(unit_total, 0);
        }
        FuseOutcome::Completed(_) => panic!("a cancel requested before align must not complete"),
    }
    let stages = observer.stages.lock().unwrap();
    assert_eq!(
        *stages,
        vec!["align"],
        "the align stage must be reported, and no stage past it"
    );
}

/// Converges every frame and counts its `align_frame` calls; the call
/// numbered `cancel_on` requests a cancel on `control` before it returns.
/// Its schema is `pyramidal-ecc`'s, so a request can choose the reference
/// policy.
struct CancellingAlign {
    control: Arc<JobControl>,
    cancel_on: usize,
    calls: AtomicUsize,
}

impl AlignAlgorithm for CancellingAlign {
    fn id(&self) -> &str {
        "cancelling-align"
    }
    fn display_name(&self) -> &str {
        "Cancelling Align"
    }
    fn params(&self) -> &[ParamDesc] {
        registry::find_align("pyramidal-ecc")
            .expect("pyramidal-ecc must be registered")
            .params()
    }
    fn align_frame(
        &self,
        _ctx: &AlignContext<'_>,
        _frame: usize,
        _cfg: &ParamValues,
    ) -> Result<AlignOutcome, AlgorithmError> {
        if self.calls.fetch_add(1, Ordering::SeqCst) + 1 == self.cancel_on {
            self.control.cancel();
        }
        Ok(AlignOutcome {
            transform: Transform::identity(),
            status: AlignStatus::Converged,
            iterations: 1,
            residual: 1.0,
        })
    }
}

/// Every file below `dir`, at any depth.
fn files_under(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .flat_map(|entry| {
            let path = entry.path();
            if path.is_dir() {
                files_under(&path)
            } else {
                vec![path]
            }
        })
        .collect()
}

#[test]
fn cancel_during_alignment_stops_at_a_frame_boundary() {
    const CANCEL_ON: usize = 2;
    let workers = std::thread::available_parallelism().map_or(1, |n| n.get());
    // More frames than the cancelling call plus one in-flight registration
    // per other worker, so a cancel noticed only once alignment returns
    // would register frames past that bound.
    let frame_count = CANCEL_ON + workers + 8;
    let frames = mantis_64_frames(frame_count);

    for (policy, bound) in [
        ("anchor", CANCEL_ON + workers - 1),
        ("chain", CANCEL_ON + workers - 1),
    ] {
        let control = JobControl::new();
        let algorithm: &'static CancellingAlign = Box::leak(Box::new(CancellingAlign {
            control: Arc::clone(&control),
            cancel_on: CANCEL_ON,
            calls: AtomicUsize::new(0),
        }));
        let mut explicit = ParamValues::new();
        explicit.insert(
            "reference-policy".to_string(),
            ParamValue::Enum(policy.to_string()),
        );
        let mut request = base_request(
            &format!("cancel_mid_align_{policy}"),
            frames.clone(),
            ParamValues::new(),
        );
        request.align = Some(AlignRequest {
            algorithm,
            explicit,
            lax: false,
        });
        let cache = StageCache::open(&request.scratch_root).expect("stage cache must open");

        let outcome =
            focusforge_core::pipeline::run(&request, &NoopObserver, control, Some(&cache))
                .unwrap_or_else(|err| {
                    panic!("{policy}: a cancel must not take the error path: {err}")
                });

        assert!(
            matches!(
                outcome,
                FuseOutcome::Cancelled {
                    units_done: 0,
                    unit_total: 0
                }
            ),
            "{policy}: a cancel during alignment must end the run as cancelled"
        );
        let calls = algorithm.calls.load(Ordering::SeqCst);
        assert!(
            calls <= bound,
            "{policy}: {calls} registrations ran, but at most {bound} may once the cancel lands"
        );
        assert_eq!(
            files_under(&request.scratch_root),
            Vec::<PathBuf>::new(),
            "{policy}: a cancelled alignment must write no stage-cache entry and no resume ledger"
        );
    }
}

/// Converges every frame and counts its `align_frame` calls, sharing that
/// count with the test's own observer; the call numbered `pause_on`
/// requests a pause on `control` before it returns. Its schema is
/// `pyramidal-ecc`'s, so a request can choose the reference policy.
struct PausingAlign {
    control: Arc<JobControl>,
    pause_on: usize,
    calls: Arc<AtomicUsize>,
    /// Slept in every `align_frame`, so a watcher tick can land mid-stage.
    delay: Duration,
    /// An observer's tick count. When set, each `align_frame` returns only
    /// once a tick has landed during it, or the job stops running, or 10 s
    /// pass: a short stage on a loaded machine can otherwise end before the
    /// watcher thread is first scheduled.
    tick_count: Option<Arc<AtomicUsize>>,
}

impl AlignAlgorithm for PausingAlign {
    fn id(&self) -> &str {
        "pausing-align"
    }
    fn display_name(&self) -> &str {
        "Pausing Align"
    }
    fn params(&self) -> &[ParamDesc] {
        registry::find_align("pyramidal-ecc")
            .expect("pyramidal-ecc must be registered")
            .params()
    }
    fn align_frame(
        &self,
        _ctx: &AlignContext<'_>,
        _frame: usize,
        _cfg: &ParamValues,
    ) -> Result<AlignOutcome, AlgorithmError> {
        let entry = self.tick_count.as_ref().map(|t| t.load(Ordering::SeqCst));
        if self.calls.fetch_add(1, Ordering::SeqCst) + 1 == self.pause_on {
            self.control.pause();
        }
        std::thread::sleep(self.delay);
        if let Some((ticks, entry)) = self.tick_count.as_ref().zip(entry) {
            let deadline = Instant::now() + Duration::from_secs(10);
            while ticks.load(Ordering::SeqCst) == entry
                && self.control.state() == ControlState::Running
                && Instant::now() < deadline
            {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        Ok(AlignOutcome {
            transform: Transform::identity(),
            status: AlignStatus::Converged,
            iterations: 1,
            residual: 1.0,
        })
    }
}

/// Records how many times [`StageObserver::paused`] was entered, asserts it
/// lands mid-`JobStage::Align` with `calls` inside `bound`, samples `calls`
/// before and after a 500 ms sleep to prove nothing registered during the
/// hold, then clears the control so the run continues.
struct PauseHoldObserver {
    entries: AtomicUsize,
    calls: Arc<AtomicUsize>,
    bound: std::ops::RangeInclusive<usize>,
}

impl StageObserver for PauseHoldObserver {
    fn paused(&self, control: &JobControl) {
        self.entries.fetch_add(1, Ordering::SeqCst);
        assert_eq!(
            control.progress().stage,
            JobStage::Align,
            "paused must land while the align stage is still running"
        );
        let before = self.calls.load(Ordering::SeqCst);
        assert!(
            self.bound.contains(&before),
            "paused entered after {before} registrations, it must enter after {:?}",
            self.bound
        );
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(
            self.calls.load(Ordering::SeqCst),
            before,
            "no further align_frame call may start during the hold"
        );
        control.clear();
    }
}

/// The same [`StageObserver::paused`] contract, but cancelling instead of
/// resuming -- a cancel requested against a run that is already held.
/// Records `calls` as the hold begins.
struct CancelOnPause {
    calls: Arc<AtomicUsize>,
    at_hold: OnceLock<usize>,
}

impl StageObserver for CancelOnPause {
    fn paused(&self, control: &JobControl) {
        self.at_hold
            .set(self.calls.load(Ordering::SeqCst))
            .expect("paused must be entered once");
        control.cancel();
    }
}

#[test]
fn pause_during_alignment_stops_registering_frames() {
    const PAUSE_ON: usize = 2;
    let workers = std::thread::available_parallelism().map_or(1, |n| n.get());
    // Same shape as the cancel test's own sizing: enough frames that a
    // pause noticed only once alignment returns would register frames past
    // the bound below.
    let frame_count = PAUSE_ON + workers + 8;
    let frames = mantis_64_frames(frame_count);

    // The pausing call itself, plus at most one in-flight registration per
    // other worker, in either arm.
    for (policy, bound) in [
        ("anchor", PAUSE_ON + workers - 1),
        ("chain", PAUSE_ON + workers - 1),
    ] {
        let control = JobControl::new();
        let calls = Arc::new(AtomicUsize::new(0));
        let algorithm: &'static PausingAlign = Box::leak(Box::new(PausingAlign {
            control: Arc::clone(&control),
            pause_on: PAUSE_ON,
            calls: Arc::clone(&calls),
            delay: Duration::ZERO,
            tick_count: None,
        }));
        let mut explicit = ParamValues::new();
        explicit.insert(
            "reference-policy".to_string(),
            ParamValue::Enum(policy.to_string()),
        );
        let mut request = base_request(
            &format!("pause_mid_align_{policy}"),
            frames.clone(),
            ParamValues::new(),
        );
        request.align = Some(AlignRequest {
            algorithm,
            explicit,
            lax: false,
        });

        let observer = PauseHoldObserver {
            entries: AtomicUsize::new(0),
            calls: Arc::clone(&calls),
            bound: PAUSE_ON..=bound,
        };
        let outcome = focusforge_core::pipeline::run(&request, &observer, control, None)
            .unwrap_or_else(|err| {
                panic!("{policy}: a paused-then-resumed run must not error: {err}")
            });

        assert!(
            matches!(outcome, FuseOutcome::Completed(_)),
            "{policy}: the run must complete once the hold clears"
        );
        assert_eq!(
            observer.entries.load(Ordering::SeqCst),
            1,
            "{policy}: paused must be entered exactly once"
        );
    }
}

#[test]
fn cancel_during_alignment_stops_at_a_frame_boundary_from_a_held_pause() {
    const PAUSE_ON: usize = 2;
    let workers = std::thread::available_parallelism().map_or(1, |n| n.get());
    let frame_count = PAUSE_ON + workers + 8;
    let frames = mantis_64_frames(frame_count);

    for (policy, bound) in [
        ("anchor", PAUSE_ON + workers - 1),
        ("chain", PAUSE_ON + workers - 1),
    ] {
        let control = JobControl::new();
        let calls = Arc::new(AtomicUsize::new(0));
        let algorithm: &'static PausingAlign = Box::leak(Box::new(PausingAlign {
            control: Arc::clone(&control),
            pause_on: PAUSE_ON,
            calls: Arc::clone(&calls),
            delay: Duration::ZERO,
            tick_count: None,
        }));
        let mut explicit = ParamValues::new();
        explicit.insert(
            "reference-policy".to_string(),
            ParamValue::Enum(policy.to_string()),
        );
        let mut request = base_request(
            &format!("cancel_held_align_{policy}"),
            frames.clone(),
            ParamValues::new(),
        );
        request.align = Some(AlignRequest {
            algorithm,
            explicit,
            lax: false,
        });
        let cache = StageCache::open(&request.scratch_root).expect("stage cache must open");
        let observer = CancelOnPause {
            calls: Arc::clone(&calls),
            at_hold: OnceLock::new(),
        };

        let outcome = focusforge_core::pipeline::run(&request, &observer, control, Some(&cache))
            .unwrap_or_else(|err| {
                panic!("{policy}: a cancel from a held pause must not take the error path: {err}")
            });

        assert!(
            matches!(
                outcome,
                FuseOutcome::Cancelled {
                    units_done: 0,
                    unit_total: 0
                }
            ),
            "{policy}: a cancel requested while held must end the run as cancelled"
        );
        let calls_at_hold = *observer
            .at_hold
            .get()
            .unwrap_or_else(|| panic!("{policy}: the run must have been held"));
        assert_eq!(
            calls.load(Ordering::SeqCst),
            calls_at_hold,
            "{policy}: no align_frame call may start once the hold begins"
        );
        assert!(
            (PAUSE_ON..=bound).contains(&calls_at_hold),
            "{policy}: the hold began after {calls_at_hold} registrations, it must begin after \
             {PAUSE_ON}..={bound}"
        );
        assert_eq!(
            files_under(&request.scratch_root),
            Vec::<PathBuf>::new(),
            "{policy}: a cancelled alignment must write no stage-cache entry and no resume ledger"
        );
    }
}

#[derive(Default)]
struct ResumeOnPause {
    calls: AtomicUsize,
}

impl StageObserver for ResumeOnPause {
    fn paused(&self, control: &JobControl) {
        self.calls.fetch_add(1, Ordering::SeqCst);
        control.clear();
    }
}

#[test]
fn paused_observer_is_called_once_per_segment() {
    // A single frame read through the other file mantis-512 ships --
    // `reference.tif`, the crop's own reference composite -- rather than the
    // golden run's eight-frame set.
    let reference = common::mantis_512_dir().join("reference.tif");
    let mut request = base_request("paused_once", vec![reference], ParamValues::new());
    request.tile_size = Some(704); // one tile covers the whole 512x512 crop.

    let control = JobControl::new();
    // Requested before the first (and only) fuse unit runs, so the very
    // first segment reports `Paused` with nothing completed.
    control.pause();

    let observer = ResumeOnPause::default();
    let outcome = focusforge_core::pipeline::run(&request, &observer, control, None)
        .expect("a run that pauses once and clears must still complete");
    assert!(matches!(outcome, FuseOutcome::Completed(_)));
    assert_eq!(
        observer.calls.load(Ordering::SeqCst),
        1,
        "paused must be called exactly once for the one segment that paused"
    );
}

// ---------------------------------------------------------------------
// The align stage's own frame counter.
// ---------------------------------------------------------------------

#[derive(Default)]
struct AlignTickLog {
    ticks: Mutex<Vec<(usize, usize)>>,
}

impl StageObserver for AlignTickLog {
    fn tick(&self, progress: &JobProgress) {
        self.ticks
            .lock()
            .expect("no panic while logging")
            .push((progress.align_done, progress.align_total));
    }
}

#[test]
fn align_progress_counts_every_frame() {
    for count in [2, 5] {
        let align = AlignRequest {
            algorithm: registry::find_align("dummy-align").expect("dummy-align must be registered"),
            explicit: ParamValues::new(),
            lax: false,
        };
        let mut request = base_request(
            &format!("align_progress_{count}"),
            mantis_64_frames(count),
            ParamValues::new(),
        );
        request.align = Some(align);

        let control = JobControl::new();
        let observer = AlignTickLog::default();
        let outcome =
            focusforge_core::pipeline::run(&request, &observer, Arc::clone(&control), None)
                .unwrap_or_else(|err| panic!("a {count}-frame run must complete: {err}"));
        assert!(matches!(outcome, FuseOutcome::Completed(_)));

        // A fast aligner may finish before the watcher's first tick, so the
        // final tally is read from the control itself rather than from the
        // last tick -- `align_done`/`align_total` are never reset once the
        // align stage ends.
        let final_progress = control.progress();
        assert_eq!(final_progress.align_total, count);
        assert_eq!(final_progress.align_done, count);

        let ticks = observer.ticks.lock().expect("no panic while logging");
        let mut previous_done = 0;
        for &(done, total) in ticks.iter() {
            if total == 0 {
                continue; // a tick from before or after the align stage.
            }
            assert_eq!(total, count, "the total must not change mid-stage");
            assert!(done <= total, "done must never exceed total");
            assert!(done >= previous_done, "done must never decrease");
            previous_done = done;
        }
    }

    // No align stage at all: both counters stay at 0.
    let request = base_request(
        "align_progress_none",
        mantis_64_frames(2),
        ParamValues::new(),
    );
    let control = JobControl::new();
    let outcome =
        focusforge_core::pipeline::run(&request, &NoopObserver, Arc::clone(&control), None)
            .expect("a run with no align stage must complete");
    assert!(matches!(outcome, FuseOutcome::Completed(_)));
    let progress = control.progress();
    assert_eq!(progress.align_done, 0);
    assert_eq!(progress.align_total, 0);
}

/// Logs the stage and align tally of every tick, and the tally and tick
/// count at the moment a hold begins; holds for 500 ms, then resumes.
#[derive(Default)]
struct AlignPauseLog {
    ticks: Mutex<Vec<(JobStage, usize)>>,
    tick_count: Arc<AtomicUsize>,
    hold_entry: Mutex<Option<(usize, usize)>>,
}

impl StageObserver for AlignPauseLog {
    fn tick(&self, progress: &JobProgress) {
        self.ticks
            .lock()
            .expect("no panic while logging")
            .push((progress.stage, progress.align_done));
        self.tick_count.fetch_add(1, Ordering::SeqCst);
    }

    fn paused(&self, control: &JobControl) {
        let progress = control.progress();
        let ticks = self.ticks.lock().expect("no panic while logging").len();
        *self.hold_entry.lock().expect("no panic while logging") =
            Some((progress.align_done, ticks));
        std::thread::sleep(Duration::from_millis(500));
        control.clear();
    }
}

/// A chain-policy request over `count` mantis frames through a
/// [`PausingAlign`] that sleeps `delay` per frame, holds each frame until
/// `observer` has ticked during it, and pauses on call `pause_on`.
fn timed_align_request(
    label: &str,
    count: usize,
    control: &Arc<JobControl>,
    pause_on: usize,
    delay: Duration,
    observer: &AlignPauseLog,
) -> FuseRequest {
    let algorithm: &'static PausingAlign = Box::leak(Box::new(PausingAlign {
        control: Arc::clone(control),
        pause_on,
        calls: Arc::new(AtomicUsize::new(0)),
        delay,
        tick_count: Some(Arc::clone(&observer.tick_count)),
    }));
    let mut explicit = ParamValues::new();
    explicit.insert(
        "reference-policy".to_string(),
        ParamValue::Enum("chain".to_string()),
    );
    let mut request = base_request(label, mantis_64_frames(count), ParamValues::new());
    request.align = Some(AlignRequest {
        algorithm,
        explicit,
        lax: false,
    });
    request.poll = Duration::from_millis(1);
    request
}

#[test]
fn align_count_holds_through_a_pause_and_finishes() {
    let control = JobControl::new();
    let observer = AlignPauseLog::default();
    let workers = std::thread::available_parallelism().map_or(1, |n| n.get());
    let request = timed_align_request(
        "align_count_pause",
        2 + workers + 8,
        &control,
        2,
        Duration::from_millis(20),
        &observer,
    );
    let outcome = focusforge_core::pipeline::run(&request, &observer, Arc::clone(&control), None)
        .expect("a paused-then-resumed alignment must complete");
    assert!(matches!(outcome, FuseOutcome::Completed(_)));

    let (done_at_hold, ticks_before_hold) = observer
        .hold_entry
        .lock()
        .expect("no panic while logging")
        .expect("the hold must be entered");
    assert!(done_at_hold > 0, "frames were done when the hold began");
    let ticks = observer.ticks.lock().expect("no panic while logging");
    for &(stage, done) in &ticks[ticks_before_hold..] {
        if stage == JobStage::Align {
            assert!(
                done >= done_at_hold,
                "the align count fell from {done_at_hold} to {done} across the hold"
            );
        }
    }
    let finished = control.progress();
    assert_eq!(finished.align_done, finished.align_total);
}

/// Logs the announced Prepare stage, the Prepare-stage tally of every tick,
/// and the control's tally at the moment the align stage is announced.
struct PrepareTickLog {
    control: Arc<JobControl>,
    announced: Mutex<Option<(usize, usize)>>,
    prepare_ticks: Mutex<Vec<(usize, usize)>>,
    all_ticks: Mutex<Vec<(usize, usize)>>,
    at_align: Mutex<Option<(usize, usize)>>,
}

impl PrepareTickLog {
    fn new(control: &Arc<JobControl>) -> Self {
        PrepareTickLog {
            control: Arc::clone(control),
            announced: Mutex::default(),
            prepare_ticks: Mutex::default(),
            all_ticks: Mutex::default(),
            at_align: Mutex::default(),
        }
    }
}

impl StageObserver for PrepareTickLog {
    fn stage(&self, stage: RunStage) {
        if let RunStage::Prepare { frames, units, .. } = stage {
            *self.announced.lock().expect("no panic while logging") = Some((frames, units));
        }
        if matches!(stage, RunStage::Align { .. }) {
            let p = self.control.progress();
            *self.at_align.lock().expect("no panic while logging") =
                Some((p.prepare_done, p.prepare_total));
        }
    }

    fn tick(&self, progress: &JobProgress) {
        let tally = (progress.prepare_done, progress.prepare_total);
        self.all_ticks
            .lock()
            .expect("no panic while logging")
            .push(tally);
        if progress.stage == JobStage::Prepare {
            self.prepare_ticks
                .lock()
                .expect("no panic while logging")
                .push(tally);
        }
    }
}

fn prepare_request(label: &str, count: usize, equalize: Option<EqualizeSettings>) -> FuseRequest {
    let mut request = base_request(label, mantis_64_frames(count), ParamValues::new());
    request.align = Some(dummy_align_request());
    request.equalize = equalize;
    request.poll = Duration::from_millis(1);
    request
}

/// Runs `request` and checks the Prepare tally: every tick's total is the
/// announced unit count, `done` never exceeds it or decreases, and the stage
/// is complete when Align is announced. Returns the announced
/// `(frames, units)`.
fn run_and_check_prepare_tally(request: &FuseRequest) -> (usize, usize) {
    let control = JobControl::new();
    let observer = PrepareTickLog::new(&control);
    let outcome = focusforge_core::pipeline::run(request, &observer, Arc::clone(&control), None)
        .unwrap_or_else(|err| panic!("the run must complete: {err}"));
    assert!(matches!(outcome, FuseOutcome::Completed(_)));

    let (frames, units) = observer
        .announced
        .lock()
        .expect("no panic while logging")
        .expect("the Prepare stage is announced");
    assert_eq!(
        *observer.at_align.lock().expect("no panic while logging"),
        Some((units, units)),
        "Prepare is complete when Align is announced"
    );
    let ticks = observer
        .prepare_ticks
        .lock()
        .expect("no panic while logging");
    assert!(!ticks.is_empty(), "the Prepare stage ticks");
    let mut previous = 0;
    for &(done, total) in ticks.iter() {
        assert_eq!(
            total, units,
            "the total is the announced unit count on every tick"
        );
        assert!(done <= total, "done must never exceed total");
        assert!(done >= previous, "done must never decrease");
        previous = done;
    }
    (frames, units)
}

/// The stage announcements and ticks of a run, in the order they arrived.
#[derive(Default)]
struct EventLog {
    events: Mutex<Vec<RunEvent>>,
}

enum RunEvent {
    Stage(&'static str),
    Tick(JobProgress),
}

impl StageObserver for EventLog {
    fn stage(&self, stage: RunStage) {
        let label = match stage {
            RunStage::Fuse => "fuse",
            RunStage::Seal => "seal",
            _ => return,
        };
        self.events
            .lock()
            .expect("no panic while logging")
            .push(RunEvent::Stage(label));
    }

    fn tick(&self, progress: &JobProgress) {
        self.events
            .lock()
            .expect("no panic while logging")
            .push(RunEvent::Tick(*progress));
    }
}

#[test]
fn last_tick_of_each_stage_sees_its_final_progress() {
    let mut request = prepare_request("last_tick_final_progress", 4, None);
    request.cache = false;
    let log = EventLog::default();
    let outcome = focusforge_core::pipeline::run(&request, &log, JobControl::new(), None)
        .unwrap_or_else(|err| panic!("the run must complete: {err}"));
    assert!(matches!(outcome, FuseOutcome::Completed(_)));

    let events = log.events.lock().expect("no panic while logging");
    let last_tick_before = |label: &str| {
        let at = events
            .iter()
            .position(|event| matches!(event, RunEvent::Stage(name) if *name == label))
            .unwrap_or_else(|| panic!("{label} is announced"));
        events[..at]
            .iter()
            .rev()
            .find_map(|event| match event {
                RunEvent::Tick(progress) => Some(*progress),
                RunEvent::Stage(_) => None,
            })
            .unwrap_or_else(|| panic!("a tick precedes {label}"))
    };
    let align = last_tick_before("fuse");
    assert!(align.align_total > 0, "the align stage counts frames");
    assert_eq!(align.align_done, align.align_total, "last align tick");
    let fuse = last_tick_before("seal");
    assert!(fuse.unit_total > 0, "the fuse stage counts units");
    assert_eq!(fuse.units_done, fuse.unit_total, "last fuse tick");
}

#[test]
fn prepare_progress_counts_every_unit() {
    for count in [2, 5] {
        let request = prepare_request(
            &format!("prepare_progress_{count}"),
            count,
            eq_settings(1.25, 0.0),
        );
        let (frames, units) = run_and_check_prepare_tally(&request);
        assert_eq!(frames, count);
        assert_eq!(units, count, "a 64x64 frame is one strip");
    }
}

#[test]
fn prepare_progress_counts_the_strips_of_a_tall_frame() {
    // 1024 x 1024 x 3 samples exceed one strip (2^21 samples), so every frame
    // is read in two.
    let size = 1024u32;
    let dir = scratch("prepare_progress_strips_frames");
    let full = Rect::new(0, 0, size, size);
    let frames: Vec<PathBuf> = [1.0, 1.1]
        .iter()
        .enumerate()
        .map(|(i, factor)| {
            let path = dir.join(format!("{i:02}.tif"));
            let samples: Vec<u16> = (0..size * size * 3)
                .map(|n| {
                    let hash = (n / 3)
                        .wrapping_mul(2_654_435_761)
                        .wrapping_add(n % 3 * 977)
                        >> 16;
                    let texture = 12_000 + hash % 30_000;
                    (f64::from(texture) * factor).round() as u16
                })
                .collect();
            let mut writer = TiffWriter::create(
                &path,
                TiffSpec {
                    width: size,
                    height: size,
                    samples_per_pixel: 3,
                    description: None,
                },
            )
            .expect("writer must create the frame");
            writer.write_tile(full, &samples).expect("frame samples");
            writer.finish().expect("frame must finish");
            path
        })
        .collect();
    let stack = focusforge_core::io::TiffStack::open_files(&frames).expect("the frames open");
    let expected = focusforge_core::equalize::prepare_units(
        &stack,
        frames.len(),
        stack.dimensions(),
        stack.header(0).samples_per_pixel,
    )
    .expect("the unit count is known");

    let mut request = base_request("prepare_progress_strips", frames, ParamValues::new());
    request.align = Some(dummy_align_request());
    request.equalize = eq_settings(1.25, 0.0);
    request.poll = Duration::from_millis(1);
    let (announced_frames, units) = run_and_check_prepare_tally(&request);
    assert_eq!(announced_frames, 2);
    assert_eq!(units, 4, "two frames of two strips");
    assert_eq!(units, expected);
}

#[test]
fn prepare_progress_is_zero_without_equalization() {
    let request = prepare_request("prepare_progress_off", 3, None);
    let control = JobControl::new();
    let observer = PrepareTickLog::new(&control);
    let outcome = focusforge_core::pipeline::run(&request, &observer, Arc::clone(&control), None)
        .expect("a run without equalization must complete");
    assert!(matches!(outcome, FuseOutcome::Completed(_)));

    let all = observer.all_ticks.lock().expect("no panic while logging");
    assert!(all.iter().all(|&tally| tally == (0, 0)), "{all:?}");
    assert!(
        observer
            .prepare_ticks
            .lock()
            .expect("no panic while logging")
            .is_empty()
    );
    let progress = control.progress();
    assert_eq!((progress.prepare_done, progress.prepare_total), (0, 0));
    assert_eq!((progress.align_done, progress.align_total), (3, 3));
}

/// Frame 06 of the fixture solves with an 11% zoom against frame 03 that the
/// off-centre check rejects. The strict default refuses the run and names that
/// frame with the check's own wording; frames 03..=06 leave it the only failure.
#[test]
fn the_strict_default_refuses_a_frame_the_off_centre_check_rejects() {
    let mut explicit = ParamValues::new();
    explicit.insert(
        "reference-frame".to_string(),
        ParamValue::Enum("first".to_string()),
    );
    explicit.insert(
        "reference-policy".to_string(),
        ParamValue::Enum("anchor".to_string()),
    );
    let mut request = base_request(
        "strict_off_centre",
        mantis_frames(8)[3..=6].to_vec(),
        ParamValues::new(),
    );
    request.align = Some(AlignRequest {
        algorithm: registry::find_align("pyramidal-ecc").expect("pyramidal-ecc registered"),
        explicit,
        lax: false,
    });
    request.cache = false;

    let result = focusforge_core::pipeline::run(&request, &NoopObserver, JobControl::new(), None);
    let Err(PipelineError::Align(detail)) = result else {
        panic!("the strict default must refuse the rejected frame");
    };
    assert!(detail.contains("06.tif"), "{detail}");
    assert!(
        detail.contains("the alignment does not hold away from the centre of the frame"),
        "{detail}"
    );
    assert!(
        !detail.contains("frames total"),
        "only one frame fails: {detail}"
    );
}

#[test]
fn a_held_run_seals_to_the_same_project() {
    let frames = mantis_frames(3);
    let align = AlignRequest {
        algorithm: registry::find_align("dummy-align").expect("dummy-align must be registered"),
        explicit: ParamValues::new(),
        lax: false,
    };

    let hold_dir = scratch("held_run_hold");
    let mut held_request = base_request("held_run", frames.clone(), ParamValues::new());
    held_request.align = Some(align);
    held_request.crop = true;
    held_request.output = FuseOutput::Hold(hold_dir.clone());
    let staging = held_request
        .scratch_root
        .join("projects")
        .join(&held_request.staging_key);
    let outcome =
        focusforge_core::pipeline::run(&held_request, &NoopObserver, JobControl::new(), None)
            .expect("a held run must complete");
    let FuseOutcome::Completed(report) = outcome else {
        panic!("expected a completed run");
    };
    assert!(report.tiles > 1, "the run must span more than one tile");
    let FuseProduct::Held(held) = report.product else {
        panic!("a hold request must report a held checkpoint");
    };
    assert_eq!(held.composite, hold_dir.join("composite.tif"));
    assert_eq!(held.zmap, hold_dir.join("zmap.tif"));
    assert!(held.composite.is_file() && held.zmap.is_file());
    assert!(
        !staging.exists(),
        "the run's staging directory is cleaned up"
    );

    let target = scratch("held_run_saved").join("held.ffp");
    seal_chain_alone(&target, &held);

    let mut direct_request = base_request("direct_run", frames, ParamValues::new());
    direct_request.align = Some(AlignRequest {
        algorithm: registry::find_align("dummy-align").expect("dummy-align must be registered"),
        explicit: ParamValues::new(),
        lax: false,
    });
    direct_request.crop = true;
    let outcome =
        focusforge_core::pipeline::run(&direct_request, &NoopObserver, JobControl::new(), None)
            .expect("a direct run must complete");
    let FuseOutcome::Completed(report) = outcome else {
        panic!("expected a completed run");
    };
    let FuseProduct::Sealed(sealed) = report.product else {
        panic!("a seal request must report a sealed project");
    };

    let from_held = Project::open(&target).unwrap().manifest().clone();
    let direct = Project::open(&sealed.path).unwrap().manifest().clone();
    assert_eq!(
        from_held.registration.transforms.len(),
        3,
        "one transform per frame"
    );
    assert_eq!(
        from_held.registration.crop, direct.registration.crop,
        "the same crop either way"
    );
    assert!(
        from_held.registration.crop.is_some(),
        "the aligned frames must crop"
    );
    assert_eq!(from_held.algorithm, direct.algorithm);
    assert_eq!(from_held.params, direct.params);
    assert_eq!(from_held.sources, direct.sources);
    assert_eq!(from_held.zmap.blob, direct.zmap.blob);
}

// ---------------------------------------------------------------------
// `Registration`: every frame's transform and the applied crop survive
// seal, hold and reseal, bit-for-bit.
// ---------------------------------------------------------------------

fn dummy_align_request() -> AlignRequest {
    AlignRequest {
        algorithm: registry::find_align("dummy-align").expect("dummy-align must be registered"),
        explicit: ParamValues::new(),
        lax: false,
    }
}

/// Per-entry `f64::to_bits()` equality -- the bit-exact comparison the
/// manifest's own encoding is meant to preserve.
fn assert_transforms_bit_eq(actual: &[Transform], expected: &[Transform], what: &str) {
    assert_eq!(actual.len(), expected.len(), "{what}: transform count");
    for (i, (a, e)) in actual.iter().zip(expected.iter()).enumerate() {
        for row in 0..3 {
            for col in 0..3 {
                assert_eq!(
                    a.m[row][col].to_bits(),
                    e.m[row][col].to_bits(),
                    "{what}: frame {i} transform[{row}][{col}] bit pattern differs"
                );
            }
        }
    }
}

#[test]
fn registration_persists_through_seal_and_hold() {
    let mut sealed_request =
        base_request("registration_seal", mantis_frames(3), ParamValues::new());
    sealed_request.align = Some(dummy_align_request());
    sealed_request.crop = true;
    let outcome =
        focusforge_core::pipeline::run(&sealed_request, &NoopObserver, JobControl::new(), None)
            .expect("an aligned, cropped run must complete");
    let FuseOutcome::Completed(report) = outcome else {
        panic!("expected a completed run");
    };
    let expected_transforms: Vec<Transform> = report
        .align
        .as_ref()
        .expect("an aligned run reports its alignment")
        .alignment
        .frames
        .iter()
        .map(|f| f.transform)
        .collect();
    let expected_crop = report.crop.expect("a cropped run must report a crop");
    let FuseProduct::Sealed(sealed) = report.product else {
        panic!("expected a sealed project");
    };
    let manifest = Project::open(&sealed.path)
        .expect("reopen sealed project")
        .manifest()
        .clone();
    assert_transforms_bit_eq(
        &manifest.registration.transforms,
        &expected_transforms,
        "sealed manifest",
    );
    assert_eq!(manifest.registration.crop, Some(expected_crop));
    assert_eq!(
        (manifest.composite.width, manifest.composite.height),
        (expected_crop.width, expected_crop.height),
        "the composite must be declared at the crop's own size"
    );

    // A held checkpoint, sealed later, carries the same shape of values.
    let hold_dir = scratch("registration_hold");
    let mut held_request = base_request(
        "registration_hold_run",
        mantis_frames(3),
        ParamValues::new(),
    );
    held_request.align = Some(dummy_align_request());
    held_request.crop = true;
    held_request.output = FuseOutput::Hold(hold_dir.clone());
    let outcome =
        focusforge_core::pipeline::run(&held_request, &NoopObserver, JobControl::new(), None)
            .expect("a held run must complete");
    let FuseOutcome::Completed(held_report) = outcome else {
        panic!("expected a completed run");
    };
    let held_expected_transforms: Vec<Transform> = held_report
        .align
        .as_ref()
        .expect("an aligned run reports its alignment")
        .alignment
        .frames
        .iter()
        .map(|f| f.transform)
        .collect();
    let held_expected_crop = held_report.crop.expect("a cropped run must report a crop");
    let FuseProduct::Held(held) = held_report.product else {
        panic!("expected a held checkpoint");
    };
    assert_transforms_bit_eq(
        &held.registration.transforms,
        &held_expected_transforms,
        "held checkpoint",
    );
    assert_eq!(held.registration.crop, Some(held_expected_crop));

    let target = scratch("registration_hold_saved").join("held.ffp");
    seal_chain_alone(&target, &held);
    let sealed_from_held = Project::open(&target).expect("reopen").manifest().clone();
    assert_transforms_bit_eq(
        &sealed_from_held.registration.transforms,
        &held_expected_transforms,
        "manifest sealed from a held checkpoint",
    );
    assert_eq!(sealed_from_held.registration.crop, Some(held_expected_crop));
}

#[test]
fn no_align_registration_is_identity_transforms_and_the_kernel_inset_crop() {
    let mut request = base_request(
        "registration_no_align",
        mantis_frames(3),
        ParamValues::new(),
    );
    request.crop = true;
    let outcome = focusforge_core::pipeline::run(&request, &NoopObserver, JobControl::new(), None)
        .expect("a no-align cropped run must complete");
    let FuseOutcome::Completed(report) = outcome else {
        panic!("expected a completed run");
    };
    let crop = report
        .crop
        .expect("the kernel-inset crop must still apply at identity, not None");
    let FuseProduct::Sealed(sealed) = report.product else {
        panic!("expected a sealed project");
    };
    let manifest = Project::open(&sealed.path)
        .expect("reopen sealed project")
        .manifest()
        .clone();
    assert_eq!(manifest.registration.crop, Some(crop));
    assert_eq!(manifest.registration.transforms.len(), 3);
    assert!(
        manifest
            .registration
            .transforms
            .iter()
            .all(|t| *t == Transform::identity()),
        "a --no-align run must record identity for every frame"
    );
}

/// Registers every frame it is asked about a full frame width to the right,
/// so no pixel of the shifted frame overlaps the reference.
struct ShiftPastTheFrame;

impl AlignAlgorithm for ShiftPastTheFrame {
    fn id(&self) -> &str {
        "shift-past-the-frame"
    }
    fn display_name(&self) -> &str {
        "Shift Past The Frame"
    }
    fn params(&self) -> &[ParamDesc] {
        registry::find_align("pyramidal-ecc")
            .expect("pyramidal-ecc must be registered")
            .params()
    }
    fn align_frame(
        &self,
        ctx: &AlignContext<'_>,
        _frame: usize,
        _cfg: &ParamValues,
    ) -> Result<AlignOutcome, AlgorithmError> {
        let width = f64::from(ctx.stack().width);
        Ok(AlignOutcome {
            transform: Transform::similarity(1.0, 0.0, width + 8.0, 0.0),
            status: AlignStatus::Converged,
            iterations: 1,
            residual: 1.0,
        })
    }
}

#[test]
fn an_empty_overlap_with_crop_names_the_remedy() {
    static SHIFT: ShiftPastTheFrame = ShiftPastTheFrame;
    let align = || AlignRequest {
        algorithm: &SHIFT,
        explicit: ParamValues::new(),
        lax: false,
    };

    let mut request = base_request("empty_overlap_crop", mantis_frames(2), ParamValues::new());
    request.align = Some(align());
    request.crop = true;
    let Err(PipelineError::Align(message)) =
        focusforge_core::pipeline::run(&request, &NoopObserver, JobControl::new(), None)
    else {
        panic!("an empty overlap with auto-crop on must fail with PipelineError::Align");
    };
    assert!(
        message.contains("turn off auto-crop"),
        "the error must name the remedy: {message}"
    );

    let mut request = base_request(
        "empty_overlap_no_crop",
        mantis_frames(2),
        ParamValues::new(),
    );
    request.align = Some(align());
    request.crop = false;
    let outcome = focusforge_core::pipeline::run(&request, &NoopObserver, JobControl::new(), None)
        .expect("the same run without auto-crop completes");
    let FuseOutcome::Completed(report) = outcome else {
        panic!("expected a completed run");
    };
    assert_eq!(
        (report.output_width, report.output_height),
        (report.width, report.height),
        "without auto-crop the output keeps the full frame extent"
    );
}

/// The pipeline divides its capped host budget into alignment workers: a
/// larger cap runs more workers, the alignment and the composite bytes do
/// not depend on the cap, and the reported accounted bytes follow the worker count.
#[test]
fn the_host_cap_sets_the_alignment_workers_but_not_the_alignment() {
    use focusforge_core::align::{bytes_per_registration, bytes_shared_reference};
    use focusforge_core::params::StackContext;
    use focusforge_core::tile::plan::DEFAULT_TILE_SIZE;

    let available = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    let stack = StackContext::new(4, 64, 64, 3);
    let shared = bytes_shared_reference(stack);
    let per_registration = bytes_per_registration(stack, DEFAULT_TILE_SIZE);

    let run_with_cap = |label: &str, cap: u64| {
        let mut explicit = ParamValues::new();
        explicit.insert("max-iterations".to_string(), ParamValue::Int(20));
        explicit.insert(
            "reference-policy".to_string(),
            ParamValue::Enum("anchor".to_string()),
        );
        let mut request = base_request(label, mantis_64_frames(4), ParamValues::new());
        request.align = Some(AlignRequest {
            algorithm: registry::find_align("pyramidal-ecc").expect("pyramidal-ecc registered"),
            explicit,
            lax: true,
        });
        // The host depth map aligns first, so alignment gets the whole cap. An
        // overlapped fuse would take its tiles in flight out of it, and how
        // many it holds depends on the core count.
        request.algorithm = registry::find_stack("depth-map").expect("depth-map registered");
        request.cache = false;
        request.output = FuseOutput::Hold(scratch(&format!("{label}_hold")));
        request.max_host_memory = Some(cap);
        match focusforge_core::pipeline::run(&request, &NoopObserver, JobControl::new(), None)
            .expect("the capped run completes")
        {
            FuseOutcome::Completed(report) => report,
            _ => panic!("the run must complete"),
        }
    };

    let one = run_with_cap("cap_one_worker", 1);
    let two = run_with_cap("cap_two_workers", shared + 2 * per_registration);
    assert_eq!(one.align_workers, Some(1));
    // The cap binds only where the host budget reaches it. A host with less
    // free memory keeps its own smaller budget, which holds one worker.
    let expected = if two.budget_provenance == Provenance::Explicit {
        available.min(2)
    } else {
        1
    };
    assert_eq!(
        two.align_workers,
        Some(expected),
        "{:?}",
        two.budget_provenance
    );
    for report in [&one, &two] {
        let workers = report.align_workers.unwrap() as u64;
        assert_eq!(
            report.align_accounted_bytes,
            Some(shared + workers * per_registration)
        );
    }
    let frames = |report: &focusforge_core::pipeline::FuseReport| {
        format!(
            "{:?}",
            report.align.as_ref().expect("aligned").alignment.frames
        )
    };
    assert_eq!(frames(&one), frames(&two));
    let composite = |report: &focusforge_core::pipeline::FuseReport| match &report.product {
        FuseProduct::Held(held) => std::fs::read(&held.composite).expect("composite is readable"),
        FuseProduct::Sealed(_) => panic!("the run holds its checkpoint"),
    };
    assert_eq!(composite(&one), composite(&two));
}

// ---------------------------------------------------------------------
// A backend's own tile-size ceiling lowers the planned tile size.
// ---------------------------------------------------------------------

/// A host-fusion [`TileBackend`] that accepts read rects up to `cap` pixels
/// on a side. With a `shortfall` it reports that message for every tile it is
/// asked about and fails any fuse call, so a run that reaches it is a bug;
/// `asked` records the rects it was asked about.
struct CappedBackend {
    cap: u32,
    shortfall: Option<String>,
    asked: Mutex<Vec<(u32, u32)>>,
    /// The settings of every shortfall query, in call order.
    budget_params: Mutex<Vec<FuseMethod>>,
    /// The settings of every fuse call, in call order.
    fuse_params: Mutex<Vec<FuseMethod>>,
    /// Reports the device as lost, so every tile finishes on the host.
    lost: bool,
}

impl TileBackend for CappedBackend {
    fn info(&self) -> BackendInfo {
        BackendInfo {
            name: "capped-stub".into(),
            backend: "capped-stub".into(),
            driver: "capped-stub".into(),
            driver_info: "capped-stub".into(),
        }
    }

    fn max_tile_size(&self, _samples_per_pixel: u32) -> u32 {
        self.cap
    }

    fn device_lost(&self) -> bool {
        self.lost
    }

    fn tile_budget_shortfall(
        &self,
        width: u32,
        height: u32,
        _samples_per_pixel: u32,
        method: FuseMethod,
        _transforms: &[Transform],
        _sample_format: SampleFormat,
    ) -> Option<String> {
        self.asked.lock().unwrap().push((width, height));
        self.budget_params.lock().unwrap().push(method);
        self.shortfall.clone()
    }

    fn warp_tile(
        &self,
        _reader: &dyn TileReader,
        _frame_index: usize,
        _frame: (u32, u32),
        _samples_per_pixel: u32,
        _dst: Rect,
        _transform: &Transform,
    ) -> Result<WarpedTile, AlignError> {
        unimplemented!("the pipeline fuses through warp_fuse_tile")
    }

    fn warp_fuse_tile(
        &self,
        reader: &dyn TileReader,
        _frame: (u32, u32),
        transforms: &TransformSlots,
        rect: Rect,
        _cone: Rect,
        samples_per_pixel: u32,
        method: FuseMethod,
    ) -> Result<TileOutput, AlgorithmError> {
        self.fuse_params.lock().unwrap().push(method);
        let FuseMethod::Laplacian { levels, .. } = method else {
            panic!("the stub fuses Laplacian tiles only");
        };
        assert!(
            self.shortfall.is_none(),
            "a backend that reports a shortfall must never fuse"
        );
        assert!(
            rect.width <= self.cap && rect.height <= self.cap,
            "a read rect of {}x{} exceeds the backend's cap of {}",
            rect.width,
            rect.height,
            self.cap
        );
        let mut tiles = Vec::with_capacity(transforms.len());
        for i in 0..transforms.len() {
            assert_eq!(
                transforms.wait(i)?,
                Transform::identity(),
                "no alignment runs here"
            );
            let mut samples = vec![0u16; (rect.width * rect.height * samples_per_pixel) as usize];
            reader.read(ReadReq::plain(i, rect), ReadBuf::U16(&mut samples))?;
            tiles.push(Tile {
                rect,
                samples_per_pixel,
                samples,
            });
        }
        let ctx = TileCtx::new(rect, &tiles);
        let mut cfg = ParamValues::new();
        cfg.insert("levels".to_string(), ParamValue::Int(i64::from(levels)));
        Laplacian.fuse(&ctx, &cfg)
    }
}

fn leaked_backend(cap: u32, shortfall: Option<&str>) -> &'static CappedBackend {
    Box::leak(Box::new(CappedBackend {
        cap,
        shortfall: shortfall.map(str::to_string),
        asked: Mutex::new(Vec::new()),
        budget_params: Mutex::new(Vec::new()),
        fuse_params: Mutex::new(Vec::new()),
        lost: false,
    }))
}

/// A host-fusion backend that takes a device claim of `5 GiB` per run and
/// notes how many claims are live while it fuses.
struct ClaimingBackend {
    inner: CappedBackend,
    live: Arc<AtomicUsize>,
    seen_while_fusing: AtomicUsize,
    asked_in_flight: Mutex<Vec<usize>>,
}

struct ClaimGuard(Arc<AtomicUsize>);

impl Drop for ClaimGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl TileBackend for ClaimingBackend {
    fn info(&self) -> BackendInfo {
        self.inner.info()
    }

    fn claim_device_budget(
        &self,
        _width: u32,
        _height: u32,
        _samples_per_pixel: u32,
        _method: FuseMethod,
        _transforms: &[Transform],
        _sample_format: SampleFormat,
        tiles_in_flight: usize,
    ) -> Option<focusforge_core::gpu::DeviceClaim> {
        self.asked_in_flight.lock().unwrap().push(tiles_in_flight);
        self.live.fetch_add(1, Ordering::SeqCst);
        Some(focusforge_core::gpu::DeviceClaim::new(
            5 << 30,
            Provenance::Host,
            Box::new(ClaimGuard(self.live.clone())),
        ))
    }

    fn warp_tile(
        &self,
        reader: &dyn TileReader,
        frame_index: usize,
        frame: (u32, u32),
        samples_per_pixel: u32,
        dst: Rect,
        transform: &Transform,
    ) -> Result<WarpedTile, AlignError> {
        self.inner.warp_tile(
            reader,
            frame_index,
            frame,
            samples_per_pixel,
            dst,
            transform,
        )
    }

    fn warp_fuse_tile(
        &self,
        reader: &dyn TileReader,
        frame: (u32, u32),
        transforms: &TransformSlots,
        rect: Rect,
        _cone: Rect,
        samples_per_pixel: u32,
        method: FuseMethod,
    ) -> Result<TileOutput, AlgorithmError> {
        self.seen_while_fusing
            .fetch_max(self.live.load(Ordering::SeqCst), Ordering::SeqCst);
        self.inner.warp_fuse_tile(
            reader,
            frame,
            transforms,
            rect,
            rect,
            samples_per_pixel,
            method,
        )
    }
}

#[test]
fn a_run_holds_the_backends_device_claim_while_it_fuses_and_reports_its_budget() {
    let backend: &'static ClaimingBackend = Box::leak(Box::new(ClaimingBackend {
        inner: CappedBackend {
            cap: u32::MAX,
            shortfall: None,
            asked: Mutex::new(Vec::new()),
            budget_params: Mutex::new(Vec::new()),
            fuse_params: Mutex::new(Vec::new()),
            lost: false,
        },
        live: Arc::new(AtomicUsize::new(0)),
        seen_while_fusing: AtomicUsize::new(0),
        asked_in_flight: Mutex::new(Vec::new()),
    }));
    let run = held_run("device_claim", 256, 2, Some(backend)).expect("the run completes");
    assert!(run.report.device_tiles > 0, "the backend fused");
    assert_eq!(run.report.device_budget, Some((5 << 30, Provenance::Host)));
    assert_eq!(
        *backend.asked_in_flight.lock().unwrap(),
        [run.report.in_flight_limit]
    );
    assert_eq!(backend.seen_while_fusing.load(Ordering::SeqCst), 1);
    assert_eq!(backend.live.load(Ordering::SeqCst), 0, "the claim dropped");
}

fn capped_backend(cap: u32) -> &'static dyn TileBackend {
    leaked_backend(cap, None)
}

/// Collects every notice a run raises.
#[derive(Default)]
struct NoticeObserver {
    notices: Mutex<Vec<String>>,
}

impl StageObserver for NoticeObserver {
    fn notice(&self, message: &str) {
        self.notices.lock().unwrap().push(message.to_string());
    }
}

/// Collects the frame index each frame notice names.
#[derive(Default)]
struct FrameNoticeObserver {
    notices: Mutex<Vec<(usize, String)>>,
}

impl StageObserver for FrameNoticeObserver {
    fn frame_notice(&self, frame: usize, message: &str) {
        self.notices
            .lock()
            .unwrap()
            .push((frame, message.to_string()));
    }
}

/// A held run's report with the bytes of the composite and Z-Map it wrote.
struct HeldRun {
    report: Box<FuseReport>,
    composite: Vec<u8>,
    zmap: Vec<u8>,
}

/// Runs a held fuse over three frames.
fn held_run(
    label: &str,
    tile_size: u32,
    levels: i64,
    backend: Option<&'static dyn TileBackend>,
) -> Result<HeldRun, PipelineError> {
    held_run_observed(label, tile_size, levels, backend, &NoopObserver)
}

fn held_run_observed(
    label: &str,
    tile_size: u32,
    levels: i64,
    backend: Option<&'static dyn TileBackend>,
    observer: &dyn StageObserver,
) -> Result<HeldRun, PipelineError> {
    let mut explicit = ParamValues::new();
    explicit.insert("levels".to_string(), ParamValue::Int(levels));
    let mut request = base_request(label, mantis_frames(3), explicit);
    request.output = FuseOutput::Hold(scratch(&format!("{label}_hold")));
    request.tile_size = Some(tile_size);
    request.backend = backend;
    let FuseOutcome::Completed(report) =
        focusforge_core::pipeline::run(&request, observer, JobControl::new(), None)?
    else {
        panic!("expected a completed run");
    };
    Ok(held_run_of(report))
}

fn held_run_of(report: Box<FuseReport>) -> HeldRun {
    let FuseProduct::Held(held) = &report.product else {
        panic!("a hold request must report a held checkpoint");
    };
    let composite = std::fs::read(&held.composite).expect("composite must be readable");
    let zmap = std::fs::read(&held.zmap).expect("z-map must be readable");
    HeldRun {
        report,
        composite,
        zmap,
    }
}

/// Cancels the run on the first progress snapshot that shows a fuse unit done.
struct CancelAfterFirstUnit(Arc<JobControl>);
impl StageObserver for CancelAfterFirstUnit {
    fn tick(&self, progress: &JobProgress) {
        if progress.stage == JobStage::Fuse && progress.units_done > 0 {
            self.0.cancel();
        }
    }
}

#[test]
fn a_run_records_the_range_projection_revision_only_with_it_on() {
    for (label, on, expected) in [
        ("rp_record_on", true, Some(2)),
        ("rp_record_off", false, None),
    ] {
        let mut explicit = ParamValues::new();
        explicit.insert("levels".to_string(), ParamValue::Int(3));
        explicit.insert("range-projection".to_string(), ParamValue::Bool(on));
        let mut request = base_request(label, mantis_frames(3), explicit);
        request.output = FuseOutput::Hold(scratch(&format!("{label}_hold")));
        request.tile_size = Some(256);
        // One tile in flight, so the cancel lands before the last unit and the
        // resume record stays.
        request.max_host_memory = Some(1);
        request.poll = Duration::from_millis(1);
        let control = JobControl::new();
        let outcome = focusforge_core::pipeline::run(
            &request,
            &CancelAfterFirstUnit(Arc::clone(&control)),
            control,
            None,
        )
        .unwrap_or_else(|err| panic!("{label}: {err}"));
        assert!(
            matches!(outcome, FuseOutcome::Cancelled { .. }),
            "{label}: cancelled"
        );
        let job = files_under(&request.scratch_root.join("resume"))
            .into_iter()
            .find(|path| path.file_name().is_some_and(|name| name == "job.json"))
            .unwrap_or_else(|| panic!("{label}: a resume record"));
        let record: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(job).unwrap()).unwrap();
        assert_eq!(
            record
                .get("range_projection_revision")
                .and_then(|v| v.as_u64()),
            expected,
            "{label}"
        );
    }
}

#[test]
fn cancel_mid_fusion_then_resume_matches_an_uninterrupted_run() {
    for method in ["laplacian", "weighted-average", "depth-map"] {
        let request = |label: &str| {
            let label = format!("{label}_{method}");
            // Five levels need a 448 px tile; three fit the 256 px tile that plans several.
            let mut explicit = ParamValues::new();
            if method == "laplacian" {
                explicit.insert("levels".to_string(), ParamValue::Int(3));
            }
            let mut request = base_request(&label, mantis_frames(3), explicit);
            request.algorithm = registry::find_stack(method).expect("method must be registered");
            request.output = FuseOutput::Hold(scratch(&format!("{label}_hold")));
            request.tile_size = Some(256);
            // One tile in flight, so units finish one at a time and the cancel lands before the last.
            request.max_host_memory = Some(1);
            request.poll = Duration::from_millis(1);
            request
        };
        let whole = request("uninterrupted");
        let FuseOutcome::Completed(report) =
            focusforge_core::pipeline::run(&whole, &NoopObserver, JobControl::new(), None)
                .unwrap_or_else(|err| panic!("{method}: the uninterrupted run failed: {err}"))
        else {
            panic!("{method}: the uninterrupted run must complete");
        };
        let whole = held_run_of(report);
        assert!(
            whole.report.tiles > 2,
            "{method}: {} tiles",
            whole.report.tiles
        );

        let mut interrupted = request("interrupted");
        let control = JobControl::new();
        let outcome = focusforge_core::pipeline::run(
            &interrupted,
            &CancelAfterFirstUnit(Arc::clone(&control)),
            control,
            None,
        )
        .unwrap_or_else(|err| panic!("{method}: a cancel must not take the error path: {err}"));
        let FuseOutcome::Cancelled {
            units_done,
            unit_total,
        } = outcome
        else {
            panic!("{method}: the cancelled run must end as cancelled");
        };
        assert!(
            0 < units_done && units_done < unit_total,
            "{method}: {units_done} of {unit_total} units done at the cancel"
        );

        interrupted.resume = true;
        let FuseOutcome::Completed(report) =
            focusforge_core::pipeline::run(&interrupted, &NoopObserver, JobControl::new(), None)
                .unwrap_or_else(|err| panic!("{method}: the resumed run failed: {err}"))
        else {
            panic!("{method}: the resumed run must complete");
        };
        let resumed = held_run_of(report);
        assert!(
            resumed.composite == whole.composite,
            "{method}: the resumed composite must equal the uninterrupted one"
        );
        assert!(
            resumed.zmap == whole.zmap,
            "{method}: the resumed Z-Map must equal the uninterrupted one"
        );
    }
}

/// A restart that states no tile size continues on the size the interrupted
/// run recorded, even when it would derive another; a recorded size it cannot
/// plan is still reported as a `tile_size` mismatch.
#[test]
fn resume_keeps_the_recorded_tile_size_when_the_derived_one_differs() {
    let mut explicit = ParamValues::new();
    explicit.insert("levels".to_string(), ParamValue::Int(3));
    let minimum = registry::find_stack("laplacian")
        .expect("laplacian must be registered")
        .tile_support(&explicit)
        .min_tile_size();
    assert!(
        minimum < 256,
        "the 256 px record must exceed the cap {minimum}"
    );
    let request = |label: &str, tile_size: Option<u32>| {
        let mut request = base_request(label, mantis_frames(3), explicit.clone());
        request.output = FuseOutput::Hold(scratch(&format!("{label}_hold")));
        request.tile_size = tile_size;
        // One tile in flight, so units finish one at a time and the cancel lands before the last.
        request.max_host_memory = Some(1);
        request.poll = Duration::from_millis(1);
        request
    };
    let complete = |request: &FuseRequest| {
        let FuseOutcome::Completed(report) =
            focusforge_core::pipeline::run(request, &NoopObserver, JobControl::new(), None)
                .expect("the run must succeed")
        else {
            panic!("the run must complete");
        };
        held_run_of(report)
    };

    let whole = complete(&request("recorded_whole", Some(256)));
    let derived = complete(&request("recorded_derived", None));
    assert_ne!(
        derived.report.tile_size, 256,
        "the restart would derive another size"
    );

    let mut interrupted = request("recorded_cut", Some(256));
    let control = JobControl::new();
    let outcome = focusforge_core::pipeline::run(
        &interrupted,
        &CancelAfterFirstUnit(Arc::clone(&control)),
        control,
        None,
    )
    .expect("a cancel must not take the error path");
    let FuseOutcome::Cancelled {
        units_done,
        unit_total,
    } = outcome
    else {
        panic!("the run must end as cancelled");
    };
    assert!(
        0 < units_done && units_done < unit_total,
        "{units_done} of {unit_total}"
    );

    interrupted.tile_size = None;
    interrupted.resume = true;
    interrupted.backend = Some(capped_backend(minimum));
    let Err(err) =
        focusforge_core::pipeline::run(&interrupted, &NoopObserver, JobControl::new(), None)
    else {
        panic!("a record above the backend cap must not resume");
    };
    assert!(
        err.to_string().contains("tile_size"),
        "unexpected error: {err}"
    );

    interrupted.backend = None;
    let resumed = complete(&interrupted);
    assert_eq!(resumed.report.tile_size, 256);
    assert!(resumed.report.resumed_units > 0, "no unit was resumed");
    assert!(resumed.composite == whole.composite, "composites differ");
    assert!(resumed.zmap == whole.zmap, "Z-Maps differ");
}

#[test]
fn stated_tile_size_above_the_device_cap_is_reported() {
    let notice = "tile size 448 px is larger than the 256 px the GPU accepts at this frame; \
                  using 256 px";
    let run = |label: &str, tile_size: u32, backend: &'static dyn TileBackend| {
        let observer = NoticeObserver::default();
        let run = held_run_observed(label, tile_size, 3, Some(backend), &observer)
            .expect("a capped run completes");
        let notices = observer.notices.into_inner().unwrap();
        (run.report.tile_size, run.report.tile_size_source, notices)
    };

    assert_eq!(
        run("notice_448", 448, capped_backend(256)),
        (256, TileSizeSource::DeviceCap, vec![notice.to_string()])
    );
    assert_eq!(
        run("notice_256", 256, capped_backend(256)),
        (256, TileSizeSource::Stated, vec![])
    );

    // A 64 px frame clamps the read rect below the cap: nothing is lowered.
    let mut explicit = ParamValues::new();
    explicit.insert("levels".to_string(), ParamValue::Int(3));
    let mut request = base_request("notice_clamped", mantis_64_frames(3), explicit);
    request.output = FuseOutput::Hold(scratch("notice_clamped_hold"));
    request.backend = Some(capped_backend(256));
    let observer = NoticeObserver::default();
    let FuseOutcome::Completed(report) =
        focusforge_core::pipeline::run(&request, &observer, JobControl::new(), None)
            .expect("a frame-clamped run completes")
    else {
        panic!("expected a completed run");
    };
    assert_eq!(report.tile_size_source, TileSizeSource::Stated);
    assert!(observer.notices.into_inner().unwrap().is_empty());

    // A recorded size above the cap is reported, not dropped without a word.
    let mut explicit = ParamValues::new();
    explicit.insert("levels".to_string(), ParamValue::Int(3));
    let mut request = base_request("notice_resumed", mantis_frames(3), explicit);
    request.output = FuseOutput::Hold(scratch("notice_resumed_hold"));
    request.max_host_memory = Some(1);
    request.poll = Duration::from_millis(1);
    let control = JobControl::new();
    let outcome = focusforge_core::pipeline::run(
        &request,
        &CancelAfterFirstUnit(Arc::clone(&control)),
        control,
        None,
    )
    .expect("a cancel is not an error");
    assert!(matches!(outcome, FuseOutcome::Cancelled { .. }));
    request.tile_size = None;
    request.resume = true;
    request.backend = Some(capped_backend(256));
    let observer = NoticeObserver::default();
    let outcome = focusforge_core::pipeline::run(&request, &observer, JobControl::new(), None);
    assert!(
        outcome.is_err_and(|err| err.to_string().contains("tile_size")),
        "the 448 px record cannot resume at 256 px"
    );
    assert_eq!(
        *observer.notices.lock().unwrap(),
        std::slice::from_ref(&notice.to_string())
    );
}

#[test]
fn a_backend_cap_lowers_the_planned_tile_size() {
    let capped =
        held_run("cap_256_backend", 448, 3, Some(capped_backend(256))).expect("a capped run");
    assert_eq!(capped.report.tile_size, 256);
    assert_eq!(capped.report.tile_size_source, TileSizeSource::DeviceCap);

    let plain = held_run("cap_256_plain", 256, 3, None).expect("a backend-free run at 256");
    assert_eq!(plain.report.tile_size, 256);
    assert!(
        capped.report.tiles > 1 && capped.report.tiles == plain.report.tiles,
        "ragged edge tiles: {} capped vs {} plain",
        capped.report.tiles,
        plain.report.tiles
    );
    assert!(
        capped.composite == plain.composite,
        "the capped run must write the composite a backend-free run at 256 writes"
    );
    assert!(
        capped.zmap == plain.zmap,
        "the capped run must write the Z-Map a backend-free run at 256 writes"
    );
}

/// A backend that only answers the planner: it reports `tiles` held on its
/// device and never fuses.
struct PlanningBackend {
    tiles: Option<usize>,
    /// Whether it reports the tiles of a warped run as bound by host-side work.
    keeps_workers: bool,
    asked: Mutex<Vec<FuseMethod>>,
}

impl TileBackend for PlanningBackend {
    fn info(&self) -> BackendInfo {
        BackendInfo {
            name: "planning-stub".into(),
            backend: "planning-stub".into(),
            driver: "planning-stub".into(),
            driver_info: "planning-stub".into(),
        }
    }

    fn device_tiles_in_flight(
        &self,
        _width: u32,
        _height: u32,
        _samples_per_pixel: u32,
        method: FuseMethod,
        _transforms: &[Transform],
        _sample_format: SampleFormat,
    ) -> Option<usize> {
        self.asked.lock().unwrap().push(method);
        self.tiles
    }

    fn derived_tiles_keep_host_workers(
        &self,
        _method: FuseMethod,
        transforms: &[Transform],
    ) -> bool {
        self.keeps_workers && !transforms.is_empty()
    }

    fn warp_tile(
        &self,
        _reader: &dyn TileReader,
        _frame_index: usize,
        _frame: (u32, u32),
        _samples_per_pixel: u32,
        _dst: Rect,
        _transform: &Transform,
    ) -> Result<WarpedTile, AlignError> {
        unimplemented!("the planner never warps")
    }

    fn warp_fuse_tile(
        &self,
        _reader: &dyn TileReader,
        _frame: (u32, u32),
        _transforms: &TransformSlots,
        _rect: Rect,
        _cone: Rect,
        _samples_per_pixel: u32,
        _method: FuseMethod,
    ) -> Result<TileOutput, AlgorithmError> {
        unimplemented!("the planner never fuses")
    }
}

fn planning_backend(tiles: Option<usize>) -> PlanningBackend {
    PlanningBackend {
        tiles,
        keeps_workers: false,
        asked: Mutex::new(Vec::new()),
    }
}

/// A reader of 16-bit frames the planner sizes tiles for and never reads.
struct UnreadFrames;

impl TileReader for UnreadFrames {
    fn read_plain(&self, _: usize, _: Rect, _: &mut [u16]) -> Result<(), AlgorithmError> {
        unimplemented!("the planner never reads")
    }
}

/// A backend reporting the tiles its device holds plans from that device's
/// rule, not the host's: where the host budget leaves room for one tile in
/// flight, the host rule takes a larger tile than the device rule, which wants
/// two host tiles. A backend that reports nothing plans from the host rule.
#[test]
fn a_device_reporting_its_tiles_plans_from_the_device_rule() {
    let mut explicit = ParamValues::new();
    explicit.insert("levels".to_string(), ParamValue::Int(3));
    let support = registry::find_stack("laplacian")
        .expect("laplacian must be registered")
        .tile_support(&explicit);
    let frame = (2048, 2048);
    let default = support.default_tile_size();
    let options = |budget: u64| {
        let mut options = TileSchedulerOptions::explicit_budget(".scratch", budget);
        options.apply_support(support);
        options
    };
    let plan = |budget: u64, tiles: Option<usize>| {
        pipeline::plan_tile_size(
            &options(budget),
            None,
            &UnreadFrames,
            frame,
            3,
            false,
            Some((
                &planning_backend(tiles),
                FuseMethod::Laplacian {
                    levels: 3,
                    range_projection: None,
                },
            )),
        )
    };

    // One host tile in flight at the default size, so two never fit at any
    // size the device rule considers; the host rule takes the largest tile
    // whose single copy fits.
    let tight = 2 * options(0).tile_bytes(&UnreadFrames, frame, 3) - 1;
    let device = plan(tight, Some(2));
    let host = plan(tight, None);
    assert_eq!(
        (device.size, device.source),
        (default, TileSizeSource::DeviceBudget)
    );
    assert_eq!(
        (host.size, host.source),
        (704, TileSizeSource::ThreadBudget)
    );
    assert_ne!(device.size, host.size);

    // A roomy budget: the largest size that still plans four tiles, whatever
    // the host's thread count.
    let roomy = plan(1 << 40, Some(2));
    assert_eq!(
        (roomy.size, roomy.source),
        (2048, TileSizeSource::DeviceBudget)
    );
}

/// A backend that reports its warped tiles as host-bound plans them at the
/// largest grid size whose tile concurrency, `min(device tiles, planned tiles,
/// host threads)`, is no lower than at the default size, still from the device
/// rule; an unaligned run, a stated size and a backend that reports nothing
/// plan what they planned before.
#[test]
fn keeping_host_workers_lowers_only_the_derived_size_of_a_warped_run() {
    let mut explicit = ParamValues::new();
    explicit.insert("levels".to_string(), ParamValue::Int(3));
    let support = registry::find_stack("laplacian")
        .expect("laplacian must be registered")
        .tile_support(&explicit);
    let frame = (4096, 4096);
    let mut options = TileSchedulerOptions::explicit_budget(".scratch", 1 << 40);
    options.apply_support(support);
    let backend = |keeps_workers| PlanningBackend {
        keeps_workers,
        ..planning_backend(Some(8))
    };
    let plan = |keeps_workers: bool, stated: Option<u32>, aligned: bool| {
        pipeline::plan_tile_size(
            &options,
            stated,
            &UnreadFrames,
            frame,
            3,
            aligned,
            Some((
                &backend(keeps_workers),
                FuseMethod::Laplacian {
                    levels: 3,
                    range_projection: None,
                },
            )),
        )
    };
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get());
    let tiles =
        |size: u32| TilePlan::new(frame.0, frame.1, size, support).map_or(0, |plan| plan.len());
    let concurrency = |size: u32| tiles(size).min(8).min(threads);
    let default = support.default_tile_size();
    // The planner's grid steps by 64 px from the default.
    let expected = (default + 64..=4160)
        .step_by(64)
        .filter(|&size| tiles(size) >= 4 && concurrency(size) >= concurrency(default))
        .last()
        .unwrap_or(default);

    let open = plan(false, None, true);
    assert_eq!(
        (open.size, open.source, tiles(open.size)),
        (4096, TileSizeSource::DeviceBudget, 4),
        "the plan without the hook"
    );
    let kept = plan(true, None, true);
    assert_eq!(
        (kept.size, kept.source),
        (expected, TileSizeSource::DeviceBudget),
        "{threads} host threads"
    );
    assert!(concurrency(kept.size) >= concurrency(default));
    if threads > 4 {
        assert!(kept.size < open.size, "{threads} host threads");
    } else {
        assert_eq!(
            kept, open,
            "{threads} host threads keep it at the open plan"
        );
    }
    assert_eq!(
        plan(true, None, false),
        plan(false, None, false),
        "an unwarped run keeps no workers"
    );
    assert_eq!(
        plan(true, Some(2048), true),
        pipeline::PlannedTileSize {
            size: 2048,
            source: TileSizeSource::Stated
        },
        "a stated size is the user's"
    );
}

/// The planner hands the device the method the run fuses with, resolved values
/// included, and reports the device rule; with no backend it plans from the
/// host's threads.
#[test]
fn the_planner_asks_the_device_about_the_run_method() {
    let mut weighted = ParamValues::new();
    weighted.insert("radius".to_string(), ParamValue::Int(5));
    weighted.insert("weight-exponent".to_string(), ParamValue::Float(2.5));
    let mut laplacian = ParamValues::new();
    laplacian.insert("levels".to_string(), ParamValue::Int(3));
    let mut depth_map = ParamValues::new();
    depth_map.insert("score-radius".to_string(), ParamValue::Int(3));
    depth_map.insert("smoothing-radius".to_string(), ParamValue::Int(11));

    let cases = [
        (
            "weighted-average",
            weighted,
            FuseMethod::WeightedAverage {
                radius: 5,
                exponent: 2.5,
            },
        ),
        (
            "laplacian",
            laplacian,
            FuseMethod::Laplacian {
                levels: 3,
                range_projection: None,
            },
        ),
        (
            "depth-map",
            depth_map,
            FuseMethod::DepthMap {
                score_radius: 3,
                smoothing_radius: 11,
            },
        ),
    ];
    for (id, values, expected) in cases {
        let algorithm = registry::find_stack(id).expect("the algorithm is registered");
        let method = algorithm
            .device_method(&values)
            .expect("the algorithm names a device method");
        assert_eq!(method, expected, "{id}");
        let mut options = TileSchedulerOptions::explicit_budget(".scratch", 1 << 40);
        options.apply_support(algorithm.tile_support(&values));
        let plan = |backend: Option<(&dyn TileBackend, FuseMethod)>| {
            pipeline::plan_tile_size(
                &options,
                None,
                &UnreadFrames,
                (2048, 2048),
                3,
                false,
                backend,
            )
        };

        let device = planning_backend(Some(2));
        let planned = plan(Some((&device, method)));
        assert_eq!(planned.source, TileSizeSource::DeviceBudget, "{id}");
        let asked = device.asked.lock().unwrap();
        assert!(!asked.is_empty(), "{id}: the planner asked the device");
        assert!(
            asked.iter().all(|asked| *asked == expected),
            "{id}: asked {asked:?}"
        );
        drop(asked);

        assert_eq!(plan(None).source, TileSizeSource::ThreadBudget, "{id}");
    }
}

/// A backend that reports a shortfall for every tile would turn any run it is
/// offered to into a notice; an algorithm with no device method is never
/// offered it.
#[test]
fn an_algorithm_without_a_device_method_is_not_offered_the_backend() {
    let backend = leaked_backend(u32::MAX, Some("the device must not be asked"));
    let mut request = base_request("no_device_method", mantis_frames(3), ParamValues::new());
    request.algorithm = registry::find_stack("dummy-stack").expect("dummy-stack is registered");
    request.output = FuseOutput::Hold(scratch("no_device_method_hold"));
    request.tile_size = Some(256);
    request.backend = Some(backend);
    let FuseOutcome::Completed(report) =
        focusforge_core::pipeline::run(&request, &NoopObserver, JobControl::new(), None)
            .expect("a run with no device method and a backend completes on the host")
    else {
        panic!("expected a completed run");
    };
    assert_eq!(report.gpu_fallback, None);
    assert_eq!(report.device_tiles, 0);
    assert!(backend.asked.lock().unwrap().is_empty());
}

#[test]
fn no_backend_keeps_the_requested_tile_size() {
    let run = held_run("cap_none", 448, 3, None).expect("a backend-free run at 448");
    assert_eq!(run.report.tile_size, 448);
}

#[test]
fn deep_levels_past_the_device_cap_fuse_on_the_host() {
    const CAP: u32 = 64;
    let mut explicit = ParamValues::new();
    explicit.insert("levels".to_string(), ParamValue::Int(4));
    let algorithm = registry::find_stack("laplacian").expect("laplacian must be registered");
    let minimum = algorithm.tile_support(&explicit).min_tile_size();
    assert!(
        CAP < minimum,
        "the cap {CAP} must sit below the minimum {minimum}"
    );
    let expected = format!(
        "the GPU accepts tiles up to {CAP} px and 4 levels need {minimum} px; \
         continuing on the CPU path"
    );

    let run = |label: &str,
               tile_size: Option<u32>,
               backend: Option<&'static dyn TileBackend>,
               observer: &dyn StageObserver| {
        let mut request = base_request(label, mantis_64_frames(3), explicit.clone());
        request.output = FuseOutput::Hold(scratch(&format!("{label}_hold")));
        request.tile_size = tile_size;
        request.backend = backend;
        let FuseOutcome::Completed(report) =
            focusforge_core::pipeline::run(&request, observer, JobControl::new(), None)
                .unwrap_or_else(|err| {
                    panic!("{label}: a cap below the minimum must not fail: {err}")
                })
        else {
            panic!("{label}: expected a completed run");
        };
        held_run_of(report)
    };

    for (name, tile_size) in [("default", None), ("explicit_512", Some(512))] {
        let plain = run(
            &format!("deep_plain_{name}"),
            tile_size,
            None,
            &NoopObserver,
        );
        assert!(plain.report.gpu_fallback.is_none(), "{name}");

        let backend = leaked_backend(CAP, None);
        let observer = NoticeObserver::default();
        let capped = run(
            &format!("deep_capped_{name}"),
            tile_size,
            Some(backend),
            &observer,
        );
        assert_eq!(
            capped.report.gpu_fallback.as_deref(),
            Some(expected.as_str()),
            "{name}"
        );
        assert_eq!(
            *observer.notices.lock().unwrap(),
            std::slice::from_ref(&expected),
            "{name}"
        );
        assert_eq!(capped.report.tile_size, plain.report.tile_size, "{name}");
        assert!(
            capped.report.tile_size > CAP,
            "{name}: the uncapped size is kept"
        );
        assert!(
            backend.asked.lock().unwrap().is_empty(),
            "{name}: the notice replaces the shortfall query"
        );
        assert!(
            capped.composite == plain.composite,
            "{name}: composite on the host"
        );
        assert!(capped.zmap == plain.zmap, "{name}: Z-Map on the host");
    }
}

#[test]
fn an_explicit_tile_size_below_the_levels_minimum_is_refused_whatever_the_cap() {
    for backend in [None, Some(capped_backend(64))] {
        let Err(err) = held_run("explicit_64", 64, 5, backend) else {
            panic!("a 64 px tile leaves no interior at five levels");
        };
        assert!(
            matches!(
                err,
                PipelineError::Tile(TileError::NoInterior { tile_size: 64, .. })
            ),
            "unexpected error: {err}"
        );
    }
}

#[test]
fn gpu_fallback_runs_on_the_host_and_reports_why() {
    let message = "one 256x256 tile needs more than the device holds; continuing on the CPU path";
    let plain = held_run("fallback_plain", 256, 3, None).expect("a backend-free run at 256");
    assert!(plain.report.gpu_fallback.is_none());
    assert_eq!(plain.report.device_tiles, 0, "no backend, no device tile");

    let short = leaked_backend(u32::MAX, Some(message));
    let observer = NoticeObserver::default();
    let run = held_run_observed("fallback_256", 256, 3, Some(short), &observer)
        .expect("a run the backend cannot hold falls back to the host");
    assert_eq!(run.report.gpu_fallback.as_deref(), Some(message));
    assert_eq!(
        run.report.device_tiles, 0,
        "a pre-run fallback fused nothing on the device"
    );
    assert_eq!(*observer.notices.lock().unwrap(), [message]);
    assert!(run.report.tiles > 1, "ragged tiles: {}", run.report.tiles);
    assert!(run.composite == plain.composite, "composite on the host");
    assert!(run.zmap == plain.zmap, "Z-Map on the host");
    assert_eq!(*short.asked.lock().unwrap(), [(256, 256)]);

    let wide = leaked_backend(u32::MAX, Some(message));
    held_run("fallback_704", 704, 3, Some(wide)).expect("a 704 tile on a 512 px frame");
    assert_eq!(*wide.asked.lock().unwrap(), [(512, 512)]);

    let fits = leaked_backend(u32::MAX, None);
    let run = held_run("fallback_fits", 256, 3, Some(fits)).expect("a backend that fits");
    assert!(run.report.gpu_fallback.is_none());
    assert_eq!(
        run.report.device_tiles, run.report.tiles,
        "a healthy backend fused every tile"
    );
    assert_eq!(*fits.asked.lock().unwrap(), [(256, 256)]);
    assert!(run.composite == plain.composite);

    // A device lost before fusion: every tile goes to the host and the
    // report names the loss, with no tile fused on the device.
    let lost: &'static CappedBackend = Box::leak(Box::new(CappedBackend {
        cap: u32::MAX,
        shortfall: None,
        asked: Mutex::new(Vec::new()),
        budget_params: Mutex::new(Vec::new()),
        fuse_params: Mutex::new(Vec::new()),
        lost: true,
    }));
    let run =
        held_run("fallback_lost", 256, 3, Some(lost)).expect("a lost device finishes on the host");
    let tiles = run.report.tiles;
    let reported = run
        .report
        .gpu_fallback
        .as_deref()
        .expect("a loss is reported");
    for part in [
        "graphics device lost in fuse at tile index 0".to_string(),
        "(no reason given)".to_string(),
        format!("the host fused {tiles} of {tiles} tiles"),
    ] {
        assert!(reported.contains(&part), "{part:?} not in {reported:?}");
    }
    assert_eq!(run.report.device_tiles, 0);
    assert!(run.composite == plain.composite, "composite on the host");
    assert!(run.zmap == plain.zmap, "Z-Map on the host");
}

#[test]
fn featureless_smoothing_runs_on_the_cpu_with_a_notice() {
    let run = |label: &str,
               gate: f64,
               backend: Option<&'static dyn TileBackend>,
               observer: &dyn StageObserver| {
        let mut explicit = ParamValues::new();
        explicit.insert("levels".to_string(), ParamValue::Int(3));
        explicit.insert("featureless-smoothing".to_string(), ParamValue::Float(gate));
        let mut request = base_request(label, mantis_frames(3), explicit);
        request.output = FuseOutput::Hold(scratch(&format!("{label}_hold")));
        request.tile_size = Some(256);
        request.backend = backend;
        let FuseOutcome::Completed(report) =
            focusforge_core::pipeline::run(&request, observer, JobControl::new(), None)
                .expect("the run completes")
        else {
            panic!("expected a completed run");
        };
        held_run_of(report)
    };

    let plain = run("smoothing_plain", 0.3, None, &NoopObserver);
    assert!(
        plain.report.gpu_fallback.is_none(),
        "without a backend there is nothing to fall back from"
    );

    let backend = leaked_backend(u32::MAX, None);
    let observer = NoticeObserver::default();
    let gated = run("smoothing_gated", 0.3, Some(backend), &observer);
    let notices = observer.notices.lock().unwrap().clone();
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert!(
        notices[0].ends_with("continuing on the CPU path"),
        "{notices:?}"
    );
    assert_eq!(gated.report.gpu_fallback.as_ref(), Some(&notices[0]));
    assert_eq!(gated.report.device_tiles, 0);
    assert!(gated.composite == plain.composite, "composite on the host");
    assert!(gated.zmap == plain.zmap, "Z-Map on the host");

    let off = run(
        "smoothing_off",
        0.0,
        Some(leaked_backend(u32::MAX, None)),
        &NoopObserver,
    );
    assert!(off.report.gpu_fallback.is_none());
    assert_eq!(off.report.device_tiles, off.report.tiles);
    assert!(off.report.tiles > 1);
}

#[test]
fn backend_receives_range_projection() {
    let on = ("range-projection", ParamValue::Bool(true));
    let off = ("range-projection", ParamValue::Bool(false));
    let radius = ("range-projection-radius", ParamValue::Int(6));
    for (label, entries, range_projection) in [
        ("rp_recv_unset", vec![], None),
        ("rp_recv_off", vec![off.clone()], None),
        ("rp_recv_off_radius", vec![off, radius.clone()], None),
        ("rp_recv_default", vec![on.clone()], Some(4)),
        ("rp_recv_radius", vec![on, radius], Some(6)),
    ] {
        let mut explicit = ParamValues::new();
        explicit.insert("levels".to_string(), ParamValue::Int(3));
        for (id, value) in &entries {
            explicit.insert((*id).to_string(), value.clone());
        }
        let backend = leaked_backend(u32::MAX, None);
        let observer = NoticeObserver::default();
        let mut request = base_request(label, mantis_frames(3), explicit);
        request.output = FuseOutput::Hold(scratch(&format!("{label}_hold")));
        request.tile_size = Some(256);
        request.backend = Some(backend);
        let FuseOutcome::Completed(report) =
            focusforge_core::pipeline::run(&request, &observer, JobControl::new(), None)
                .unwrap_or_else(|err| panic!("{label}: {err}"))
        else {
            panic!("{label}: expected a completed run");
        };
        let held = held_run_of(report);
        assert!(
            observer.notices.lock().unwrap().is_empty(),
            "{label}: no notice"
        );
        assert!(held.report.gpu_fallback.is_none(), "{label}");
        assert!(held.report.tiles > 1, "{label}: two tiles at least");
        assert_eq!(held.report.device_tiles, held.report.tiles, "{label}");
        let expected = FuseMethod::Laplacian {
            levels: 3,
            range_projection,
        };
        let budget = backend.budget_params.lock().unwrap();
        assert!(!budget.is_empty(), "{label}: the shortfall query ran");
        assert!(budget.iter().all(|p| *p == expected), "{label}: {budget:?}");
        let fused = backend.fuse_params.lock().unwrap();
        assert_eq!(*fused, vec![expected; held.report.tiles], "{label}");
    }
}

// ---------------------------------------------------------------------
// Opt-in brightness equalization.
// ---------------------------------------------------------------------

const EQ_SIZE: u32 = 300;

/// A deterministic texture in 15000..45000, tinted per channel when `spp` is 3.
fn eq_texture(spp: u32) -> Vec<u16> {
    let mut state = 0x9e37_79b9_u32;
    let mut samples = Vec::with_capacity((EQ_SIZE * EQ_SIZE * spp) as usize);
    for _ in 0..EQ_SIZE * EQ_SIZE {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let base = 15_000 + (state >> 16) % 30_000;
        for c in 0..spp {
            samples.push((base * (10 + c) / 12).clamp(1, 65_535) as u16);
        }
    }
    samples
}

/// One TIFF per factor: the texture scaled by it, rounded, saturating.
fn brightness_stack(label: &str, spp: u32, factors: &[f64]) -> Vec<PathBuf> {
    let dir = scratch(&format!("{label}_frames"));
    let texture = eq_texture(spp);
    let full = Rect::new(0, 0, EQ_SIZE, EQ_SIZE);
    factors
        .iter()
        .enumerate()
        .map(|(i, factor)| {
            let path = dir.join(format!("{i:02}.tif"));
            let samples: Vec<u16> = texture
                .iter()
                .map(|&s| (f64::from(s) * factor).round().min(65_535.0) as u16)
                .collect();
            let mut writer = TiffWriter::create(
                &path,
                TiffSpec {
                    width: EQ_SIZE,
                    height: EQ_SIZE,
                    samples_per_pixel: spp,
                    description: None,
                },
            )
            .expect("writer must create the frame");
            writer.write_tile(full, &samples).expect("frame samples");
            writer.finish().expect("frame must finish");
            path
        })
        .collect()
}

/// Holds one run over `frames` with `algorithm` at tile size 256.
fn eq_run(
    label: &str,
    frames: &[PathBuf],
    algorithm: &str,
    equalize: Option<EqualizeSettings>,
    backend: Option<&'static dyn TileBackend>,
    observer: &dyn StageObserver,
) -> HeldRun {
    let mut explicit = ParamValues::new();
    if algorithm == "laplacian" {
        explicit.insert("levels".to_string(), ParamValue::Int(3));
    }
    let mut request = base_request(label, frames.to_vec(), explicit);
    request.algorithm = registry::find_stack(algorithm).expect("a registered algorithm");
    request.output = FuseOutput::Hold(scratch(&format!("{label}_hold")));
    request.tile_size = Some(256);
    request.equalize = equalize;
    request.backend = backend;
    let FuseOutcome::Completed(report) =
        focusforge_core::pipeline::run(&request, observer, JobControl::new(), None)
            .expect("the run must complete")
    else {
        panic!("expected a completed run");
    };
    let FuseProduct::Held(held) = &report.product else {
        panic!("a hold request must report a held checkpoint");
    };
    let composite = std::fs::read(&held.composite).expect("composite must be readable");
    let zmap = std::fs::read(&held.zmap).expect("z-map must be readable");
    HeldRun {
        report,
        composite,
        zmap,
    }
}

fn eq_settings(max_gain: f64, target_stops: f64) -> Option<EqualizeSettings> {
    Some(EqualizeSettings {
        max_gain,
        target_stops,
    })
}

#[test]
fn equalization_is_off_by_default_and_records_nothing() {
    let frames = brightness_stack("eq_off", 3, &[0.9, 1.0, 1.1]);
    let run = eq_run(
        "eq_off_run",
        &frames,
        "laplacian",
        None,
        None,
        &NoopObserver,
    );
    assert!(run.report.equalization.is_none());
    let FuseProduct::Held(held) = &run.report.product else {
        panic!("held run");
    };
    assert!(held.registration.equalization.is_none());
}

#[test]
fn equalizing_repeated_frames_changes_nothing() {
    for spp in [3, 1] {
        let frames = brightness_stack(&format!("eq_repeat_{spp}"), spp, &[1.0, 1.0, 1.0]);
        let off = eq_run(
            &format!("eq_repeat_off_{spp}"),
            &frames,
            "laplacian",
            None,
            None,
            &NoopObserver,
        );
        let on = eq_run(
            &format!("eq_repeat_on_{spp}"),
            &frames,
            "laplacian",
            eq_settings(1.25, 0.0),
            None,
            &NoopObserver,
        );
        let estimate = on.report.equalization.as_ref().expect("estimate reported");
        assert!(
            estimate
                .frames
                .iter()
                .all(|f| f.applied == 1.0 && !f.clamped),
            "spp {spp}"
        );
        let FuseProduct::Held(held) = &on.report.product else {
            panic!("held run");
        };
        assert_eq!(
            held.registration.equalization.as_ref().unwrap().gains,
            vec![UNIT_GAIN; 3],
            "spp {spp}"
        );
        assert!(on.composite == off.composite, "composite, spp {spp}");
        assert!(on.zmap == off.zmap, "z-map, spp {spp}");
    }
}

#[test]
fn equalization_converges_every_frame_on_the_stack_mean() {
    for spp in [1, 3] {
        let frames = brightness_stack(&format!("eq_levels_{spp}"), spp, &[0.9, 1.0, 1.1]);
        for stops in [0.0, 0.3] {
            let on = eq_run(
                &format!("eq_levels_run_{spp}_{stops}"),
                &frames,
                "laplacian",
                eq_settings(2.0, stops),
                None,
                &NoopObserver,
            );
            let estimate = on.report.equalization.as_ref().unwrap();
            assert_eq!((estimate.max_gain, estimate.target_stops), (2.0, stops));
            let mean_of_means = estimate.frames.iter().map(|f| f.mean).sum::<f64>() / 3.0;
            assert!((estimate.neutral - mean_of_means).abs() < 1e-6);
            assert!((estimate.target - estimate.neutral * f64::powf(2.0, stops)).abs() < 1e-9);
            for (i, frame) in estimate.frames.iter().enumerate() {
                assert!(
                    !frame.clamped && frame.clipped_samples == 0,
                    "spp {spp} stops {stops} frame {i}: {frame:?}"
                );
                assert!(
                    (frame.output_mean - estimate.target).abs() <= 1.0,
                    "spp {spp} stops {stops} frame {i}: {frame:?} target {}",
                    estimate.target
                );
            }
        }
    }
    let frames = brightness_stack("eq_levels_off_frames", 3, &[0.9, 1.0, 1.1]);
    let on = eq_run(
        "eq_levels_on",
        &frames,
        "laplacian",
        eq_settings(1.25, 0.0),
        None,
        &NoopObserver,
    );
    let off = eq_run(
        "eq_levels_off",
        &frames,
        "laplacian",
        None,
        None,
        &NoopObserver,
    );
    assert!(on.composite != off.composite, "the gains reach the fuse");
}

/// Records the whole-frame mean its reader delivers, for every frame it
/// aligns and for the reference.
struct MeanRecorder {
    means: Mutex<std::collections::BTreeMap<usize, f64>>,
    calls: AtomicUsize,
}

impl MeanRecorder {
    fn leaked() -> &'static MeanRecorder {
        Box::leak(Box::new(MeanRecorder {
            means: Mutex::default(),
            calls: AtomicUsize::new(0),
        }))
    }
}

impl AlignAlgorithm for MeanRecorder {
    fn id(&self) -> &str {
        "mean-recorder"
    }
    fn display_name(&self) -> &str {
        "Mean Recorder"
    }
    fn params(&self) -> &[ParamDesc] {
        registry::find_align("dummy-align")
            .expect("dummy-align must be registered")
            .params()
    }
    fn align_frame(
        &self,
        ctx: &AlignContext<'_>,
        frame: usize,
        _cfg: &ParamValues,
    ) -> Result<AlignOutcome, AlgorithmError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let stack = ctx.stack();
        let rect = Rect::new(0, 0, stack.width, stack.height);
        for index in [frame, ctx.reference()] {
            let mut samples =
                vec![0u16; (stack.width * stack.height * stack.samples_per_pixel) as usize];
            ctx.read(ReadReq::plain(index, rect), ReadBuf::U16(&mut samples))?;
            let mean = samples.iter().map(|&v| f64::from(v)).sum::<f64>() / samples.len() as f64;
            self.means.lock().unwrap().insert(index, mean);
        }
        Ok(AlignOutcome {
            transform: Transform::identity(),
            status: AlignStatus::Converged,
            iterations: 1,
            residual: 1.0,
        })
    }
}

fn recorder_request(
    label: &str,
    frames: &[PathBuf],
    recorder: &'static MeanRecorder,
) -> FuseRequest {
    let mut request = base_request(label, frames.to_vec(), ParamValues::new());
    request.align = Some(AlignRequest {
        algorithm: recorder,
        explicit: ParamValues::new(),
        lax: false,
    });
    request.output = FuseOutput::Hold(scratch(&format!("{label}_hold")));
    request
}

#[test]
fn alignment_reads_the_equalized_frames() {
    let frames = brightness_stack("eq_align_reads", 3, &[0.9, 1.0, 1.1]);
    let raw = MeanRecorder::leaked();
    let request = recorder_request("eq_align_reads_off", &frames, raw);
    focusforge_core::pipeline::run(&request, &NoopObserver, JobControl::new(), None)
        .expect("an unprepared run completes");
    let raw_means = raw.means.lock().unwrap().clone();
    assert_eq!(raw_means.len(), 3);
    let spread = raw_means.values().cloned().fold(f64::MIN, f64::max)
        - raw_means.values().cloned().fold(f64::MAX, f64::min);
    assert!(spread > 1_000.0, "the sources differ: {raw_means:?}");

    let prepared = MeanRecorder::leaked();
    let mut request = recorder_request("eq_align_reads_on", &frames, prepared);
    request.equalize = eq_settings(2.0, 0.0);
    let FuseOutcome::Completed(report) =
        focusforge_core::pipeline::run(&request, &NoopObserver, JobControl::new(), None)
            .expect("a prepared run completes")
    else {
        panic!("expected a completed run");
    };
    let target = report.equalization.as_ref().expect("prepared").target;
    let means = prepared.means.lock().unwrap().clone();
    assert_eq!(means.len(), 3);
    for (frame, mean) in means {
        assert!(
            (mean - target).abs() <= 1.0,
            "frame {frame}: alignment read mean {mean}, target {target}"
        );
    }
}

/// Logs each stage with the job stage the control reports at that moment,
/// and can cancel as preparation is announced.
struct StageProbe {
    control: Arc<JobControl>,
    cancel_on_prepare: bool,
    seen: Mutex<Vec<(&'static str, JobStage)>>,
}

impl StageObserver for StageProbe {
    fn stage(&self, stage: RunStage) {
        let label = match stage {
            RunStage::Develop { .. } => "develop",
            RunStage::Prepare { .. } => "prepare",
            RunStage::Align { .. } => "align",
            RunStage::Fuse => "fuse",
            RunStage::Seal => "seal",
            RunStage::Finished => "finished",
        };
        self.seen
            .lock()
            .unwrap()
            .push((label, self.control.progress().stage));
        if self.cancel_on_prepare && label == "prepare" {
            self.control.cancel();
        }
    }
}

#[test]
fn prepare_stage_is_reported_before_align() {
    let frames = brightness_stack("eq_prepare_stage", 1, &[0.9, 1.0, 1.1]);
    for (equalize, first) in [(eq_settings(1.25, 0.0), "prepare"), (None, "align")] {
        let control = JobControl::new();
        let probe = StageProbe {
            control: Arc::clone(&control),
            cancel_on_prepare: false,
            seen: Mutex::default(),
        };
        let mut request = base_request("eq_prepare_stage_run", frames.clone(), ParamValues::new());
        request.align = Some(dummy_align_request());
        request.equalize = equalize;
        request.output = FuseOutput::Hold(scratch("eq_prepare_stage_hold"));
        focusforge_core::pipeline::run(&request, &probe, control, None).expect("the run completes");
        let seen = probe.seen.lock().unwrap();
        assert!(
            seen.iter().all(|(label, _)| *label != "develop"),
            "a TIFF run develops nothing up front: {seen:?}"
        );
        assert_eq!(seen[0].0, first);
        if first == "prepare" {
            assert_eq!(seen[0], ("prepare", JobStage::Prepare));
            assert_eq!(seen[1], ("align", JobStage::Align));
        } else {
            assert!(seen.iter().all(|(label, _)| *label != "prepare"));
        }
    }
}

#[test]
fn equalization_cancel_during_prepare_publishes_nothing() {
    let frames = brightness_stack("eq_prepare_cancel", 1, &[0.9, 1.0, 1.1]);
    let control = JobControl::new();
    let probe = StageProbe {
        control: Arc::clone(&control),
        cancel_on_prepare: true,
        seen: Mutex::default(),
    };
    let recorder = MeanRecorder::leaked();
    let mut request = recorder_request("eq_prepare_cancel_run", &frames, recorder);
    request.equalize = eq_settings(1.25, 0.0);
    let outcome = focusforge_core::pipeline::run(&request, &probe, control, None)
        .expect("a cancel is not an error");
    assert!(matches!(
        outcome,
        FuseOutcome::Cancelled {
            units_done: 0,
            unit_total: 0
        }
    ));
    assert_eq!(recorder.calls.load(Ordering::SeqCst), 0, "nothing aligned");
    assert_eq!(
        files_under(&request.scratch_root),
        Vec::<PathBuf>::new(),
        "nothing staged, cached or recorded"
    );
    let seen = probe.seen.lock().unwrap();
    assert_eq!(seen.len(), 1, "no stage past preparation: {seen:?}");
}

#[test]
fn equalized_run_measures_its_input_sharpness_on_the_gained_frames() {
    let frames = brightness_stack("eq_metrics", 3, &[0.85, 1.0, 1.15]);
    let run = |label: &str, equalize| {
        let held = eq_run(label, &frames, "laplacian", equalize, None, &NoopObserver);
        held.report
            .metrics
            .max_input_lapvar
            .expect("the sharpness window fits the frames")
    };
    let off = run("eq_metrics_off", None);
    let on = run("eq_metrics_on", eq_settings(1.25, 0.0));
    // Variance scales with the square of brightness: the brightest frame is
    // 1.15x the reference raw and the reference once gained.
    let want = off / (1.15 * 1.15);
    assert!(
        (on - want).abs() < 0.05 * want,
        "equalized max input lapvar {on} vs {want}"
    );
}

#[test]
fn equalization_clamps_a_frame_beyond_the_bound_with_a_notice() {
    let frames = brightness_stack("eq_clamp", 3, &[0.6, 1.0, 1.0]);
    let observer = NoticeObserver::default();
    let run = eq_run(
        "eq_clamp_run",
        &frames,
        "laplacian",
        eq_settings(1.25, 0.0),
        None,
        &observer,
    );
    let estimate = run.report.equalization.as_ref().unwrap();
    assert!(estimate.frames[0].clamped && !estimate.frames[1].clamped);
    assert_eq!(estimate.frames[0].applied, 1.25);
    let notices = observer.notices.lock().unwrap();
    let clamp: Vec<_> = notices.iter().filter(|n| n.contains("frame 0")).collect();
    assert_eq!(
        clamp.len(),
        1,
        "one notice for the one clamped frame: {notices:?}"
    );
    for part in ["1.444", "1.25", "1.45"] {
        assert!(clamp[0].contains(part), "{part} in {:?}", clamp[0]);
    }
}

#[test]
fn equalization_frame_notice_carries_the_frame_index() {
    let frames = brightness_stack("eq_frame_notice", 3, &[1.0, 1.0, 0.6]);
    let observer = FrameNoticeObserver::default();
    let run = eq_run(
        "eq_frame_notice_run",
        &frames,
        "laplacian",
        eq_settings(1.25, 0.0),
        None,
        &observer,
    );
    let estimate = run.report.equalization.as_ref().unwrap();
    assert!(estimate.frames[2].clamped && !estimate.frames[0].clamped);
    let notices = observer.notices.lock().unwrap();
    assert_eq!(notices.len(), 1, "one clamped frame: {notices:?}");
    assert_eq!(notices[0].0, 2, "the clamped frame sits at index 2");
    assert!(notices[0].1.contains("frame 2"), "{:?}", notices[0].1);
}

#[test]
fn equalization_keeps_the_depth_map_on_source_frames() {
    let frames = brightness_stack("eq_depth", 3, &[0.9, 1.0, 1.1]);
    let run = eq_run(
        "eq_depth_run",
        &frames,
        "depth-map",
        eq_settings(1.25, 0.0),
        None,
        &NoopObserver,
    );
    let FuseProduct::Held(held) = &run.report.product else {
        panic!("held run");
    };
    let zmap = ZMapReader::open(&held.zmap).expect("the Z-Map opens");
    assert_eq!(zmap.frame_count(), 3);
    zmap.validate_all(64)
        .expect("every Z-Map value is a source frame index");
}

#[test]
fn equalization_is_recorded_on_seal_and_hold() {
    let frames = brightness_stack("eq_record", 3, &[0.9, 1.0, 1.1]);
    let mut request = base_request("eq_record_seal", frames, ParamValues::new());
    request.equalize = eq_settings(1.25, 0.1);
    let FuseOutcome::Completed(report) =
        focusforge_core::pipeline::run(&request, &NoopObserver, JobControl::new(), None)
            .expect("a sealed equalized run must complete")
    else {
        panic!("expected a completed run");
    };
    let estimate = report.equalization.as_ref().expect("estimate reported");
    let want: Vec<u32> = estimate.frames.iter().map(|f| f.gain).collect();
    assert_ne!(want, vec![UNIT_GAIN; 3]);
    let FuseProduct::Sealed(sealed) = &report.product else {
        panic!("expected a sealed project");
    };
    let recorded = Project::open(&sealed.path)
        .expect("reopen")
        .manifest()
        .registration
        .equalization
        .clone()
        .expect("the manifest records the equalization");
    assert_eq!(recorded.max_gain, 1.25);
    assert_eq!(recorded.target_stops, 0.1);
    assert_eq!(recorded.gains, want);

    request.output = FuseOutput::Hold(scratch("eq_record_hold"));
    let FuseOutcome::Completed(held_report) =
        focusforge_core::pipeline::run(&request, &NoopObserver, JobControl::new(), None)
            .expect("a held equalized run must complete")
    else {
        panic!("expected a completed run");
    };
    let FuseProduct::Held(held) = held_report.product else {
        panic!("expected a held checkpoint");
    };
    assert_eq!(held.registration.equalization.as_ref(), Some(&recorded));
    let target = scratch("eq_record_saved").join("held.ffp");
    seal_chain_alone(&target, &held);
    let reopened = Project::open(&target).expect("reopen");
    assert_eq!(
        reopened.manifest().registration.equalization.as_ref(),
        Some(&recorded)
    );
}

#[test]
fn equalization_reaches_every_fusion_path() {
    let frames = brightness_stack("eq_backend", 3, &[0.9, 1.0, 1.1]);
    let host = eq_run(
        "eq_backend_host",
        &frames,
        "laplacian",
        eq_settings(1.25, 0.0),
        None,
        &NoopObserver,
    );
    let ungained = eq_run(
        "eq_backend_off",
        &frames,
        "laplacian",
        None,
        None,
        &NoopObserver,
    );
    assert!(host.composite != ungained.composite);

    let lost: &'static CappedBackend = Box::leak(Box::new(CappedBackend {
        cap: 256,
        shortfall: None,
        asked: Mutex::new(Vec::new()),
        budget_params: Mutex::new(Vec::new()),
        fuse_params: Mutex::new(Vec::new()),
        lost: true,
    }));
    let short = leaked_backend(u32::MAX, Some("one tile does not fit"));
    let paths: [(&str, &'static dyn TileBackend); 3] = [
        ("device", capped_backend(256)),
        ("device lost", lost),
        ("host fallback", short),
    ];
    for (name, backend) in paths {
        let run = eq_run(
            &format!("eq_backend_{}", name.replace(' ', "_")),
            &frames,
            "laplacian",
            eq_settings(1.25, 0.0),
            Some(backend),
            &NoopObserver,
        );
        assert!(run.composite == host.composite, "{name}: composite");
        assert!(run.zmap == host.zmap, "{name}: Z-Map");
    }
}

#[test]
fn equalization_change_misses_the_cached_alignment() {
    let frames = brightness_stack("eq_cache", 3, &[0.9, 1.0, 1.1]);
    let root = scratch("eq_cache_root");
    let cache = StageCache::open(&root.join("scratch")).expect("the stage cache opens");
    let run_once = |label: &str, equalize: Option<EqualizeSettings>| {
        let mut request = base_request(label, frames.clone(), ParamValues::new());
        request.scratch_root = root.join("scratch");
        request.align = Some(dummy_align_request());
        request.equalize = equalize;
        request.output = FuseOutput::Hold(root.join(label));
        let FuseOutcome::Completed(report) = focusforge_core::pipeline::run(
            &request,
            &NoopObserver,
            JobControl::new(),
            Some(&cache),
        )
        .expect("the run must complete") else {
            panic!("expected a completed run");
        };
        report
    };
    assert!(!run_once("eq_cache_off", None).align_cached);
    assert!(
        run_once("eq_cache_off_again", None).align_cached,
        "unchanged: a hit"
    );
    let on = run_once("eq_cache_on", eq_settings(1.25, 0.0));
    assert!(!on.align_cached, "preparing the sources is another input");
    assert!(on.equalization.is_some());
    assert!(run_once("eq_cache_on_again", eq_settings(1.25, 0.0)).align_cached);
    assert!(
        !run_once("eq_cache_target", eq_settings(1.25, 0.1)).align_cached,
        "another target changes the gains"
    );
    assert!(
        run_once("eq_cache_bound", eq_settings(1.5, 0.0)).align_cached,
        "a bound that leaves every gain identical still hits"
    );
}

/// One held run over `frames` with alignment and the stage cache, scratch
/// shared under `root`.
fn cached_run(
    label: &str,
    frames: &[PathBuf],
    root: &Path,
    equalize: Option<EqualizeSettings>,
    observer: &dyn StageObserver,
    cache: &StageCache,
) -> Result<FuseOutcome, PipelineError> {
    let mut request = base_request(label, frames.to_vec(), ParamValues::new());
    request.scratch_root = root.join("scratch");
    request.align = Some(dummy_align_request());
    request.equalize = equalize;
    request.output = FuseOutput::Hold(root.join(label));
    focusforge_core::pipeline::run(&request, observer, JobControl::new(), Some(cache))
}

fn completed(outcome: Result<FuseOutcome, PipelineError>) -> FuseReport {
    let FuseOutcome::Completed(report) = outcome.expect("the run must complete") else {
        panic!("expected a completed run");
    };
    *report
}

/// The align-stage key digest of the stack at `frames`, built from the TIFF
/// headers alone.
fn header_key_digest(frames: &[PathBuf]) -> String {
    let fingerprint = StackFingerprint {
        frames: frames
            .iter()
            .map(|p| FrameFingerprint::from(&FrameDesc::from(&TiffHeader::open(p).unwrap())))
            .collect(),
    };
    let identity = AlignIdentity::new(
        "dummy-align",
        ParamValues::new(),
        FailurePolicy::Strict,
        Vec::new(),
    );
    StageKey::align(&fingerprint, &identity).digest()
}

#[test]
fn same_headers_different_pixels_miss_the_stage_cache() {
    let first = brightness_stack("ci_miss_a", 3, &[0.9, 1.0, 1.1]);
    let second = brightness_stack("ci_miss_b", 3, &[1.1, 0.8, 1.0]);
    assert_eq!(
        header_key_digest(&first),
        header_key_digest(&second),
        "the two stacks must be indistinguishable by their headers"
    );
    assert_ne!(
        std::fs::read(&first[0]).unwrap(),
        std::fs::read(&second[0]).unwrap(),
        "the two stacks must differ in pixels"
    );

    let root = scratch("ci_miss_root");
    let cache = StageCache::open(&root.join("scratch")).expect("the stage cache opens");
    let run = |label: &str, frames: &[PathBuf]| {
        completed(cached_run(
            label,
            frames,
            &root,
            None,
            &NoopObserver,
            &cache,
        ))
    };
    assert!(!run("first", &first).align_cached);
    assert!(
        !run("second", &second).align_cached,
        "other pixels under the same headers must not reuse the alignment"
    );
}

#[test]
fn identical_content_at_another_path_hits_the_stage_cache() {
    let first = brightness_stack("ci_hit_a", 3, &[0.9, 1.0, 1.1]);
    let other_dir = scratch("ci_hit_copy");
    let copies: Vec<PathBuf> = first
        .iter()
        .enumerate()
        .map(|(i, p)| {
            let copy = other_dir.join(format!("renamed-{}.tif", 9 - i));
            std::fs::copy(p, &copy).unwrap();
            copy
        })
        .collect();

    let root = scratch("ci_hit_root");
    let cache = StageCache::open(&root.join("scratch")).expect("the stage cache opens");
    let run = |label: &str, frames: &[PathBuf]| {
        completed(cached_run(
            label,
            frames,
            &root,
            None,
            &NoopObserver,
            &cache,
        ))
    };
    let computed = run("first", &first);
    assert!(!computed.align_cached);
    let reused = run("second", &copies);
    assert!(
        reused.align_cached,
        "the same bytes under other names must hit"
    );
    let transforms = |report: &FuseReport| -> Vec<Transform> {
        report
            .align
            .as_ref()
            .expect("an aligned run reports its alignment")
            .alignment
            .frames
            .iter()
            .map(|f| f.transform)
            .collect()
    };
    assert_transforms_bit_eq(&transforms(&reused), &transforms(&computed), "cached");
}

/// Removes every permission from `path` at the first frame notice, the one
/// observer call after the equalization pass has mapped every frame and
/// before the stage-cache lookup; the open mappings keep working.
#[cfg(unix)]
struct LockFrame {
    path: PathBuf,
    still_readable: std::sync::atomic::AtomicBool,
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

#[cfg(unix)]
impl StageObserver for LockFrame {
    fn frame_notice(&self, _frame: usize, _message: &str) {
        set_mode(&self.path, 0o000);
        self.still_readable
            .store(std::fs::File::open(&self.path).is_ok(), Ordering::SeqCst);
    }
}

/// Puts a frame's mode back when the test ends, panic or not.
#[cfg(unix)]
struct RestoreMode(PathBuf);

#[cfg(unix)]
impl Drop for RestoreMode {
    fn drop(&mut self) {
        set_mode(&self.0, 0o644);
    }
}

#[cfg(unix)]
#[test]
fn an_unhashable_frame_is_a_stage_cache_miss() {
    // The dim last frame is clamped by the equalization bound, which raises
    // the frame notice that locks the file.
    let frames = brightness_stack("ci_unhash", 3, &[1.0, 1.0, 0.6]);
    let root = scratch("ci_unhash_root");
    let cache = StageCache::open(&root.join("scratch")).expect("the stage cache opens");
    let entries = root.join("scratch").join("stage-cache").join("align");
    let entry_count = || std::fs::read_dir(&entries).map_or(0, Iterator::count);
    let _restore = RestoreMode(frames[1].clone());
    let equalize = eq_settings(1.25, 0.0);
    // `None` when the frame stays readable at mode 000 (a privileged user).
    let locked_run = |label: &str| -> Option<FuseReport> {
        let observer = LockFrame {
            path: frames[1].clone(),
            still_readable: std::sync::atomic::AtomicBool::new(true),
        };
        let outcome = cached_run(label, &frames, &root, equalize, &observer, &cache);
        set_mode(&frames[1], 0o644);
        (!observer.still_readable.load(Ordering::SeqCst)).then(|| completed(outcome))
    };

    let Some(report) = locked_run("first") else {
        eprintln!("skipped: the frame stays readable at mode 000 for this user");
        return;
    };
    assert!(!report.align_cached);
    assert_eq!(entry_count(), 0, "an unhashable frame must leave no entry");

    let populated = completed(cached_run(
        "populate",
        &frames,
        &root,
        equalize,
        &NoopObserver,
        &cache,
    ));
    assert!(!populated.align_cached);
    assert_eq!(entry_count(), 1, "the readable run populates the cache");
    // A cached estimate would map no frame before the notice, and the lock
    // would then fail the run's own tile reads.
    std::fs::remove_dir_all(root.join("scratch/stage-cache/equalize")).unwrap();
    let report = locked_run("second").expect("the frame is still unreadable");
    assert!(
        !report.equalization_cached,
        "the estimate must run again so the frames are mapped before the lock"
    );
    assert!(
        !report.align_cached,
        "a frame that cannot be hashed must not hit"
    );
}

// ---------------------------------------------------------------------
// The opt-in preview feed.
// ---------------------------------------------------------------------

/// One preview as the observer saw it, with the thread it arrived on.
#[derive(Clone)]
struct Shown {
    kind: PreviewKind,
    width: u32,
    height: u32,
    extent: Rect,
    covered: usize,
    rgba: Vec<u8>,
    tiles: Arc<[Rect]>,
    thread: ThreadId,
    thread_name: String,
}

enum Event {
    Stage(&'static str),
    Tick(ThreadId),
    Shown(Shown),
    Unavailable(PreviewKinds),
}

/// Subscribes to `kinds` and logs stages, ticks and previews in arrival order.
struct PreviewLog {
    kinds: PreviewKinds,
    events: Mutex<Vec<Event>>,
    /// How long each `preview` call takes, so the job outlives a delivery.
    delay: Duration,
}

impl PreviewLog {
    fn new(aligned_frame: bool, composite: bool) -> Self {
        PreviewLog {
            kinds: PreviewKinds {
                aligned_frame,
                composite,
                heat: false,
            },
            events: Mutex::new(Vec::new()),
            delay: Duration::ZERO,
        }
    }

    fn with_heat(mut self) -> Self {
        self.kinds.heat = true;
        self
    }

    fn heat_only() -> Self {
        PreviewLog::new(false, false).with_heat()
    }

    fn slow(mut self, delay: Duration) -> Self {
        self.delay = delay;
        self
    }

    fn shown(&self, wanted: impl Fn(PreviewKind) -> bool) -> Vec<Shown> {
        self.events
            .lock()
            .unwrap()
            .iter()
            .filter_map(|event| match event {
                Event::Shown(s) if wanted(s.kind) => Some(s.clone()),
                _ => None,
            })
            .collect()
    }

    fn aligned(&self) -> Vec<Shown> {
        self.shown(|kind| matches!(kind, PreviewKind::AlignedFrame { .. }))
    }

    fn composites(&self) -> Vec<Shown> {
        self.shown(|kind| kind == PreviewKind::Composite)
    }

    fn heats(&self) -> Vec<Shown> {
        self.shown(|kind| kind == PreviewKind::Heat)
    }

    /// The kinds of every `preview_unavailable` call, with the position of
    /// each in the event order.
    fn unavailable(&self) -> Vec<(usize, PreviewKinds)> {
        self.events
            .lock()
            .unwrap()
            .iter()
            .enumerate()
            .filter_map(|(at, event)| match event {
                Event::Unavailable(kinds) => Some((at, *kinds)),
                _ => None,
            })
            .collect()
    }

    /// Position of the first composite preview.
    fn first_composite_at(&self) -> usize {
        self.events
            .lock()
            .unwrap()
            .iter()
            .position(|event| matches!(event, Event::Shown(s) if s.kind == PreviewKind::Composite))
            .expect("the run delivered a composite preview")
    }

    /// Position of the first stage marker named `name`.
    fn stage_at(&self, name: &str) -> usize {
        self.events
            .lock()
            .unwrap()
            .iter()
            .position(|event| matches!(event, Event::Stage(n) if *n == name))
            .unwrap_or_else(|| panic!("the run never reported the {name} stage"))
    }
}

impl StageObserver for PreviewLog {
    fn stage(&self, stage: RunStage) {
        let name = match stage {
            RunStage::Develop { .. } => "develop",
            RunStage::Prepare { .. } => "prepare",
            RunStage::Align { .. } => "align",
            RunStage::Fuse => "fuse",
            RunStage::Seal => "seal",
            RunStage::Finished => "finished",
        };
        self.events.lock().unwrap().push(Event::Stage(name));
    }

    fn tick(&self, _progress: &JobProgress) {
        let id = std::thread::current().id();
        self.events.lock().unwrap().push(Event::Tick(id));
    }

    fn preview_kinds(&self) -> PreviewKinds {
        self.kinds
    }

    fn preview_unavailable(&self, kinds: PreviewKinds) {
        self.events.lock().unwrap().push(Event::Unavailable(kinds));
    }

    fn preview(&self, preview: &StagePreview) {
        let current = std::thread::current();
        let covered = preview.rgba.chunks_exact(4).filter(|p| p[3] == 255).count();
        self.events.lock().unwrap().push(Event::Shown(Shown {
            kind: preview.kind,
            width: preview.width,
            height: preview.height,
            extent: preview.extent,
            covered,
            rgba: preview.rgba.clone(),
            tiles: Arc::clone(&preview.tiles),
            thread: current.id(),
            thread_name: current.name().unwrap_or_default().to_string(),
        }));
        std::thread::sleep(self.delay);
    }
}

/// A held `pyramidal-ecc` run over `count` mantis-64 frames at pyramid depth 1:
/// the automatic depth aligns 64 px frames at full size only, and a
/// registration offers an aligned-frame preview only from a reduced level.
fn ecc_request(label: &str, count: usize, policy: &str) -> FuseRequest {
    let mut request = ecc_request_over(label, mantis_64_frames(count), policy);
    request
        .align
        .as_mut()
        .expect("an aligned request")
        .explicit
        .insert("pyramid-depth".to_string(), ParamValue::Int(1));
    request
}

/// A held `pyramidal-ecc` run over `frames`.
fn ecc_request_over(label: &str, frames: Vec<PathBuf>, policy: &str) -> FuseRequest {
    let mut explicit = ParamValues::new();
    explicit.insert(
        "reference-policy".to_string(),
        ParamValue::Enum(policy.to_string()),
    );
    let mut request = base_request(label, frames, ParamValues::new());
    request.align = Some(AlignRequest {
        algorithm: registry::find_align("pyramidal-ecc").expect("pyramidal-ecc is registered"),
        explicit,
        lax: true,
    });
    request.output = FuseOutput::Hold(scratch(&format!("{label}_hold")));
    request
}

fn run_observed(request: &FuseRequest, observer: &dyn StageObserver) -> FuseReport {
    completed(focusforge_core::pipeline::run(
        request,
        observer,
        JobControl::new(),
        None,
    ))
}

#[test]
fn preview_feed_delivers_aligned_frames() {
    for policy in ["anchor", "chain"] {
        let log = PreviewLog::new(true, false);
        let request = ecc_request(&format!("pf_aligned_{policy}"), 4, policy);
        let report = run_observed(&request, &log);
        let reference = report.align.as_ref().unwrap().alignment.reference;

        let aligned = log.aligned();
        assert!(!aligned.is_empty(), "{policy}: no aligned-frame preview");
        let (start, end) = (log.stage_at("align"), log.stage_at("fuse"));
        let events = log.events.lock().unwrap();
        for (at, event) in events.iter().enumerate() {
            if matches!(event, Event::Shown(_)) {
                assert!(start < at && at < end, "{policy}: preview outside align");
            }
        }
        for preview in &aligned {
            let PreviewKind::AlignedFrame { frame } = preview.kind else {
                unreachable!("filtered to aligned frames")
            };
            assert_ne!(frame, reference, "{policy}: the reference was previewed");
            assert!(preview.width.max(preview.height) <= 512);
            assert_eq!(preview.width, preview.height, "{policy}: aspect");
            assert_eq!(preview.extent, Rect::new(0, 0, 64, 64), "{policy}: extent");
        }
    }
}

#[test]
fn preview_feed_composite_grows_tile_by_tile() {
    for (tile_size, crop) in [(480u32, false), (448, true)] {
        // A slow delivery lets the job finish while the poll thread is inside
        // it, so only the closing flush can show the last tiles.
        let log = PreviewLog::new(false, true).slow(Duration::from_millis(400));
        let mut explicit = ParamValues::new();
        explicit.insert("levels".to_string(), ParamValue::Int(3));
        let mut request = base_request(&format!("pf_grow_{tile_size}"), mantis_frames(3), explicit);
        request.output = FuseOutput::Hold(scratch(&format!("pf_grow_{tile_size}_hold")));
        request.tile_size = Some(tile_size);
        request.crop = crop;
        let report = run_observed(&request, &log);

        let extent = report.crop.unwrap_or(Rect::new(0, 0, 512, 512));
        assert_eq!(report.crop.is_some(), crop);
        let composites = log.composites();
        assert!(!composites.is_empty(), "tile {tile_size}: no preview");
        let mut previous = 0;
        for preview in &composites {
            assert!(preview.covered >= previous, "coverage must never shrink");
            previous = preview.covered;
            assert_eq!(preview.extent, extent);
            assert_eq!(
                (preview.width, preview.height),
                (extent.width, extent.height)
            );
        }
        let last = composites.last().unwrap();
        assert_eq!(last.covered, (extent.width * extent.height) as usize);
        let seal = log.stage_at("seal");
        let events = log.events.lock().unwrap();
        let last_shown = events
            .iter()
            .rposition(|e| matches!(e, Event::Shown(_)))
            .unwrap();
        assert!(last_shown < seal, "the full image arrives before the seal");
    }
}

#[test]
fn preview_feed_is_throttled_to_the_poll() {
    let log = PreviewLog::new(true, true);
    let mut request = ecc_request_over("pf_throttle", mantis_frames(4), "anchor");
    request.tile_size = Some(256);
    request
        .explicit
        .insert("levels".to_string(), ParamValue::Int(3));
    run_observed(&request, &log);

    let (align_at, fuse_at) = (log.stage_at("align"), log.stage_at("fuse"));
    let events = log.events.lock().unwrap();
    let tick_threads: Vec<ThreadId> = events
        .iter()
        .filter_map(|e| match e {
            Event::Tick(id) => Some(*id),
            _ => None,
        })
        .collect();
    assert!(!tick_threads.is_empty());
    let shown: Vec<&Shown> = events
        .iter()
        .filter_map(|e| match e {
            Event::Shown(s) => Some(s),
            _ => None,
        })
        .collect();
    for s in &shown {
        assert!(tick_threads.contains(&s.thread), "not a poll thread");
        assert!(!s.thread_name.starts_with("focusforge-align"));
    }
    // Per stage: the polls deliver at most one image per kind each, plus the
    // one closing flush.
    let ticks = |from: usize, to: usize| {
        events[from..to]
            .iter()
            .filter(|e| matches!(e, Event::Tick(_)))
            .count()
    };
    let aligned = shown
        .iter()
        .filter(|s| matches!(s.kind, PreviewKind::AlignedFrame { .. }))
        .count();
    let composites = shown.len() - aligned;
    assert!(aligned <= ticks(align_at, fuse_at) + 1, "{aligned} aligned");
    assert!(
        composites <= ticks(fuse_at, events.len()) + 1,
        "{composites} composite"
    );
}

/// Overrides `preview` but never subscribes.
#[derive(Default)]
struct DeafSubscriber {
    calls: AtomicUsize,
}

impl StageObserver for DeafSubscriber {
    fn preview(&self, _preview: &StagePreview) {
        self.calls.fetch_add(1, Ordering::SeqCst);
    }
}

#[test]
fn preview_feed_absent_without_subscriber() {
    let observer = DeafSubscriber::default();
    let request = ecc_request("pf_absent", 3, "anchor");
    run_observed(&request, &observer);
    assert_eq!(observer.calls.load(Ordering::SeqCst), 0);
}

#[test]
fn preview_cost_is_reported_per_requested_kind() {
    let plain = run_observed(&ecc_request("pf_cost_plain", 3, "anchor"), &NoopObserver);
    assert_eq!(plain.preview_cost, PreviewCost::default());

    let log = PreviewLog::new(true, true);
    let report = run_observed(&ecc_request("pf_cost_sub", 3, "anchor"), &log);
    let cost = report.preview_cost;
    assert!(cost.composite > Duration::ZERO, "composite work is charged");
    assert!(
        cost.aligned_frame > Duration::ZERO,
        "aligned work is charged"
    );
    assert_eq!(cost.heat, Duration::ZERO, "heat was not requested");

    let heat = PreviewLog::heat_only();
    let report = run_observed(&ecc_request("pf_cost_heat", 3, "anchor"), &heat);
    assert!(report.preview_cost.heat > Duration::ZERO);
    assert_eq!(report.preview_cost.composite, Duration::ZERO);
}

fn mantis8_frames(count: usize) -> Vec<PathBuf> {
    let dir = common::fixtures_dir().join("mantis8-64").join("frames");
    let mut entries: Vec<PathBuf> = std::fs::read_dir(&dir)
        .expect("frames dir must exist")
        .flatten()
        .map(|e| e.path())
        .collect();
    entries.sort();
    entries.truncate(count);
    entries
}

#[test]
fn preview_feed_leaves_output_bit_identical() {
    let requests = |label: &str| {
        let aligned = ecc_request(&format!("{label}_16"), 3, "anchor");
        let mut eight = base_request(&format!("{label}_8"), mantis8_frames(3), ParamValues::new());
        eight.output = FuseOutput::Hold(scratch(&format!("{label}_8_hold")));
        [aligned, eight]
    };
    let plain = requests("pf_bits_plain");
    let subscribed = requests("pf_bits_sub");
    for (plain, subscribed) in plain.iter().zip(&subscribed) {
        let log = PreviewLog::new(true, true);
        let with = held_run_of(Box::new(run_observed(subscribed, &log)));
        let without = held_run_of(Box::new(run_observed(plain, &NoopObserver)));
        assert!(!log.composites().is_empty(), "the subscribed run previews");
        assert!(with.composite == without.composite, "composite differs");
        assert!(with.zmap == without.zmap, "Z-Map differs");
    }
}

#[test]
fn preview_feed_cached_and_resumed_runs() {
    // A cached alignment registers nothing, so nothing is previewed.
    let root = scratch("pf_cache_root");
    let cache = StageCache::open(&root.join("scratch")).expect("the stage cache opens");
    let cached = |label: &str, log: &PreviewLog| {
        let mut request = ecc_request(label, 3, "anchor");
        request.scratch_root = root.join("scratch");
        completed(focusforge_core::pipeline::run(
            &request,
            log,
            JobControl::new(),
            Some(&cache),
        ))
    };
    let first = PreviewLog::new(true, true);
    assert!(!cached("pf_cache_a", &first).align_cached);
    assert!(!first.aligned().is_empty());
    let second = PreviewLog::new(true, true);
    assert!(cached("pf_cache_b", &second).align_cached);
    assert!(
        second.aligned().is_empty(),
        "a cached alignment previews nothing"
    );
    assert!(!second.composites().is_empty());

    // A resumed fuse previews only the tiles it fuses itself, and an
    // alignment read back from the resume ledger previews no frames.
    for aligned in [false, true] {
        let label = format!("pf_resume_{aligned}");
        let mut request = if aligned {
            ecc_request_over(&label, mantis_frames(3), "anchor")
        } else {
            base_request(&label, mantis_frames(3), ParamValues::new())
        };
        request
            .explicit
            .insert("levels".to_string(), ParamValue::Int(3));
        request.tile_size = Some(256);
        request.max_host_memory = Some(1);
        request.poll = Duration::from_millis(1);
        request.output = FuseOutput::Hold(scratch(&format!("{label}_hold")));
        let control = JobControl::new();
        let outcome = focusforge_core::pipeline::run(
            &request,
            &CancelAfterFirstUnit(Arc::clone(&control)),
            control,
            None,
        )
        .expect("a cancel is not an error");
        assert!(matches!(outcome, FuseOutcome::Cancelled { .. }));
        request.resume = true;
        let log = PreviewLog::new(aligned, true);
        let report = run_observed(&request, &log);
        assert_eq!(
            report.align_source,
            if aligned { "resumed" } else { "skipped" },
            "aligned={aligned}"
        );
        assert!(
            log.aligned().is_empty(),
            "aligned={aligned}: a resumed alignment previews no frames"
        );
        let composites = log.composites();
        let last = composites.last().expect("the resumed run previews");
        assert!(last.covered > 0, "aligned={aligned}");
        assert!(
            last.covered < 512 * 512,
            "aligned={aligned}: tiles fused before the cancel must not appear"
        );
    }
}

#[test]
fn preview_feed_gpu_path() {
    for lost in [false, true] {
        let backend = || -> &'static dyn TileBackend {
            Box::leak(Box::new(CappedBackend {
                cap: u32::MAX,
                shortfall: None,
                asked: Mutex::new(Vec::new()),
                budget_params: Mutex::new(Vec::new()),
                fuse_params: Mutex::new(Vec::new()),
                lost,
            }))
        };
        let plain = held_run_observed("pf_gpu_plain", 256, 3, Some(backend()), &NoopObserver)
            .expect("an unsubscribed backend run");
        let log = PreviewLog::new(false, true);
        let run = held_run_observed("pf_gpu_sub", 256, 3, Some(backend()), &log)
            .expect("a subscribed backend run");
        assert!(run.composite == plain.composite, "lost={lost}: composite");
        assert!(run.zmap == plain.zmap, "lost={lost}: Z-Map");
        let last = log.composites().pop().expect("the backend path previews");
        assert_eq!(last.covered, 512 * 512, "lost={lost}");
    }
}

#[test]
fn preview_feed_subscribes_per_kind() {
    let only_composite = PreviewLog::new(false, true);
    run_observed(&ecc_request("pf_kind_c", 3, "anchor"), &only_composite);
    assert!(only_composite.aligned().is_empty());
    assert!(!only_composite.composites().is_empty());

    let only_aligned = PreviewLog::new(true, false);
    run_observed(&ecc_request("pf_kind_a", 3, "anchor"), &only_aligned);
    assert!(only_aligned.composites().is_empty());
    assert!(!only_aligned.aligned().is_empty());
}

const STACK_ALGORITHMS: [&str; 3] = ["laplacian", "depth-map", "weighted-average"];

/// A held run over three mantis frames with `algorithm`, observed by `observer`.
fn heat_run(
    label: &str,
    algorithm: &str,
    tile_size: u32,
    crop: bool,
    observer: &dyn StageObserver,
) -> FuseReport {
    let mut explicit = ParamValues::new();
    if algorithm == "laplacian" {
        explicit.insert("levels".to_string(), ParamValue::Int(3));
    }
    let mut request = base_request(label, mantis_frames(3), explicit);
    request.algorithm = registry::find_stack(algorithm).expect("a registered algorithm");
    request.output = FuseOutput::Hold(scratch(&format!("{label}_hold")));
    request.tile_size = Some(tile_size);
    request.crop = crop;
    run_observed(&request, observer)
}

#[test]
fn sharpness_heatmap_covers_every_tile() {
    for algorithm in STACK_ALGORITHMS {
        for (tile_size, crop) in [(256u32, false), (448, true)] {
            let label = format!("hm_cover_{algorithm}_{tile_size}");
            let log = PreviewLog::new(false, true).with_heat();
            let report = heat_run(&label, algorithm, tile_size, crop, &log);
            let context = format!("{algorithm} tile {tile_size} crop {crop}");

            assert!(report.tiles >= 2, "{context}: {} tiles", report.tiles);
            let (heats, composites) = (log.heats(), log.composites());
            assert!(!heats.is_empty(), "{context}: no heat preview");
            let mut previous = 0;
            for heat in &heats {
                assert!(heat.covered >= previous, "{context}: coverage shrank");
                previous = heat.covered;
                assert_eq!(heat.extent, composites[0].extent, "{context}: extent");
                assert_eq!(
                    (heat.width, heat.height),
                    (composites[0].width, composites[0].height),
                    "{context}: size"
                );
            }
            let last = heats.last().unwrap();
            assert_eq!(
                last.covered,
                (last.width * last.height) as usize,
                "{context}"
            );
            let events = log.events.lock().unwrap();
            let last_shown = events
                .iter()
                .rposition(|e| matches!(e, Event::Shown(s) if s.kind == PreviewKind::Heat))
                .unwrap();
            drop(events);
            assert!(
                last_shown < log.stage_at("seal"),
                "{context}: arrives before the seal"
            );
            if algorithm == "laplacian" {
                assert_previews_carry_one_tile_grid(&log, &context);
            }
        }
    }
}

/// Every heat and composite preview `log` saw carries one tile grid that
/// partitions its output extent into several tiles.
fn assert_previews_carry_one_tile_grid(log: &PreviewLog, context: &str) {
    let shown: Vec<Shown> = log.heats().into_iter().chain(log.composites()).collect();
    assert!(!shown.is_empty(), "tile grid, {context}: no preview");
    for preview in &shown {
        let (w, h) = (preview.extent.width, preview.extent.height);
        assert!(
            preview.tiles.len() > 1,
            "tile grid, {context}: {} tiles",
            preview.tiles.len()
        );
        let mut painted = vec![0u8; w as usize * h as usize];
        for tile in preview.tiles.iter() {
            assert!(tile.x + tile.width <= w && tile.y + tile.height <= h);
            for y in tile.y..tile.y + tile.height {
                for x in tile.x..tile.x + tile.width {
                    painted[(y * w + x) as usize] += 1;
                }
            }
        }
        assert!(
            painted.iter().all(|&n| n == 1),
            "tile grid, {context}: the tiles do not partition the output extent"
        );
        assert_eq!(
            preview.tiles, shown[0].tiles,
            "tile grid, {context}: one grid per run"
        );
    }
}

/// The tile grid at 256 px with the crop on; `sharpness_heatmap_covers_every_tile`
/// checks it uncropped at 256 px and cropped at 448 px.
#[test]
fn composite_preview_carries_the_tile_grid() {
    let log = PreviewLog::new(false, true).with_heat();
    heat_run("grid_256_true", "laplacian", 256, true, &log);
    assert_previews_carry_one_tile_grid(&log, "laplacian tile 256 crop true");
}

#[test]
fn sharpness_heatmap_scale_is_run_wide() {
    for algorithm in STACK_ALGORITHMS {
        let last_heat = |tile_size: u32| {
            let log = PreviewLog::heat_only();
            let label = format!("hm_scale_{algorithm}_{tile_size}");
            heat_run(&label, algorithm, tile_size, false, &log);
            log.heats().pop().expect("a heat preview").rgba
        };
        let whole = last_heat(512);
        assert!(
            whole.chunks_exact(4).any(|p| p[0] > 0),
            "{algorithm}: all cold"
        );
        for tile_size in [256, 480] {
            assert!(
                last_heat(tile_size) == whole,
                "{algorithm}: tile {tile_size} differs from one 512 tile"
            );
        }
    }
}

#[test]
fn sharpness_heatmap_absent_for_algorithm_without_plane() {
    let all = PreviewLog::new(true, true).with_heat();
    let mut request = base_request("hm_absent", mantis_frames(3), ParamValues::new());
    request.algorithm = registry::find_stack("dummy-stack").expect("dummy-stack is registered");
    request.output = FuseOutput::Hold(scratch("hm_absent_hold"));
    run_observed(&request, &all);

    let calls = all.unavailable();
    assert_eq!(calls.len(), 1, "one call");
    let heat_only = PreviewKinds {
        heat: true,
        ..PreviewKinds::default()
    };
    assert_eq!(calls[0].1, heat_only);
    assert!(all.stage_at("fuse") < calls[0].0);
    assert!(calls[0].0 < all.first_composite_at());
    assert!(all.heats().is_empty(), "no heat without a plane");
    assert!(!all.composites().is_empty(), "the composite still grows");

    let no_heat = PreviewLog::new(true, true);
    request.output = FuseOutput::Hold(scratch("hm_absent_off_hold"));
    run_observed(&request, &no_heat);
    assert!(no_heat.unavailable().is_empty(), "heat was not asked for");

    let supported = PreviewLog::heat_only();
    heat_run("hm_absent_supported", "laplacian", 448, false, &supported);
    assert!(
        supported.unavailable().is_empty(),
        "laplacian supplies heat"
    );
}

#[test]
fn sharpness_heatmap_output_identical_with_and_without_subscriber() {
    use focusforge_core::display::PreviewFeed;

    let heat_only = PreviewKinds {
        heat: true,
        ..PreviewKinds::default()
    };
    assert!(PreviewFeed::new(heat_only, (64, 64)).is_some());
    assert!(PreviewFeed::new(PreviewKinds::default(), (64, 64)).is_none());

    for algorithm in STACK_ALGORITHMS {
        let run = |label: &str, observer: &dyn StageObserver| {
            held_run_of(Box::new(heat_run(
                &format!("hm_bits_{algorithm}_{label}"),
                algorithm,
                256,
                false,
                observer,
            )))
        };
        let plain = run("plain", &NoopObserver);
        let without_heat = run("no_heat", &PreviewLog::new(true, true));
        let log = PreviewLog::new(true, true).with_heat();
        let with_heat = run("heat", &log);
        assert!(!log.heats().is_empty(), "{algorithm}: heat was delivered");
        for (label, other) in [("without heat", &without_heat), ("with heat", &with_heat)] {
            assert!(
                other.composite == plain.composite,
                "{algorithm} {label}: composite"
            );
            assert!(other.zmap == plain.zmap, "{algorithm} {label}: Z-Map");
        }

        let only_heat = PreviewLog::heat_only();
        run("heat_only", &only_heat);
        assert!(!only_heat.heats().is_empty());
        assert!(only_heat.composites().is_empty(), "{algorithm}: per-kind");
    }
}

/// `count` 12-bit DNG frames of `width` x `height` under `dir`, each sharp in
/// its own vertical band and bright enough that the as-shot white balance
/// lifts the red channel past white.
fn raw_frames(dir: &Path, count: usize, width: u32, height: u32) -> Vec<PathBuf> {
    (0..count)
        .map(|frame| {
            let samples = (0..width * height)
                .map(|i| {
                    let (x, y) = (i % width, i / width);
                    let band = (x as usize * count / width as usize).min(count - 1);
                    let amplitude = if band == frame { 380 } else { 50 };
                    let checker = if (x / 2 + y / 2) % 2 == 0 {
                        0
                    } else {
                        amplitude
                    };
                    (2_700 + frame as u32 * 40 + checker) as u16
                })
                .collect();
            let mut spec = DngSpec::new(12, 64, 4095, [0, 1, 1, 2], samples);
            spec.width = width;
            spec.height = height;
            spec.as_shot_neutral = Some([0.5, 1.0, 0.625]);
            let written = write_dng(&spec, false);
            let path = dir.join(format!("{frame:02}.dng"));
            std::fs::copy(written.path(), &path).expect("the DNG frame copies");
            path
        })
        .collect()
}

#[test]
fn raw_scheduler_full_budget_after_develop() {
    let frames = raw_frames(&scratch("raw_full_budget_frames"), 2, 64, 64);
    let reservation = 64 * 64 * 30 + std::fs::metadata(&frames[0]).expect("frame size").len();
    let cap = 2 * reservation;
    let mut request = base_request("raw_full_budget", frames, ParamValues::new());
    request.output = FuseOutput::Hold(scratch("raw_full_budget_hold"));
    request.max_host_memory = Some(cap);
    let FuseOutcome::Completed(report) =
        focusforge_core::pipeline::run(&request, &NoopObserver, JobControl::new(), None)
            .expect("the capped RAW run completes")
    else {
        panic!("the run must complete");
    };
    assert_eq!(report.max_bytes_in_flight, cap);
}

#[test]
fn raw_run_previews_its_f32_composite_and_heat() {
    let frames = raw_frames(&scratch("raw_preview_frames"), 3, 320, 256);
    let mut explicit = ParamValues::new();
    explicit.insert("levels".to_string(), ParamValue::Int(2));
    let mut request = base_request("raw_preview", frames, explicit);
    request.output = FuseOutput::Hold(scratch("raw_preview_hold"));
    request.tile_size = Some(128);
    let log = PreviewLog::new(false, true).with_heat();
    let report = run_observed(&request, &log);

    let FuseProduct::Held(held) = &report.product else {
        panic!("a held run");
    };
    assert_eq!(
        focusforge_core::io::TiffStack::open_staged(&held.composite)
            .expect("the held composite opens")
            .sample_format(),
        SampleFormat::F32,
        "a RAW stack fuses into an f32 composite"
    );
    assert!(report.tiles >= 2, "{} tiles", report.tiles);
    assert!(log.unavailable().is_empty(), "every kind is delivered");

    for (kind, shown) in [("composite", log.composites()), ("heat", log.heats())] {
        let last = shown.last().unwrap_or_else(|| panic!("no {kind} preview"));
        assert_eq!(
            last.covered,
            (last.width * last.height) as usize,
            "the last {kind} preview covers the whole extent"
        );
        assert!(
            last.rgba.chunks_exact(4).any(|p| p[..3] != [0, 0, 0]),
            "the {kind} preview is not black"
        );
        assert!(last.tiles.len() >= 2, "the {kind} preview carries the grid");
    }
}

#[test]
fn sharpness_heatmap_backend_path() {
    let cpu = PreviewLog::heat_only();
    held_run_observed("hm_backend_cpu", 256, 3, None, &cpu).expect("a plain CPU run");
    let expected = cpu.heats().pop().expect("the CPU path previews heat");
    assert_eq!(expected.covered, 512 * 512);

    for lost in [false, true] {
        let backend: &'static dyn TileBackend = Box::leak(Box::new(CappedBackend {
            cap: u32::MAX,
            shortfall: None,
            asked: Mutex::new(Vec::new()),
            budget_params: Mutex::new(Vec::new()),
            fuse_params: Mutex::new(Vec::new()),
            lost,
        }));
        let log = PreviewLog::heat_only();
        held_run_observed(&format!("hm_backend_{lost}"), 256, 3, Some(backend), &log)
            .expect("a subscribed backend run");
        let last = log.heats().pop().expect("the backend path previews heat");
        assert_eq!(last.covered, 512 * 512, "lost={lost}");
        assert!(
            last.rgba == expected.rgba,
            "lost={lost}: differs from the CPU run"
        );
    }
}

/// Logs what a run says about its brightness estimate: the Prepare
/// announcement and the notices.
#[derive(Default)]
struct EstimateLog {
    announced: Mutex<Option<(usize, usize, PrepareSource)>>,
    notices: Mutex<Vec<String>>,
    frame_notices: Mutex<Vec<(usize, String)>>,
}

impl StageObserver for EstimateLog {
    fn stage(&self, stage: RunStage) {
        if let RunStage::Prepare {
            frames,
            units,
            source,
        } = stage
        {
            *self.announced.lock().unwrap() = Some((frames, units, source));
        }
    }

    fn notice(&self, message: &str) {
        self.notices.lock().unwrap().push(message.to_string());
    }

    fn frame_notice(&self, frame: usize, message: &str) {
        self.frame_notices
            .lock()
            .unwrap()
            .push((frame, message.to_string()));
    }
}

impl EstimateLog {
    fn announced(&self) -> (usize, usize, PrepareSource) {
        self.announced
            .lock()
            .unwrap()
            .expect("the Prepare stage is announced")
    }

    fn warnings(&self) -> Vec<String> {
        let notices = self.notices.lock().unwrap();
        notices
            .iter()
            .filter(|n| n.starts_with("warning:"))
            .cloned()
            .collect()
    }
}

/// A held request over `frames` with `dummy-align` and equalization on, the
/// stage cache under `root` when `cache` is on and off otherwise.
fn estimate_request(
    label: &str,
    frames: &[PathBuf],
    root: &Path,
    equalize: Option<EqualizeSettings>,
    cache: bool,
) -> FuseRequest {
    let mut request = base_request(label, frames.to_vec(), ParamValues::new());
    request.scratch_root = root.join("scratch");
    request.align = Some(dummy_align_request());
    request.equalize = equalize;
    request.cache = cache;
    request.output = FuseOutput::Hold(root.join(label));
    request
}

/// One [`estimate_request`] run fused by `algorithm`, for callers that read
/// only the report.
fn estimate_run(
    label: &str,
    frames: &[PathBuf],
    root: &Path,
    equalize: Option<EqualizeSettings>,
    cache: Option<&StageCache>,
    observer: &dyn StageObserver,
    algorithm: &str,
) -> FuseReport {
    let mut request = estimate_request(label, frames, root, equalize, cache.is_some());
    request.algorithm = registry::find_stack(algorithm).expect("a registered algorithm");
    completed(focusforge_core::pipeline::run(
        &request,
        observer,
        JobControl::new(),
        cache,
    ))
}

/// One laplacian [`estimate_request`] run under `control`, which keeps the
/// run's progress tally. Returns the report with the composite's bytes.
fn estimate_run_controlled(
    label: &str,
    frames: &[PathBuf],
    root: &Path,
    equalize: Option<EqualizeSettings>,
    cache: Option<&StageCache>,
    observer: &dyn StageObserver,
    control: Arc<JobControl>,
) -> (FuseReport, Vec<u8>) {
    let request = estimate_request(label, frames, root, equalize, cache.is_some());
    let report = completed(focusforge_core::pipeline::run(
        &request, observer, control, cache,
    ));
    let FuseProduct::Held(held) = &report.product else {
        panic!("a hold request must report a held checkpoint");
    };
    let composite = std::fs::read(&held.composite).expect("composite must be readable");
    (report, composite)
}

#[test]
fn equalization_estimate_is_reused_bit_identical() {
    let frames = brightness_stack("eq_reuse", 3, &[0.6, 1.0, 1.55]);
    let root = scratch("eq_reuse_root");
    let cache = StageCache::open(&root.join("scratch")).expect("the stage cache opens");
    let settings = eq_settings(1.25, 0.0);

    let first_log = EstimateLog::default();
    let first_control = JobControl::new();
    let (first, first_composite) = estimate_run_controlled(
        "eq_reuse_1",
        &frames,
        &root,
        settings,
        Some(&cache),
        &first_log,
        Arc::clone(&first_control),
    );
    let second_log = EstimateLog::default();
    let second_control = JobControl::new();
    let (second, second_composite) = estimate_run_controlled(
        "eq_reuse_2",
        &frames,
        &root,
        settings,
        Some(&cache),
        &second_log,
        Arc::clone(&second_control),
    );

    assert!(!first.equalization_cached, "the first run estimates");
    assert!(
        second.equalization_cached,
        "the re-run takes the cached estimate"
    );
    assert!(!first.align_cached && second.align_cached);

    let first_report = first
        .equalization
        .as_ref()
        .expect("an equalized run reports");
    let second_report = second
        .equalization
        .as_ref()
        .expect("an equalized run reports");
    assert_eq!(
        common::equalization_bits(second_report),
        common::equalization_bits(first_report)
    );
    assert!(
        first_report.frames.iter().any(|f| f.clamped),
        "the stack must exercise the clamp"
    );
    assert_eq!(
        second_report.recorded(),
        first_report.recorded(),
        "the recorded gains match"
    );
    assert!(
        second_composite == first_composite,
        "the composite is unchanged"
    );

    let first_frame_notices = first_log.frame_notices.lock().unwrap();
    assert!(!first_frame_notices.is_empty());
    assert_eq!(
        *second_log.frame_notices.lock().unwrap(),
        *first_frame_notices
    );

    let (frames_n, first_units, first_source) = first_log.announced();
    assert_eq!((frames_n, first_source), (3, PrepareSource::Computed));
    assert!(first_units > 0);
    assert!(first_control.progress().prepare_total > 0);
    assert_eq!(second_log.announced(), (3, 0, PrepareSource::Cached));
    assert_eq!(
        second_control.progress().prepare_total,
        0,
        "a hit opens no Prepare tally, so no tick can carry a total"
    );
}

#[test]
fn a_corrupt_equalization_entry_falls_back_to_a_fresh_estimate() {
    let frames = brightness_stack("eq_corrupt", 3, &[0.6, 1.0, 1.55]);
    let root = scratch("eq_corrupt_root");
    let scratch_base = root.join("scratch");
    let cache = StageCache::open(&scratch_base).expect("the stage cache opens");
    let settings = eq_settings(1.25, 0.0);

    let uncached = estimate_run(
        "eq_corrupt_ref",
        &frames,
        &root,
        settings,
        None,
        &NoopObserver,
        "dummy-stack",
    );
    let expected = common::equalization_bits(uncached.equalization.as_ref().unwrap());

    let seed = estimate_run(
        "eq_corrupt_seed",
        &frames,
        &root,
        settings,
        Some(&cache),
        &NoopObserver,
        "dummy-stack",
    );
    assert!(!seed.equalization_cached);
    let equalize_dir = scratch_base.join("stage-cache/equalize");
    let entries: Vec<PathBuf> = std::fs::read_dir(&equalize_dir)
        .expect("the first run writes an entry")
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(entries.len(), 1);
    let entry = &entries[0];
    let intact = std::fs::read(entry).unwrap();
    let align_entry = std::fs::read_dir(scratch_base.join("stage-cache/align"))
        .unwrap()
        .next()
        .expect("the first run wrote an align entry")
        .unwrap()
        .path();

    let mut broken: Vec<(&str, Vec<u8>)> = vec![
        ("truncated", intact[..intact.len() / 2].to_vec()),
        (
            "an align entry's bytes",
            std::fs::read(&align_entry).unwrap(),
        ),
        ("empty", Vec::new()),
    ];
    for (what, bytes) in broken.drain(..) {
        std::fs::write(entry, bytes).unwrap();
        let log = EstimateLog::default();
        let run = estimate_run(
            "eq_corrupt_run",
            &frames,
            &root,
            settings,
            Some(&cache),
            &log,
            "dummy-stack",
        );
        assert!(!run.equalization_cached, "{what}: a miss");
        assert_eq!(
            common::equalization_bits(run.equalization.as_ref().unwrap()),
            expected,
            "{what}: the fresh estimate equals an uncached run's"
        );
        assert_eq!(log.announced().2, PrepareSource::Computed, "{what}");
        assert_eq!(
            std::fs::read(entry).unwrap(),
            intact,
            "{what}: the miss rewrites the entry"
        );
    }

    std::fs::remove_dir_all(&equalize_dir).unwrap();
    std::fs::write(&equalize_dir, b"not a directory").unwrap();
    let log = EstimateLog::default();
    let run = estimate_run(
        "eq_corrupt_blocked",
        &frames,
        &root,
        settings,
        Some(&cache),
        &log,
        "dummy-stack",
    );
    assert!(!run.equalization_cached);
    assert_eq!(
        common::equalization_bits(run.equalization.as_ref().unwrap()),
        expected
    );
    let warnings = log.warnings();
    assert_eq!(
        warnings.len(),
        1,
        "one warning, no failed run: {warnings:?}"
    );
}

#[test]
fn raw_equalization_bypasses_the_estimate_cache() {
    let frames = raw_frames(&scratch("raw_eq_cache_frames"), 3, 64, 64);
    let root = scratch("raw_eq_cache_root");
    let scratch_base = root.join("scratch");
    let cache = StageCache::open(&scratch_base).expect("the stage cache opens");
    let settings = eq_settings(2.0, 0.0);

    let uncached = estimate_run(
        "raw_eq_ref",
        &frames,
        &root,
        settings,
        None,
        &NoopObserver,
        "laplacian",
    );
    let expected = uncached
        .equalization
        .as_ref()
        .expect("a RAW stack reports")
        .recorded();

    for run_index in 0..2 {
        let log = EstimateLog::default();
        let run = estimate_run(
            &format!("raw_eq_run_{run_index}"),
            &frames,
            &root,
            settings,
            Some(&cache),
            &log,
            "laplacian",
        );
        assert!(!run.equalization_cached, "run {run_index}");
        assert_eq!(
            log.announced(),
            (3, 3, PrepareSource::Computed),
            "run {run_index}: one unit per frame, computed"
        );
        assert_eq!(run.equalization.as_ref().unwrap().recorded(), expected);
        assert!(
            std::fs::read_dir(scratch_base.join("stage-cache/equalize")).is_err(),
            "run {run_index}: no entry directory for a RAW stack"
        );
    }
}

/// A grey 8-bit PNG of `size` pixels, white except the `black` positions.
fn write_defect_png(path: &Path, size: (u32, u32), black: &[(u32, u32)]) {
    let mut pixels = vec![255u8; size.0 as usize * size.1 as usize];
    for &(x, y) in black {
        pixels[y as usize * size.0 as usize + x as usize] = 0;
    }
    let mut encoder = png::Encoder::new(
        std::io::BufWriter::new(std::fs::File::create(path).expect("the mask file is creatable")),
        size.0,
        size.1,
    );
    encoder.set_color(png::ColorType::Grayscale);
    encoder.set_depth(png::BitDepth::Eight);
    encoder
        .write_header()
        .and_then(|mut writer| writer.write_image_data(&pixels))
        .expect("the mask file is writable");
}

fn defect_request(
    label: &str,
    frames: &[PathBuf],
    root: &Path,
    defects: Option<DefectSettings>,
) -> FuseRequest {
    let mut request = base_request(label, frames.to_vec(), ParamValues::new());
    request.scratch_root = root.join("scratch");
    request.align = Some(dummy_align_request());
    request.output = FuseOutput::Hold(root.join(label));
    request.defects = defects;
    request
}

fn defect_run(
    label: &str,
    frames: &[PathBuf],
    root: &Path,
    defects: Option<DefectSettings>,
    observer: &dyn StageObserver,
    cache: Option<&StageCache>,
) -> Result<Box<FuseReport>, PipelineError> {
    let request = defect_request(label, frames, root, defects);
    match focusforge_core::pipeline::run(&request, observer, JobControl::new(), cache)? {
        FuseOutcome::Completed(report) => Ok(report),
        FuseOutcome::Cancelled { .. } => panic!("the run was not cancelled"),
    }
}

fn composite_bytes(report: &FuseReport) -> Vec<u8> {
    let FuseProduct::Held(held) = &report.product else {
        panic!("a held run");
    };
    std::fs::read(&held.composite).expect("the composite is readable")
}

/// Records the sources of every Prepare stage announced.
#[derive(Default)]
struct PrepareSources(Mutex<Vec<PrepareSource>>);

impl StageObserver for PrepareSources {
    fn stage(&self, stage: RunStage) {
        if let RunStage::Prepare { source, .. } = stage {
            self.0.lock().expect("no panic while logging").push(source);
        }
    }
}

#[test]
fn defect_repair_counts_the_union_of_both_sources() {
    let dir = common::fixtures_dir().join("mantis-512-hot-pixels");
    let mut frames: Vec<PathBuf> = std::fs::read_dir(dir.join("frames"))
        .expect("the frames directory exists")
        .map(|entry| entry.expect("a directory entry").path())
        .collect();
    frames.sort();
    let mask_file = dir.join("defect-mask.tif");
    let budget = focusforge_core::tile::HostBudget::explicit(1 << 30);
    let size = (512, 512);

    let set = focusforge_core::io::open_frame_set(&frames, budget).expect("the frames open");
    let mut union = focusforge_core::hot_pixels::detect(
        set.reader.as_ref(),
        frames.len(),
        size,
        3,
        7.0,
        2,
        &AtomicUsize::new(0),
        &|| false,
    )
    .expect("detection runs");
    let detected = union.count();
    let file = focusforge_core::defect_mask::load(&mask_file, size, 2, budget)
        .expect("the mask file loads");
    union.union_with(&file);
    assert!(detected > 0 && file.count() > 0 && union.count() > detected);

    let root = scratch("defect_union");
    let sources = PrepareSources::default();
    let settings = DefectSettings {
        hot_pixel_threshold: Some(7.0),
        mask: Some(mask_file),
        grow_radius: 2,
    };
    let report = defect_run("on", &frames, &root, Some(settings), &sources, None)
        .expect("the run completes");
    assert_eq!(
        report.defects,
        Some(DefectReport {
            repaired: union.count(),
            detected: Some(detected),
            file: Some(file.count()),
        })
    );
    assert_eq!(
        *sources.0.lock().unwrap(),
        [PrepareSource::HotPixels],
        "detection is its own Prepare stage"
    );

    let off =
        defect_run("off", &frames, &root, None, &NoopObserver, None).expect("the run completes");
    assert_eq!(off.defects, None);
    assert_ne!(composite_bytes(&report), composite_bytes(&off));
}

/// Side of the square synthetic Bayer frames the demosaic-spread tests use.
const SPREAD_SIZE: u32 = 96;
/// One red, one green and one blue photosite, at least 24 px from each other
/// and from the frame edges.
const HOT_SITES: [(u32, u32); 3] = [(24, 24), (72, 25), (47, 71)];
/// Reach, in pixels, of the window around a hot site that the spread tests
/// compare against the clean develop.
const SPREAD_WINDOW: i64 = 8;

/// Three identical 12-bit Bayer DNG frames of a gentle gradient; the hot set
/// lifts every `HOT_SITES` photosite well above the scene and below white.
fn spread_frames(hot: bool, monochrome: bool) -> Vec<tempfile::NamedTempFile> {
    let mut samples: Vec<u16> = (0..SPREAD_SIZE * SPREAD_SIZE)
        .map(|i| 1_500 + (i % SPREAD_SIZE) as u16 * 3 + (i / SPREAD_SIZE) as u16 * 2)
        .collect();
    if hot {
        for (x, y) in HOT_SITES {
            samples[(y * SPREAD_SIZE + x) as usize] = 4_080;
        }
    }
    (0..3)
        .map(|_| {
            let mut spec = DngSpec::new(12, 64, 4095, [0, 1, 1, 2], samples.clone());
            spec.width = SPREAD_SIZE;
            spec.height = SPREAD_SIZE;
            spec.monochrome = monochrome;
            write_dng(&spec, false)
        })
        .collect()
}

fn spread_paths(frames: &[tempfile::NamedTempFile]) -> Vec<PathBuf> {
    frames.iter().map(|f| f.path().to_path_buf()).collect()
}

fn held_samples(report: &FuseReport) -> Vec<f32> {
    let FuseProduct::Held(held) = &report.product else {
        panic!("a held run");
    };
    common::read_f32(&held.composite)
}

/// Offsets from a hot site, within `SPREAD_WINDOW`, where `run` differs from
/// `clean` by more than `tolerance` in any channel; sorted, without repeats.
fn deviating_offsets(clean: &[f32], run: &[f32], spp: usize, tolerance: f32) -> Vec<(i64, i64)> {
    let mut offsets = std::collections::BTreeSet::new();
    for (sx, sy) in HOT_SITES {
        for dy in -SPREAD_WINDOW..=SPREAD_WINDOW {
            for dx in -SPREAD_WINDOW..=SPREAD_WINDOW {
                let at = ((sy as i64 + dy) * SPREAD_SIZE as i64 + sx as i64 + dx) as usize * spp;
                if (0..spp).any(|c| (run[at + c] - clean[at + c]).abs() > tolerance) {
                    offsets.insert((dx, dy));
                }
            }
        }
    }
    offsets.into_iter().collect()
}

/// Frame 0 of `paths` developed, as `f32` samples.
fn developed_frame(paths: &[PathBuf]) -> Vec<f32> {
    let budget = focusforge_core::tile::HostBudget::explicit(1 << 30);
    let set = focusforge_core::io::open_frame_set(paths, budget).expect("the frames open");
    let mut samples = vec![0f32; (SPREAD_SIZE * SPREAD_SIZE * 3) as usize];
    let rect = Rect::new(0, 0, SPREAD_SIZE, SPREAD_SIZE);
    set.reader
        .read(ReadReq::plain(0, rect), ReadBuf::F32(&mut samples))
        .expect("the frame develops");
    samples
}

/// The ungrown hot-pixel detection over `paths`, as the `hot-pixels` command
/// runs it.
fn detected_in(paths: &[PathBuf]) -> DefectMask {
    let budget = focusforge_core::tile::HostBudget::explicit(1 << 30);
    let set = focusforge_core::io::open_frame_set(paths, budget).expect("the frames open");
    set.reader
        .develop_once(
            Path::new("."),
            focusforge_core::io::DevelopStore::Memory,
            budget,
            2,
            &|| false,
            &AtomicUsize::new(0),
        )
        .expect("the frames develop");
    focusforge_core::hot_pixels::detect(
        set.reader.as_ref(),
        paths.len(),
        (SPREAD_SIZE, SPREAD_SIZE),
        3,
        7.0,
        2,
        &AtomicUsize::new(0),
        &|| false,
    )
    .expect("detection runs")
}

#[test]
fn raw_stack_repairs_the_demosaic_spread_of_hot_photosites() {
    let root = scratch("raw_demosaic_spread");
    let clean_frames = spread_frames(false, false);
    let hot_frames = spread_frames(true, false);
    let (clean_paths, hot_paths) = (spread_paths(&clean_frames), spread_paths(&hot_frames));
    let on = Some(DefectSettings {
        hot_pixel_threshold: Some(7.0),
        mask: None,
        grow_radius: 0,
    });

    // What demosaicing makes of a hot photosite, measured on the developed
    // frame itself: the fusion of identical frames smears it further.
    let (clean_frame, hot_frame) = (developed_frame(&clean_paths), developed_frame(&hot_paths));
    let level = clean_frame.iter().sum::<f32>() / clean_frame.len() as f32;
    let tolerance = 0.005 * level;
    let footprint = deviating_offsets(&clean_frame, &hot_frame, 3, tolerance);
    assert!(
        footprint.iter().any(|&offset| offset != (0, 0)),
        "a hot photosite spreads past itself: {footprint:?}"
    );
    let reach_squared = footprint
        .iter()
        .map(|&(dx, dy)| dx * dx + dy * dy)
        .max()
        .expect("the footprint is not empty");
    let reach = (0..).find(|r: &i64| r * r >= reach_squared).unwrap();
    assert_eq!(reach, i64::from(DEMOSAIC_REACH), "{footprint:?}");

    let hot_on = defect_run("hot-on", &hot_paths, &root, on, &NoopObserver, None)
        .expect("the repaired run completes");
    let found = detected_in(&hot_paths);
    for (x, y) in HOT_SITES {
        assert!(found.contains(x, y), "the hot site ({x}, {y}) is detected");
    }
    let grown = found.grow(DEMOSAIC_REACH).count();
    assert!(grown > found.count());
    assert_eq!(
        hot_on.defects,
        Some(DefectReport {
            repaired: grown,
            detected: Some(grown),
            file: None,
        })
    );
}

/// Per `HOT_SITES` site, the offset within `SPREAD_WINDOW` at which `run`
/// deviates most from `clean` in any channel; the first such offset in row
/// order on a tie.
fn peak_offsets(clean: &[f32], run: &[f32]) -> Vec<(i64, i64)> {
    HOT_SITES
        .iter()
        .map(|&(sx, sy)| {
            let mut peak = (-1.0f32, (0, 0));
            for dy in -SPREAD_WINDOW..=SPREAD_WINDOW {
                for dx in -SPREAD_WINDOW..=SPREAD_WINDOW {
                    let at = ((sy as i64 + dy) * SPREAD_SIZE as i64 + sx as i64 + dx) as usize * 3;
                    let deviation = (0..3)
                        .map(|c| (run[at + c] - clean[at + c]).abs())
                        .fold(0.0, f32::max);
                    if deviation > peak.0 {
                        peak = (deviation, (dx, dy));
                    }
                }
            }
            peak.1
        })
        .collect()
}

/// The Chebyshev radius around a hot site that covers every pixel (within
/// `SPREAD_WINDOW`) where `run` differs from `clean` by more than `tolerance`
/// in any channel, and how many such pixels there are over all sites.
fn smear(clean: &[f32], run: &[f32], tolerance: f32) -> (i64, usize) {
    let (mut radius, mut pixels) = (0, 0);
    for (sx, sy) in HOT_SITES {
        for dy in -SPREAD_WINDOW..=SPREAD_WINDOW {
            for dx in -SPREAD_WINDOW..=SPREAD_WINDOW {
                let at = ((sy as i64 + dy) * SPREAD_SIZE as i64 + sx as i64 + dx) as usize * 3;
                if (0..3).any(|c| (run[at + c] - clean[at + c]).abs() > tolerance) {
                    radius = radius.max(dx.abs().max(dy.abs()));
                    pixels += 1;
                }
            }
        }
    }
    (radius, pixels)
}

#[test]
fn a_hot_photosite_keeps_its_position_through_develop_detection_and_fusion() {
    let root = scratch("raw_hot_photosite_position");
    let clean_frames = spread_frames(false, false);
    let hot_frames = spread_frames(true, false);
    let (clean_paths, hot_paths) = (spread_paths(&clean_frames), spread_paths(&hot_frames));
    let at_site = vec![(0, 0); HOT_SITES.len()];

    let (clean_frame, hot_frame) = (developed_frame(&clean_paths), developed_frame(&hot_paths));
    let level = clean_frame.iter().sum::<f32>() / clean_frame.len() as f32;
    assert_eq!(
        peak_offsets(&clean_frame, &hot_frame),
        at_site,
        "the developed frame peaks at each hot photosite"
    );

    let found = detected_in(&hot_paths);
    for (x, y) in HOT_SITES {
        assert!(found.contains(x, y), "the hot site ({x}, {y}) is detected");
    }
    for (x, y) in found.positions() {
        let reach = HOT_SITES
            .iter()
            .map(|&(sx, sy)| x.abs_diff(sx).max(y.abs_diff(sy)))
            .min()
            .expect("there are hot sites");
        assert!(
            reach <= DEMOSAIC_REACH,
            "({x}, {y}) is detected {reach} px from the nearest hot site"
        );
    }

    for name in ["weighted-average", "depth-map", "laplacian"] {
        let run = |label: &str, frames: &[PathBuf], repair: bool| {
            let mut request = defect_request(
                &format!("{name}-{label}"),
                frames,
                &root,
                repair.then_some(DefectSettings {
                    hot_pixel_threshold: Some(7.0),
                    mask: None,
                    grow_radius: 0,
                }),
            );
            request.algorithm = registry::find_stack(name).expect("the algorithm is registered");
            // The test aligner translates every frame but the first.
            request.align = None;
            match focusforge_core::pipeline::run(&request, &NoopObserver, JobControl::new(), None)
                .expect("the run completes")
            {
                FuseOutcome::Completed(report) => report,
                FuseOutcome::Cancelled { .. } => panic!("the run was not cancelled"),
            }
        };
        let clean = run("clean", &clean_paths, false);
        let hot_off = run("hot-off", &hot_paths, false);
        let hot_on = run("hot-on", &hot_paths, true);
        assert_eq!(hot_off.defects, None, "{name}: off reports no repair");
        let (clean, hot_off, hot_on) = (
            held_samples(&clean),
            held_samples(&hot_off),
            held_samples(&hot_on),
        );

        let peaks = peak_offsets(&clean, &hot_off);
        eprintln!("{name}: unrepaired composite peaks at offsets {peaks:?}");
        if name == "weighted-average" {
            assert_eq!(peaks, at_site, "identical frames fuse to the frame");
        }
        for (label, run_samples) in [("unrepaired", &hot_off), ("repaired", &hot_on)] {
            for fraction in [0.02, 0.005] {
                let (radius, pixels) = smear(&clean, run_samples, fraction * level);
                eprintln!(
                    "{name}: {label} composite deviates over radius {radius}, {pixels} pixels at {}% of the level",
                    fraction * 100.0
                );
            }
        }
        assert!(
            !deviating_offsets(&clean, &hot_off, 3, 0.005 * level).is_empty(),
            "{name}: without repair the hot photosites show in the result"
        );
        assert_eq!(
            deviating_offsets(&clean, &hot_on, 3, 0.005 * level),
            [],
            "{name}: the repair leaves no spread of a hot photosite"
        );
    }
}

#[test]
fn only_a_colour_filter_array_stack_reports_that_it_demosaics() {
    let budget = focusforge_core::tile::HostBudget::explicit(1 << 30);
    let demosaics = |monochrome: bool| {
        let frames = spread_frames(false, monochrome);
        let set = focusforge_core::io::open_frame_set(&spread_paths(&frames), budget)
            .expect("the frames open");
        let cfa = set
            .reader
            .frame(0)
            .raw_identity
            .as_ref()
            .unwrap()
            .cfa
            .clone();
        (set.reader.demosaics(), cfa.is_some())
    };
    assert_eq!(demosaics(false), (true, true));
    assert_eq!(
        demosaics(true),
        (false, true),
        "a monochrome DNG carries the colour filter array tag and still does not demosaic"
    );
    let mantis =
        focusforge_core::io::open_frame_set(&mantis_64_frames(3), budget).expect("the frames open");
    assert!(!mantis.reader.demosaics(), "a TIFF stack does not demosaic");
}

#[test]
fn the_grown_detected_mask_keys_the_cached_alignment() {
    let root = scratch("raw_grown_cache");
    let frames = spread_frames(true, false);
    let paths = spread_paths(&frames);
    let cache = StageCache::open(&root.join("scratch")).expect("the stage cache opens");
    let found = detected_in(&paths);
    let size = (SPREAD_SIZE, SPREAD_SIZE);
    let grown_file = root.join("grown.png");
    let ungrown_file = root.join("ungrown.png");
    write_defect_png(&grown_file, size, &found.grow(DEMOSAIC_REACH).positions());
    write_defect_png(&ungrown_file, size, &found.positions());
    let detect = || DefectSettings {
        hot_pixel_threshold: Some(7.0),
        mask: None,
        grow_radius: 0,
    };
    let from_file = |path: &Path| DefectSettings {
        hot_pixel_threshold: None,
        mask: Some(path.to_path_buf()),
        grow_radius: 0,
    };
    let run = |label: &str, settings: DefectSettings| {
        defect_run(
            label,
            &paths,
            &root,
            Some(settings),
            &NoopObserver,
            Some(&cache),
        )
        .expect("the run completes")
    };
    assert!(!run("detected", detect()).align_cached);
    assert!(
        run("grown-file", from_file(&grown_file)).align_cached,
        "a mask file holding the grown positions is the same union"
    );
    assert!(
        !run("ungrown-file", from_file(&ungrown_file)).align_cached,
        "the ungrown positions are another union"
    );
}

/// Samples `(channel, x, y)` that stand out from their 7×7 window, in the same
/// direction, in at least `frames / 2 + 1` of `frames` frames, over a window
/// around each of `centres`. A window's median and MAD (floored at 1) come
/// from the pixels outside `excluded`; an outlier lies more than 7 MADs from
/// the median, and only frame 0's outliers are candidates.
fn persistent_outliers(
    reader: &dyn TileReader,
    excluded: &DefectMask,
    centres: &[(u32, u32)],
    frames: usize,
) -> std::collections::BTreeSet<(usize, u32, u32)> {
    let (width, height) = (excluded.width(), excluded.height());
    let mut found = std::collections::BTreeSet::new();
    for &(cx, cy) in centres {
        let (x0, y0) = (cx.saturating_sub(3), cy.saturating_sub(3));
        let rect = Rect::new(x0, y0, (cx + 4).min(width) - x0, (cy + 4).min(height) - y0);
        let mut seen = vec![std::collections::HashSet::new(); frames];
        for (frame, outliers) in seen.iter_mut().enumerate() {
            let mut samples = vec![0u16; rect.width as usize * rect.height as usize * 3];
            reader
                .read(ReadReq::plain(frame, rect), ReadBuf::U16(&mut samples))
                .expect("the window reads");
            for channel in 0..3 {
                let at = |i: usize| (i % rect.width as usize, i / rect.width as usize);
                let kept: Vec<(usize, i32)> = (0..samples.len() / 3)
                    .filter(|&i| {
                        let (dx, dy) = at(i);
                        !excluded.contains(rect.x + dx as u32, rect.y + dy as u32)
                    })
                    .map(|i| (i, i32::from(samples[i * 3 + channel])))
                    .collect();
                if kept.is_empty() {
                    continue;
                }
                let median_of = |mut values: Vec<i32>| {
                    values.sort_unstable();
                    values[values.len() / 2]
                };
                let median = median_of(kept.iter().map(|&(_, v)| v).collect());
                let mad = f64::from(median_of(
                    kept.iter().map(|&(_, v)| (v - median).abs()).collect(),
                ))
                .max(1.0);
                for &(i, value) in &kept {
                    let deviation = f64::from(value - median);
                    if deviation.abs() > 7.0 * mad {
                        let (dx, dy) = at(i);
                        outliers.insert((
                            channel,
                            rect.x + dx as u32,
                            rect.y + dy as u32,
                            deviation > 0.0,
                        ));
                    }
                }
            }
        }
        for &(channel, x, y, positive) in &seen[0] {
            let shown = seen
                .iter()
                .filter(|outliers| outliers.contains(&(channel, x, y, positive)))
                .count();
            if shown > frames / 2 {
                found.insert((channel, x, y));
            }
        }
    }
    found
}

/// The first eight CR3 frames of the RAW sample stack by name, or `None` (with
/// a `skip:` line) when `FOCUSFORGE_RAW_SAMPLE_STACK` is unset or not a
/// directory.
fn raw_sample_frames() -> Option<Vec<PathBuf>> {
    let dir = common::raw_sample_stack_dir()?;
    let mut paths: Vec<PathBuf> = std::fs::read_dir(&dir)
        .expect("the stack directory lists")
        .map(|entry| entry.expect("a directory entry").path())
        .filter(|path| {
            path.extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("cr3"))
        })
        .collect();
    paths.sort();
    paths.truncate(8);
    assert_eq!(paths.len(), 8, "eight CR3 frames in {}", dir.display());
    Some(paths)
}

/// The detection score of the centre of the 3x3 window of `frame` around
/// `(x, y)`, the largest over channels of `|centre - median| / max(MAD,
/// MIN_SPREAD)` (the rule of the hot-pixel outlier test), and the window's
/// samples (centre included) for comparing two develops.
fn window_score(reader: &dyn FrameReader, frame: usize, (x, y): (u32, u32)) -> (f64, Vec<u16>) {
    let (width, height) = reader.dimensions();
    let (x0, y0) = (x.saturating_sub(1), y.saturating_sub(1));
    let rect = Rect::new(x0, y0, (x + 2).min(width) - x0, (y + 2).min(height) - y0);
    let mut samples = vec![0u16; rect.width as usize * rect.height as usize * 3];
    reader
        .read(ReadReq::plain(frame, rect), ReadBuf::U16(&mut samples))
        .expect("the window reads");
    let centre = ((y - y0) * rect.width + (x - x0)) as usize;
    let median_of = |mut values: Vec<f64>| {
        values.sort_by(f64::total_cmp);
        let n = values.len();
        if n % 2 == 1 {
            values[n / 2]
        } else {
            (values[n / 2 - 1] + values[n / 2]) / 2.0
        }
    };
    let score = (0..3)
        .map(|channel| {
            let neighbours: Vec<f64> = (0..samples.len() / 3)
                .filter(|&i| i != centre)
                .map(|i| f64::from(samples[i * 3 + channel]))
                .collect();
            let m = median_of(neighbours.clone());
            let mad = median_of(neighbours.iter().map(|n| (n - m).abs()).collect());
            (f64::from(samples[centre * 3 + channel]) - m).abs()
                / mad.max(focusforge_core::hot_pixels::MIN_SPREAD)
        })
        .fold(0.0, f64::max);
    (score, samples)
}

#[test]
#[ignore = "reads the RAW sample stack"]
fn raw_sample_stack_hot_pixel_counts_agree() {
    const THRESHOLD: f64 = 7.0;
    // Rounding of the developed samples: 0.1 % of full scale.
    const ROUNDING_LSB: u16 = 66;
    let Some(paths) = raw_sample_frames() else {
        return;
    };
    let budget = focusforge_core::tile::HostBudget::explicit(u64::MAX);
    let workers = std::thread::available_parallelism().map_or(1, |n| n.get());
    let on_demand = focusforge_core::io::open_frame_set(&paths, budget).expect("the frames open");
    let stored = focusforge_core::io::open_frame_set(&paths, budget).expect("the frames open");
    let (on_demand, stored) = (on_demand.reader.as_ref(), stored.reader.as_ref());
    let store = tempfile::tempdir().expect("a scratch directory");
    stored
        .develop_once(
            store.path(),
            focusforge_core::io::DevelopStore::ScratchFile,
            budget,
            workers,
            &|| false,
            &AtomicUsize::new(0),
        )
        .expect("the frames develop");
    assert_eq!(on_demand.dimensions(), stored.dimensions());
    assert_eq!(on_demand.len(), stored.len());

    let detect = |reader: &dyn FrameReader| {
        focusforge_core::hot_pixels::detect(
            reader,
            paths.len(),
            reader.dimensions(),
            3,
            THRESHOLD,
            workers,
            &AtomicUsize::new(0),
            &|| false,
        )
        .expect("detection runs")
    };
    let (direct, after_store) = (detect(on_demand), detect(stored));
    eprintln!(
        "detected {} on the on-demand develop, {} after develop_once",
        direct.count(),
        after_store.count()
    );
    let in_one: Vec<(u32, u32)> = direct
        .positions()
        .into_iter()
        .filter(|&(x, y)| !after_store.contains(x, y))
        .chain(
            after_store
                .positions()
                .into_iter()
                .filter(|&(x, y)| !direct.contains(x, y)),
        )
        .collect();
    assert!(
        !in_one.is_empty(),
        "the two develops disagree on some position"
    );
    for &at in &in_one {
        let mut rounding_only = false;
        for frame in 0..paths.len() {
            let (score_direct, window_direct) = window_score(on_demand, frame, at);
            let (score_stored, window_stored) = window_score(stored, frame, at);
            let largest_difference = window_direct
                .iter()
                .zip(&window_stored)
                .map(|(a, b)| a.abs_diff(*b))
                .max()
                .expect("the window is not empty");
            eprintln!(
                "{at:?} frame {frame}: score {score_direct:.3} on demand, {score_stored:.3} stored, \
                 largest window difference {largest_difference} LSB"
            );
            rounding_only |= (score_direct > THRESHOLD) != (score_stored > THRESHOLD)
                && largest_difference <= ROUNDING_LSB;
        }
        assert!(
            rounding_only,
            "{at:?}: no frame's verdict differs with windows within {ROUNDING_LSB} LSB"
        );
    }
}

#[test]
#[ignore = "reads the RAW sample stack"]
fn raw_sample_stack_growth_clears_persistent_outliers_around_hot_pixels() {
    let Some(paths) = raw_sample_frames() else {
        return;
    };

    let budget = focusforge_core::tile::HostBudget::explicit(u64::MAX);
    let workers = std::thread::available_parallelism().map_or(1, |n| n.get());
    let set = focusforge_core::io::open_frame_set(&paths, budget).expect("the frames open");
    let reader = set.reader.as_ref();
    assert!(reader.demosaics(), "CR3 frames are a colour filter array");
    let store = tempfile::tempdir().expect("a scratch directory");
    reader
        .develop_once(
            store.path(),
            focusforge_core::io::DevelopStore::ScratchFile,
            budget,
            workers,
            &|| false,
            &AtomicUsize::new(0),
        )
        .expect("the frames develop");

    let start = Instant::now();
    let ungrown = focusforge_core::hot_pixels::detect(
        reader,
        paths.len(),
        reader.dimensions(),
        3,
        7.0,
        workers,
        &AtomicUsize::new(0),
        &|| false,
    )
    .expect("detection runs");
    let detection = start.elapsed();
    let grown = ungrown.grow(DEMOSAIC_REACH);
    eprintln!(
        "detected {} ungrown, {} grown, detection took {detection:?}",
        ungrown.count(),
        grown.count()
    );
    assert!(ungrown.count() > 0, "detection finds hot pixels");

    let centres = ungrown.positions();
    let repaired = focusforge_core::defect_repair::RepairReader::new(reader, &grown, 3)
        .expect("the grown mask is repairable");
    let without = persistent_outliers(reader, &ungrown, &centres, paths.len());
    let with = persistent_outliers(&repaired, &grown, &centres, paths.len());
    eprintln!(
        "persistent outliers without growth: {} {without:?}",
        without.len()
    );
    eprintln!("persistent outliers with growth: {} {with:?}", with.len());
    assert!(!without.is_empty(), "the ungrown repair leaves outliers");
    assert!(with.is_empty(), "the grown repair leaves none: {with:?}");
}

#[test]
fn cancelling_during_hot_pixel_detection_stops_the_run() {
    let control = JobControl::new();
    let probe = StageProbe {
        control: Arc::clone(&control),
        cancel_on_prepare: true,
        seen: Mutex::default(),
    };
    let mut request = base_request(
        "defect_detect_cancel",
        mantis_64_frames(3),
        ParamValues::new(),
    );
    request.align = Some(dummy_align_request());
    request.defects = Some(DefectSettings {
        hot_pixel_threshold: Some(7.0),
        mask: None,
        grow_radius: 0,
    });
    let outcome = focusforge_core::pipeline::run(&request, &probe, control, None)
        .expect("a cancel is not an error");
    assert!(matches!(
        outcome,
        FuseOutcome::Cancelled {
            units_done: 0,
            unit_total: 0
        }
    ));
    let seen = probe.seen.lock().unwrap();
    assert_eq!(
        *seen,
        [("prepare", JobStage::Prepare)],
        "no stage past detection"
    );
    assert_eq!(
        files_under(&request.scratch_root),
        Vec::<PathBuf>::new(),
        "nothing staged, cached or recorded"
    );
}

#[test]
fn a_refused_defect_mask_stops_the_run_before_develop_or_fusion() {
    let root = scratch("defect_bad_mask");
    let mask_file = root.join("mask.png");
    let frames = mantis_64_frames(3);
    let settings = || DefectSettings {
        hot_pixel_threshold: None,
        mask: Some(mask_file.clone()),
        grow_radius: 0,
    };

    // A run with a usable mask announces stages, so an empty log below means
    // the run stopped before the first one.
    write_defect_png(&mask_file, (64, 64), &[(3, 3)]);
    let control = StageLog::default();
    defect_run("good", &frames, &root, Some(settings()), &control, None)
        .expect("a mask of the frame size is accepted");
    assert!(
        control.stages.lock().unwrap().contains(&"fuse"),
        "the observer sees the stages of a completed run"
    );

    write_defect_png(&mask_file, (64, 63), &[(3, 3)]);
    let log = StageLog::default();
    let error = defect_run("bad", &frames, &root, Some(settings()), &log, None)
        .err()
        .expect("a mask of another size is refused");
    assert!(matches!(error, PipelineError::DefectMask(_)), "{error:?}");
    let text = error.to_string();
    assert!(
        text.contains(&mask_file.display().to_string()) && text.contains("64×63"),
        "{text}"
    );
    assert!(!root.join("bad").exists(), "no result was written");
    assert_eq!(
        *log.stages.lock().unwrap(),
        Vec::<&str>::new(),
        "no stage was announced"
    );

    // An all-black mask leaves no pixel to repair from.
    let everything: Vec<(u32, u32)> = (0..64 * 64).map(|at| (at % 64, at / 64)).collect();
    write_defect_png(&mask_file, (64, 64), &everything);
    let log = StageLog::default();
    let error = defect_run("black", &frames, &root, Some(settings()), &log, None)
        .err()
        .expect("a mask covering the frame is refused");
    let text = error.to_string();
    assert!(
        text.contains(&mask_file.display().to_string()) && text.contains("(0, 0)"),
        "{text}"
    );
    assert!(!root.join("black").exists(), "no result was written");
    assert_eq!(
        *log.stages.lock().unwrap(),
        Vec::<&str>::new(),
        "no stage was announced"
    );
}

#[test]
fn defect_repair_is_part_of_the_cached_alignment_identity() {
    let frames = mantis_64_frames(3);
    let root = scratch("defect_cache");
    let cache = StageCache::open(&root.join("scratch")).expect("the stage cache opens");
    let spots = root.join("spots.png");
    let clean = root.join("clean.png");
    write_defect_png(&spots, (64, 64), &[(10, 10), (11, 10), (40, 33)]);
    write_defect_png(&clean, (64, 64), &[]);
    let run = |label: &str, mask: Option<&Path>| {
        let settings = mask.map(|path| DefectSettings {
            hot_pixel_threshold: None,
            mask: Some(path.to_path_buf()),
            grow_radius: 0,
        });
        defect_run(label, &frames, &root, settings, &NoopObserver, Some(&cache))
            .expect("the run completes")
    };
    assert!(!run("off", None).align_cached);
    let on = run("spots", Some(&spots));
    assert!(!on.align_cached, "a repaired source is another input");
    assert_eq!(on.defects.map(|d| d.repaired), Some(3));
    assert!(run("spots-again", Some(&spots)).align_cached);
    assert!(
        run("off-again", None).align_cached,
        "the unrepaired entry is intact"
    );
    let empty = run("clean", Some(&clean));
    assert_eq!(empty.defects.map(|d| d.repaired), Some(0));
    assert!(
        empty.align_cached,
        "an empty union keeps the unrepaired identity"
    );
}

// Overlapped alignment: the fuse starts while the alignment is estimated.

type FrameHook = Box<dyn Fn(usize, bool) -> Result<(), AlgorithmError> + Send + Sync>;

/// `pyramidal-ecc`'s schema with a translation per frame. `on_frame` sees the
/// frame about to register and whether an accelerator was passed; a run with
/// an accelerator is shifted by `accelerator_offset` from the CPU run.
#[derive(Default)]
struct OverlapAlign {
    accelerator_offset: f64,
    shifted: Option<usize>,
    diverging: Option<usize>,
    on_frame: Option<FrameHook>,
    calls: AtomicUsize,
}

impl OverlapAlign {
    fn leak(self) -> &'static Self {
        Box::leak(Box::new(self))
    }
}

impl AlignAlgorithm for OverlapAlign {
    fn id(&self) -> &str {
        "overlap-align"
    }
    fn display_name(&self) -> &str {
        "Overlap Align"
    }
    fn params(&self) -> &[ParamDesc] {
        registry::find_align("pyramidal-ecc")
            .expect("pyramidal-ecc must be registered")
            .params()
    }
    fn align_frame(
        &self,
        ctx: &AlignContext<'_>,
        frame: usize,
        _cfg: &ParamValues,
    ) -> Result<AlignOutcome, AlgorithmError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let accelerated = ctx.align_backend().is_some();
        if let Some(hook) = &self.on_frame {
            hook(frame, accelerated)?;
        }
        let status = if self.diverging == Some(frame) {
            AlignStatus::Diverged(focusforge_core::align::DivergenceReason::SingularHessian)
        } else {
            AlignStatus::Converged
        };
        let mut dx = if self.shifted == Some(frame) {
            1000.0
        } else {
            0.5 + 0.25 * (frame % 4) as f64
        };
        if accelerated {
            dx += self.accelerator_offset;
        }
        Ok(AlignOutcome {
            transform: Transform::translation(dx, 0.0),
            status,
            iterations: 1,
            residual: 1.0,
        })
    }
}

/// A tile, a frame and the transform that tile got for it or the error.
type SlotRead = (usize, usize, Result<Transform, String>);

/// A device that waits for every frame's transform in order, logs what it
/// got and hands the tile back to the host, which then reads through the
/// same slots.
#[derive(Default)]
struct SlotBackend {
    next_call: AtomicUsize,
    reads: Mutex<Vec<SlotRead>>,
}

impl SlotBackend {
    fn leak() -> &'static Self {
        Box::leak(Box::default())
    }
    fn has_read(&self, frame: usize) -> bool {
        self.reads
            .lock()
            .unwrap()
            .iter()
            .any(|(_, f, got)| *f == frame && got.is_ok())
    }
}

impl TileBackend for SlotBackend {
    fn info(&self) -> BackendInfo {
        BackendInfo {
            name: "slot-probe".into(),
            backend: "slot-probe".into(),
            driver: "slot-probe".into(),
            driver_info: "slot-probe".into(),
        }
    }

    fn max_tile_size(&self, _samples_per_pixel: u32) -> u32 {
        4096
    }

    fn warp_tile(
        &self,
        _reader: &dyn TileReader,
        _frame_index: usize,
        _frame: (u32, u32),
        _samples_per_pixel: u32,
        _dst: Rect,
        _transform: &Transform,
    ) -> Result<WarpedTile, AlignError> {
        unimplemented!("the pipeline fuses through warp_fuse_tile")
    }

    fn warp_fuse_tile(
        &self,
        _reader: &dyn TileReader,
        _frame: (u32, u32),
        transforms: &TransformSlots,
        _rect: Rect,
        _cone: Rect,
        _samples_per_pixel: u32,
        _method: FuseMethod,
    ) -> Result<TileOutput, AlgorithmError> {
        let call = self.next_call.fetch_add(1, Ordering::SeqCst);
        for frame in 0..transforms.len() {
            let got = transforms.wait(frame);
            self.reads.lock().unwrap().push((
                call,
                frame,
                got.as_ref().map(|t| *t).map_err(|err| err.to_string()),
            ));
            got?;
        }
        Err(AlgorithmError::HostRequired {
            reason: "slot probe".to_string(),
        })
    }
}

/// An accelerator that opens no session: the align run only sees that one
/// was passed.
struct StubAccelerator;

impl AlignBackend for StubAccelerator {
    fn open_ecc(
        &self,
        _request: &focusforge_core::gpu::EccSessionRequest<'_>,
    ) -> Result<Option<Box<dyn focusforge_core::gpu::EccMomentSession>>, AlgorithmError> {
        Ok(None)
    }
}

/// Polls `reached` until it holds, failing the run with `what` after 10 s.
fn wait_until(what: &str, reached: impl Fn() -> bool) -> Result<(), AlgorithmError> {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !reached() {
        if Instant::now() >= deadline {
            return Err(AlgorithmError::Failed {
                algorithm: "overlap-align".to_string(),
                detail: format!("timed out waiting for {what}"),
            });
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    Ok(())
}

fn overlap_request(
    label: &str,
    method: &str,
    (policy, reference): (&str, &str),
    algorithm: &'static OverlapAlign,
) -> FuseRequest {
    let mut explicit = ParamValues::new();
    if method == "laplacian" {
        explicit.insert("levels".to_string(), ParamValue::Int(1));
    }
    let mut request = base_request(label, mantis_frames(6), explicit);
    request.algorithm = registry::find_stack(method).expect("method must be registered");
    request.output = FuseOutput::Hold(scratch(&format!("{label}_hold")));
    // Below the 512 px crop, so tile seams are exercised.
    request.tile_size = Some(256);
    let mut align = ParamValues::new();
    align.insert(
        "reference-policy".to_string(),
        ParamValue::Enum(policy.to_string()),
    );
    align.insert(
        "reference-frame".to_string(),
        ParamValue::Enum(reference.to_string()),
    );
    request.align = Some(AlignRequest {
        algorithm,
        explicit: align,
        lax: false,
    });
    request
}

fn run_held(
    request: &FuseRequest,
    observer: &dyn StageObserver,
    control: Arc<JobControl>,
) -> Result<HeldRun, PipelineError> {
    let cache = StageCache::open(&request.scratch_root).expect("stage cache must open");
    match focusforge_core::pipeline::run(request, observer, control, Some(&cache))? {
        FuseOutcome::Completed(report) => Ok(held_run_of(report)),
        FuseOutcome::Cancelled { .. } => panic!("the run was cancelled"),
    }
}

fn transforms_of(run: &HeldRun) -> Vec<Transform> {
    let aligned = run.report.align.as_ref().expect("the run aligned");
    aligned
        .alignment
        .frames
        .iter()
        .map(|f| f.transform)
        .collect()
}

fn assert_same_output(actual: &HeldRun, expected: &HeldRun, what: &str) {
    assert!(actual.composite == expected.composite, "{what}: composite");
    assert!(actual.zmap == expected.zmap, "{what}: Z-Map");
    assert_transforms_bit_eq(&transforms_of(actual), &transforms_of(expected), what);
}

/// `method` under another id, so a run with it is not on the pipeline's list
/// of paths that align first and reaches the overlap on any backend.
fn unlisted(method: &str) -> &'static Renamed {
    let inner = registry::find_stack(method).expect("method must be registered");
    Renamed::new("overlapped-probe", inner)
}

/// A tile's frame read: the tile's read rect (x, y, width, height) and the frame.
type ReadKey = (u32, u32, u32, u32, usize);

/// `method` under another id that, at the top of every tile, reads each frame
/// of the tile once and logs a hash of the samples: the hash shows which
/// transform a read was warped with, and a read that did not wait for its
/// transform hashes differently from one that did.
struct ReadProbe {
    inner: &'static Renamed,
    reads: Mutex<std::collections::BTreeMap<ReadKey, u64>>,
}

impl ReadProbe {
    fn leak(method: &str) -> &'static Self {
        Box::leak(Box::new(Self {
            inner: unlisted(method),
            reads: Mutex::default(),
        }))
    }

    fn has_read(&self, frame: usize) -> bool {
        self.reads.lock().unwrap().keys().any(|key| key.4 == frame)
    }

    /// What the tiles read since the last call.
    fn take(&self) -> std::collections::BTreeMap<ReadKey, u64> {
        std::mem::take(&mut *self.reads.lock().unwrap())
    }
}

impl StackAlgorithm for ReadProbe {
    fn id(&self) -> &str {
        self.inner.id()
    }

    fn display_name(&self) -> &str {
        self.inner.display_name()
    }

    fn params(&self) -> &[ParamDesc] {
        self.inner.params()
    }

    fn fuse(&self, ctx: &TileCtx<'_>, cfg: &ParamValues) -> Result<TileOutput, AlgorithmError> {
        use std::hash::{Hash, Hasher};
        let rect = ctx.rect();
        ctx.for_each_frame_as::<u16>(|frame, samples, _| {
            let mut hasher = std::hash::DefaultHasher::new();
            samples.hash(&mut hasher);
            self.reads.lock().unwrap().insert(
                (rect.x, rect.y, rect.width, rect.height, frame),
                hasher.finish(),
            );
            Ok(())
        })?;
        self.inner.fuse(ctx, cfg)
    }

    fn fuse_f32(
        &self,
        ctx: &TileCtx<'_>,
        cfg: &ParamValues,
    ) -> Result<TileOutput<f32>, AlgorithmError> {
        self.inner.fuse_f32(ctx, cfg)
    }

    fn project_defaults(&self) -> &[(&'static str, ParamValue)] {
        self.inner.project_defaults()
    }

    fn tile_support(&self, cfg: &ParamValues) -> focusforge_core::tile::plan::TileSupport {
        self.inner.tile_support(cfg)
    }

    fn device_method(&self, cfg: &ParamValues) -> Option<FuseMethod> {
        self.inner.device_method(cfg)
    }

    fn working_bytes_per_pixel(
        &self,
        cfg: &ParamValues,
        samples_per_pixel: u32,
        format: SampleFormat,
    ) -> u64 {
        self.inner
            .working_bytes_per_pixel(cfg, samples_per_pixel, format)
    }

    fn heat_scale(&self, cfg: &ParamValues, samples_per_pixel: u32) -> Option<f64> {
        self.inner.heat_scale(cfg, samples_per_pixel)
    }
}

/// Every tile read of `actual` is `expected`'s: the same frames at the same
/// tiles, warped by the same transforms.
fn assert_same_reads(
    actual: &std::collections::BTreeMap<ReadKey, u64>,
    expected: &std::collections::BTreeMap<ReadKey, u64>,
    what: &str,
) {
    let differing: std::collections::BTreeSet<_> = actual
        .keys()
        .chain(expected.keys())
        .filter(|key| actual.get(key) != expected.get(key))
        .collect();
    assert!(
        differing.is_empty(),
        "{what}: reads (tile rect, frame) that differ from the sequential run's: {differing:?}"
    );
}

/// Holds `frame` until a tile has read the frame before it, then gives a read
/// of `frame` itself 50 ms to show: one that does not wait for the transform
/// shows within it, one that does never does. `early` notes the hold.
fn hold_until_read(probe: &'static ReadProbe, frame: usize, early: Arc<AtomicBool>) -> FrameHook {
    Box::new(move |at, _| {
        if at == frame {
            wait_until("a tile's read before the last transform", || {
                probe.has_read(frame - 1)
            })?;
            early.store(true, Ordering::SeqCst);
            let deadline = Instant::now() + Duration::from_millis(50);
            while !probe.has_read(frame) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        Ok(())
    })
}

/// A real aligner whose frames the test can hold before they register.
struct HeldAlign {
    inner: &'static dyn AlignAlgorithm,
    on_frame: FrameHook,
}

impl AlignAlgorithm for HeldAlign {
    fn id(&self) -> &str {
        self.inner.id()
    }

    fn display_name(&self) -> &str {
        self.inner.display_name()
    }

    fn params(&self) -> &[ParamDesc] {
        self.inner.params()
    }

    fn align_frame(
        &self,
        ctx: &AlignContext<'_>,
        frame: usize,
        cfg: &ParamValues,
    ) -> Result<AlignOutcome, AlgorithmError> {
        (self.on_frame)(frame, ctx.align_backend().is_some())?;
        self.inner.align_frame(ctx, frame, cfg)
    }

    fn prepare_run(
        &self,
        ctx: &AlignContext<'_>,
        cfg: &ParamValues,
    ) -> Result<Option<Arc<dyn std::any::Any + Send + Sync>>, AlgorithmError> {
        self.inner.prepare_run(ctx, cfg)
    }
}

/// The frame of six that the driver composes last, or `None` when the fuse
/// cannot start before the driver returns (`chain` with the `last` reference
/// composes frame 0 last).
fn last_composed(policy: &str, reference: &str) -> Option<usize> {
    match (policy, reference) {
        ("chain", "last") => None,
        (_, "last") => Some(4),
        _ => Some(5),
    }
}

#[test]
fn overlapped_alignment_matches_sequential_fuse() {
    // Every method runs under another id: `depth-map`'s own path aligns first.
    for method in ["laplacian", "depth-map", "weighted-average"] {
        for policy in ["anchor", "chain"] {
            for reference in ["first", "middle", "last"] {
                let what = format!("{method}/{policy}/{reference}");
                let label = format!("overlap_match_{method}_{policy}_{reference}");
                let probe = ReadProbe::leak(method);
                let early = Arc::new(AtomicBool::new(false));
                let held = last_composed(policy, reference);
                let aligner = OverlapAlign {
                    on_frame: held.map(|frame| hold_until_read(probe, frame, Arc::clone(&early))),
                    ..Default::default()
                }
                .leak();
                let mut request = overlap_request(&label, method, (policy, reference), aligner);
                request.algorithm = probe;
                let overlapped = run_held(&request, &NoopObserver, JobControl::new())
                    .unwrap_or_else(|err| panic!("{what}: {err}"));
                assert_eq!(overlapped.report.align_source, "computed", "{what}");
                assert_eq!(
                    early.load(Ordering::SeqCst),
                    held.is_some(),
                    "{what}: a tile read frames before the last transform existed"
                );
                let overlapped_reads = probe.take();
                let sequential = run_held(&request, &NoopObserver, JobControl::new())
                    .unwrap_or_else(|err| panic!("{what}: {err}"));
                assert_eq!(sequential.report.align_source, "cached", "{what}");
                assert!(overlapped.report.tiles > 1, "{what}: several tiles");
                assert_same_output(&overlapped, &sequential, &what);
                assert_same_reads(&overlapped_reads, &probe.take(), &what);
            }
        }
    }
}

#[test]
fn fuse_starts_before_the_last_transform_exists() {
    // The frame composed last, and whether the fuse can start before it.
    for (policy, reference, held, overlaps) in [
        ("chain", "middle", 5, true),
        ("chain", "first", 5, true),
        ("anchor", "middle", 5, true),
        ("chain", "last", 0, false),
    ] {
        // The device variant runs under another id: the listed device paths
        // align first.
        for (method, device) in [
            ("laplacian", false),
            ("weighted-average", false),
            ("weighted-average", true),
        ] {
            let what = format!("{method}/{policy}/{reference}/device {device}");
            let control = JobControl::new();
            let backend = SlotBackend::leak();
            let jobs_seen = Arc::new(AtomicUsize::new(0));
            let hook: FrameHook = {
                let (control, jobs_seen) = (Arc::clone(&control), Arc::clone(&jobs_seen));
                Box::new(move |frame, _| {
                    jobs_seen.fetch_max(control.progress().unit_total, Ordering::SeqCst);
                    if overlaps && frame == held {
                        wait_until("the fuse job and a read of frame 0", || {
                            control.progress().unit_total > 0 && (!device || backend.has_read(0))
                        })?;
                        jobs_seen.fetch_max(control.progress().unit_total, Ordering::SeqCst);
                    }
                    Ok(())
                })
            };
            let algorithm = OverlapAlign {
                on_frame: Some(hook),
                ..Default::default()
            }
            .leak();
            let mut request = overlap_request(
                &format!("overlap_starts_{method}_{policy}_{reference}_{device}"),
                method,
                (policy, reference),
                algorithm,
            );
            if device {
                request.algorithm = unlisted(method);
                request.backend = Some(backend);
            }
            let run = run_held(&request, &NoopObserver, Arc::clone(&control))
                .unwrap_or_else(|err| panic!("{what}: {err}"));
            if overlaps {
                assert!(jobs_seen.load(Ordering::SeqCst) > 0, "{what}: job running");
            } else {
                assert_eq!(
                    jobs_seen.load(Ordering::SeqCst),
                    0,
                    "{what}: no fuse job before the driver returns"
                );
            }
            // What a tile read through the slots is the final transform.
            let finals = transforms_of(&run);
            for (_, frame, got) in backend.reads.lock().unwrap().iter() {
                let got = got.as_ref().expect("no tile was released");
                assert_transforms_bit_eq(&[*got], &[finals[*frame]], &what);
            }

            let calls = algorithm.calls.load(Ordering::SeqCst);
            run_held(&request, &NoopObserver, JobControl::new())
                .unwrap_or_else(|err| panic!("{what}: {err}"));
            assert_eq!(
                algorithm.calls.load(Ordering::SeqCst),
                calls,
                "{what}: a warm cache aligns nothing"
            );
        }
    }
}

/// The paths the pipeline lists (the device paths of `laplacian`,
/// `weighted-average` and `depth-map`, the host path of `depth-map`) align
/// first: no fuse job runs before the driver returns, and the output equals
/// the cached run's.
#[test]
fn listed_paths_align_before_they_fuse() {
    for (method, device) in [
        ("laplacian", true),
        ("weighted-average", true),
        ("depth-map", true),
        ("depth-map", false),
    ] {
        let what = format!("{method}/device {device}");
        let control = JobControl::new();
        let backend = SlotBackend::leak();
        let jobs_seen = Arc::new(AtomicUsize::new(0));
        let hook: FrameHook = {
            let (control, jobs_seen) = (Arc::clone(&control), Arc::clone(&jobs_seen));
            Box::new(move |frame, _| {
                // The last-composed frame waits a second for a fuse job: one
                // that starts early shows in the count, none ends the wait.
                let deadline = Instant::now() + Duration::from_secs(1);
                while frame == 5 && control.progress().unit_total == 0 && Instant::now() < deadline
                {
                    std::thread::sleep(Duration::from_millis(1));
                }
                jobs_seen.fetch_max(control.progress().unit_total, Ordering::SeqCst);
                Ok(())
            })
        };
        let algorithm = OverlapAlign {
            on_frame: Some(hook),
            ..Default::default()
        }
        .leak();
        let mut request = overlap_request(
            &format!("overlap_listed_{method}_{device}"),
            method,
            ("chain", "middle"),
            algorithm,
        );
        if device {
            request.backend = Some(backend);
        }
        let run = run_held(&request, &NoopObserver, Arc::clone(&control))
            .unwrap_or_else(|err| panic!("{what}: {err}"));
        assert_eq!(run.report.align_source, "computed", "{what}");
        assert_eq!(
            jobs_seen.load(Ordering::SeqCst),
            0,
            "{what}: no fuse job before the driver returns"
        );
        // A device tile read the finished alignment.
        let finals = transforms_of(&run);
        let reads = backend.reads.lock().unwrap();
        assert_eq!(reads.is_empty(), !device, "{what}: tiles on the device");
        for (_, frame, got) in reads.iter() {
            let got = got.as_ref().expect("no tile was released");
            assert_transforms_bit_eq(&[*got], &[finals[*frame]], &what);
        }
        drop(reads);
        let cached = run_held(&request, &NoopObserver, JobControl::new())
            .unwrap_or_else(|err| panic!("{what}: {err}"));
        assert_same_output(&run, &cached, &what);
    }
}

/// A resume aligns first, also when its resume state holds no alignment and it
/// computes one: no fuse job runs before the driver returns.
#[test]
fn a_resume_that_computes_its_alignment_fuses_after_it() {
    let mut request = overlap_request(
        "overlap_resume",
        "weighted-average",
        ("chain", "middle"),
        OverlapAlign::default().leak(),
    );
    request.poll = Duration::from_millis(1);
    // One tile, then a cancel, leaves the resume state of the interrupted run.
    let control = JobControl::new();
    control.set_unit_limit(1);
    let outcome = focusforge_core::pipeline::run(
        &request,
        &CancelAfterFirstUnit(Arc::clone(&control)),
        control,
        None,
    )
    .expect("a cancel is not an error");
    assert!(
        matches!(outcome, FuseOutcome::Cancelled { units_done: 1, .. }),
        "one unit done at the cancel"
    );
    // The state no longer holds the alignment, so the resume computes it.
    let recorded: Vec<_> = files_under(&request.scratch_root)
        .into_iter()
        .filter(|path| {
            path.file_name()
                .is_some_and(|name| name == "alignment.json")
        })
        .collect();
    assert_eq!(
        recorded.len(),
        1,
        "the interrupted run recorded its alignment"
    );
    std::fs::remove_file(&recorded[0]).expect("the recorded alignment is removable");

    let control = JobControl::new();
    let jobs_seen = Arc::new(AtomicUsize::new(0));
    let hook: FrameHook = {
        let (control, jobs_seen) = (Arc::clone(&control), Arc::clone(&jobs_seen));
        Box::new(move |frame, _| {
            // The last-composed frame waits a second for a fuse job: one that
            // starts early shows in the count, none ends the wait.
            let deadline = Instant::now() + Duration::from_secs(1);
            while frame == 5 && control.progress().unit_total == 0 && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(1));
            }
            jobs_seen.fetch_max(control.progress().unit_total, Ordering::SeqCst);
            Ok(())
        })
    };
    request
        .align
        .as_mut()
        .expect("an aligned request")
        .algorithm = OverlapAlign {
        on_frame: Some(hook),
        ..Default::default()
    }
    .leak();
    request.resume = true;
    let run = run_held(&request, &NoopObserver, control).expect("the resumed run completes");
    assert_eq!(run.report.align_source, "computed");
    assert_eq!(
        jobs_seen.load(Ordering::SeqCst),
        0,
        "no fuse job before the driver returns"
    );
}

#[test]
fn overlapped_alignment_failure_writes_nothing() {
    type Case = (&'static str, fn() -> OverlapAlign, bool);
    let cases: [Case; 2] = [
        (
            "diverged",
            || OverlapAlign {
                diverging: Some(5),
                ..Default::default()
            },
            false,
        ),
        (
            "empty interior",
            || OverlapAlign {
                shifted: Some(5),
                ..Default::default()
            },
            true,
        ),
    ];
    for (case, aligner, crop) in cases {
        let build = |label: &str| {
            let mut request = overlap_request(
                &format!("overlap_fail_{label}_{}", case.replace(' ', "_")),
                "weighted-average",
                ("chain", "middle"),
                aligner().leak(),
            );
            request.crop = crop;
            request
        };
        let overlapped = build("overlapped");
        let message = run_held(&overlapped, &NoopObserver, JobControl::new())
            .err()
            .unwrap_or_else(|| panic!("{case}: the run must fail"));
        assert!(
            matches!(message, PipelineError::Align(_)),
            "{case}: {message:?}"
        );
        // A budget no align worker fits beside a tile aligns first.
        let mut sequential = build("sequential");
        sequential.max_host_memory = Some(1);
        let expected = run_held(&sequential, &NoopObserver, JobControl::new())
            .err()
            .unwrap_or_else(|| panic!("{case}: the sequential run must fail"));
        assert_eq!(message.to_string(), expected.to_string(), "{case}");
        if crop {
            assert!(
                message.to_string().contains("leaves no interior"),
                "{case}: {message}"
            );
        }
        let FuseOutput::Hold(out) = &overlapped.output else {
            unreachable!("overlap_request holds its output");
        };
        assert_eq!(files_under(&overlapped.scratch_root), Vec::<PathBuf>::new());
        assert_eq!(files_under(out), Vec::<PathBuf>::new(), "{case}: output");
    }
}

struct Notices(Mutex<Vec<String>>);
impl StageObserver for Notices {
    fn notice(&self, message: &str) {
        self.0.lock().unwrap().push(message.to_string());
    }
}

#[test]
fn align_device_loss_during_overlap_refuses_mixed_transforms() {
    static ACCELERATOR: StubAccelerator = StubAccelerator;
    // The lost frame, on the lower leg, the upper leg, and under anchor.
    for (policy, lost) in [("chain", 1usize), ("chain", 5), ("anchor", 4)] {
        let what = format!("{policy}/frame {lost}");
        let backend = SlotBackend::leak();
        let hook: FrameHook = Box::new(move |frame, accelerated| {
            if accelerated && frame == lost {
                // Frames before it have been read from the lost run.
                if lost > 3 {
                    wait_until("a read of the frame before the lost one", || {
                        backend.has_read(lost - 1)
                    })?;
                }
                return Err(AlgorithmError::BackendLost {
                    detail: "stub loss".to_string(),
                });
            }
            Ok(())
        });
        let algorithm = OverlapAlign {
            accelerator_offset: 0.0625,
            on_frame: Some(hook),
            ..Default::default()
        }
        .leak();
        let mut request = overlap_request(
            &format!("overlap_loss_{policy}_{lost}"),
            "weighted-average",
            (policy, "middle"),
            algorithm,
        );
        request.align_backend = Some(&ACCELERATOR);
        request.algorithm = unlisted("weighted-average");
        request.backend = Some(backend);
        let notices = Notices(Mutex::new(Vec::new()));
        let rerun = run_held(&request, &notices, JobControl::new())
            .unwrap_or_else(|err| panic!("{what}: {err}"));
        assert!(
            notices
                .0
                .lock()
                .unwrap()
                .iter()
                .any(|m| m == &format!("the accelerator failed: stub loss{ALIGN_RERUN_NOTICE}")),
            "{what}: {:?}",
            notices.0.lock().unwrap()
        );

        let mut cpu = overlap_request(
            &format!("overlap_loss_cpu_{policy}_{lost}"),
            "weighted-average",
            (policy, "middle"),
            OverlapAlign::default().leak(),
        );
        cpu.align_backend = None;
        let cpu = run_held(&cpu, &NoopObserver, JobControl::new()).expect("the CPU run");
        assert_same_output(&rerun, &cpu, &what);

        // No tile read a frame's transform from both runs.
        let finals = transforms_of(&rerun);
        let reads = backend.reads.lock().unwrap();
        let mut from_cpu = std::collections::BTreeMap::<usize, Vec<bool>>::new();
        for (call, frame, got) in reads.iter() {
            if let Ok(got) = got
                && *frame != 2
            {
                from_cpu
                    .entry(*call)
                    .or_default()
                    .push(*got == finals[*frame]);
            }
        }
        for (call, verdicts) in &from_cpu {
            assert!(
                verdicts.iter().all(|v| *v) || verdicts.iter().all(|v| !*v),
                "{what}: tile call {call} read both runs: {verdicts:?}"
            );
        }
        let released: Vec<_> = reads
            .iter()
            .filter_map(|(call, frame, got)| got.as_ref().err().map(|e| (*call, *frame, e)))
            .collect();
        assert!(!released.is_empty(), "{what}: a waiting tile was released");
        for (_, _, err) in &released {
            assert!(!err.to_lowercase().contains("cancel"), "{what}: {err}");
        }
        if lost > 3 {
            assert!(
                released.iter().any(|(call, frame, _)| *frame == lost
                    && reads
                        .iter()
                        .any(|(c, f, got)| c == call && *f == lost - 1 && got.is_ok())),
                "{what}: the tile that read frame {} was released at frame {lost}: {released:?}",
                lost - 1
            );
        }
    }
}

/// Counts the entries into `paused` and checks the hold.
struct HoldOnce {
    entries: AtomicUsize,
    calls: Arc<AtomicUsize>,
}

impl StageObserver for HoldOnce {
    fn paused(&self, control: &JobControl) {
        self.entries.fetch_add(1, Ordering::SeqCst);
        let before = (
            self.calls.load(Ordering::SeqCst),
            control.progress().units_done,
        );
        assert_eq!(control.progress().stage, JobStage::Align, "held in Align");
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(
            (
                self.calls.load(Ordering::SeqCst),
                control.progress().units_done
            ),
            before,
            "no registration starts and no tile completes during the hold"
        );
        control.clear();
    }
}

/// Over six frames anchored on the middle one (index 2) the chain visits
/// 1, 0, 3, 4, 5: five hops, the last of which registers frame 5.
const HOPS: usize = 5;
const LAST_HOP: usize = 5;

#[test]
fn cancel_and_pause_during_overlapped_alignment() {
    // Cancel in the last hop, once the fuse job runs and every other hop has
    // passed its boundary check.
    let control = JobControl::new();
    let calls = Arc::new(AtomicUsize::new(0));
    let hook: FrameHook = {
        let (control, calls) = (Arc::clone(&control), Arc::clone(&calls));
        Box::new(move |frame, _| {
            calls.fetch_add(1, Ordering::SeqCst);
            if frame == LAST_HOP {
                wait_until("the fuse job", || control.progress().unit_total > 0)?;
                wait_until("every hop", || calls.load(Ordering::SeqCst) == HOPS)?;
                control.cancel();
            }
            Ok(())
        })
    };
    let request = overlap_request(
        "overlap_cancel",
        "weighted-average",
        ("chain", "middle"),
        OverlapAlign {
            on_frame: Some(hook),
            ..Default::default()
        }
        .leak(),
    );
    let cache = StageCache::open(&request.scratch_root).expect("stage cache must open");
    let outcome = focusforge_core::pipeline::run(&request, &NoopObserver, control, Some(&cache))
        .expect("a cancel is not an error");
    assert!(
        matches!(
            outcome,
            FuseOutcome::Cancelled {
                units_done: 0,
                unit_total: 0
            }
        ),
        "a cancel during the overlap"
    );
    let FuseOutput::Hold(out) = &request.output else {
        unreachable!("overlap_request holds its output");
    };
    assert_eq!(files_under(&request.scratch_root), Vec::<PathBuf>::new());
    assert_eq!(files_under(out), Vec::<PathBuf>::new());

    // Pause in the last hop under the same conditions; the hold is served once.
    let control = JobControl::new();
    let calls = Arc::new(AtomicUsize::new(0));
    let hook: FrameHook = {
        let (control, calls) = (Arc::clone(&control), Arc::clone(&calls));
        Box::new(move |frame, _| {
            calls.fetch_add(1, Ordering::SeqCst);
            if frame == LAST_HOP {
                wait_until("the fuse job", || control.progress().unit_total > 0)?;
                wait_until("every hop", || calls.load(Ordering::SeqCst) == HOPS)?;
                control.pause();
            }
            Ok(())
        })
    };
    let request = overlap_request(
        "overlap_pause",
        "weighted-average",
        ("chain", "middle"),
        OverlapAlign {
            on_frame: Some(hook),
            ..Default::default()
        }
        .leak(),
    );
    let observer = HoldOnce {
        entries: AtomicUsize::new(0),
        calls,
    };
    let paused = run_held(&request, &observer, control).expect("the paused run completes");
    assert_eq!(observer.entries.load(Ordering::SeqCst), 1, "held once");
    let whole = run_held(
        &overlap_request(
            "overlap_pause_whole",
            "weighted-average",
            ("chain", "middle"),
            OverlapAlign::default().leak(),
        ),
        &NoopObserver,
        JobControl::new(),
    )
    .expect("the uninterrupted run");
    assert_same_output(&paused, &whole, "paused and resumed");
}

/// Makes both threads reach one pause: whichever enters `paused` first holds
/// until a second entry shows, or for 200 ms, which the other thread, already
/// at its end-of-segment hold, has more than enough to reach.
struct PauseOnBothThreads {
    entries: AtomicUsize,
}

impl StageObserver for PauseOnBothThreads {
    fn paused(&self, control: &JobControl) {
        if self.entries.fetch_add(1, Ordering::SeqCst) == 0 {
            let deadline = Instant::now() + Duration::from_millis(200);
            while self.entries.load(Ordering::SeqCst) < 2 && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        control.clear();
    }
}

#[test]
fn a_pause_both_the_aligner_and_the_fuse_job_reach_is_served_once() {
    // Paused before the run, no tile is in flight and the first alignment
    // boundary is a hold: the fuse job's tiles stop at admission, so its
    // segment ends paused while the aligner holds.
    let request = overlap_request(
        "overlap_pause_both",
        "weighted-average",
        ("chain", "middle"),
        OverlapAlign::default().leak(),
    );
    let control = JobControl::new();
    control.pause();
    let observer = PauseOnBothThreads {
        entries: AtomicUsize::new(0),
    };
    let paused = run_held(&request, &observer, control).expect("the paused run completes");
    assert_eq!(
        observer.entries.load(Ordering::SeqCst),
        1,
        "one pause, held once, though both threads reached it"
    );
    let whole = run_held(
        &overlap_request(
            "overlap_pause_both_whole",
            "weighted-average",
            ("chain", "middle"),
            OverlapAlign::default().leak(),
        ),
        &NoopObserver,
        JobControl::new(),
    )
    .expect("the uninterrupted run");
    assert_same_output(&paused, &whole, "paused before the run and resumed");
}

/// Counts the ticks that arrive while its own `paused` hold is in effect.
struct TicksDuringHold {
    holding: AtomicBool,
    entries: AtomicUsize,
    ticks_in_hold: AtomicUsize,
}

impl StageObserver for TicksDuringHold {
    fn tick(&self, _progress: &JobProgress) {
        if self.holding.load(Ordering::SeqCst) {
            self.ticks_in_hold.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn paused(&self, control: &JobControl) {
        self.entries.fetch_add(1, Ordering::SeqCst);
        assert_eq!(control.progress().stage, JobStage::Align, "held in Align");
        self.holding.store(true, Ordering::SeqCst);
        // Dozens of the 5 ms poll of any ticker still running.
        std::thread::sleep(Duration::from_millis(200));
        self.holding.store(false, Ordering::SeqCst);
        control.clear();
    }
}

#[test]
fn a_pause_held_during_the_overlap_ticks_nothing_from_the_fuse_job() {
    // One tile is in flight, waiting for a transform, when the pause lands, so
    // the job's segment stays open through the whole hold. More frames than
    // align workers leave hops unstarted when it does: the first boundary
    // after the pause is the hold.
    let workers = std::thread::available_parallelism().map_or(1, |n| n.get());
    let control = JobControl::new();
    let backend = SlotBackend::leak();
    let requested = AtomicBool::new(false);
    let hook: FrameHook = {
        let control = Arc::clone(&control);
        Box::new(move |_, _| {
            wait_until("a tile in flight", || backend.has_read(0))?;
            if !requested.swap(true, Ordering::SeqCst) {
                control.pause();
            }
            Ok(())
        })
    };
    let mut request = overlap_request(
        "overlap_pause_ticks",
        "weighted-average",
        ("chain", "first"),
        OverlapAlign {
            on_frame: Some(hook),
            ..Default::default()
        }
        .leak(),
    );
    request.frames = mantis_64_frames(workers + 10);
    request.tile_size = Some(448);
    // The listed device paths align first, so the job would not overlap.
    request.algorithm = unlisted("weighted-average");
    request.backend = Some(backend);
    let observer = TicksDuringHold {
        holding: AtomicBool::new(false),
        entries: AtomicUsize::new(0),
        ticks_in_hold: AtomicUsize::new(0),
    };
    run_held(&request, &observer, control).expect("the paused run completes");
    assert_eq!(observer.entries.load(Ordering::SeqCst), 1, "held once");
    assert_eq!(
        observer.ticks_in_hold.load(Ordering::SeqCst),
        0,
        "the align stage's hold shows no progress from the fuse job"
    );
}

#[test]
fn overlapped_alignment_matches_sequential_on_real_frames() {
    let mut request = base_request(
        "overlap_real",
        mantis_frames(8)[3..=6].to_vec(),
        ParamValues::new(),
    );
    request.output = FuseOutput::Hold(scratch("overlap_real_hold"));
    request.tile_size = Some(448);
    // Chain with the middle reference composes the last frame last: it is
    // held until a tile has read the frame before it.
    let probe = ReadProbe::leak("laplacian");
    request.algorithm = probe;
    let early = Arc::new(AtomicBool::new(false));
    let aligner: &'static HeldAlign = Box::leak(Box::new(HeldAlign {
        inner: registry::find_align("pyramidal-ecc").expect("pyramidal-ecc"),
        on_frame: hold_until_read(probe, 3, Arc::clone(&early)),
    }));
    let mut align = ParamValues::new();
    align.insert(
        "reference-policy".to_string(),
        ParamValue::Enum("chain".to_string()),
    );
    align.insert(
        "reference-frame".to_string(),
        ParamValue::Enum("middle".to_string()),
    );
    request.align = Some(AlignRequest {
        algorithm: aligner,
        explicit: align,
        lax: true,
    });
    let overlapped = run_held(&request, &NoopObserver, JobControl::new()).expect("computed run");
    assert_eq!(overlapped.report.align_source, "computed");
    assert!(
        early.load(Ordering::SeqCst),
        "a tile read frames before the last transform existed"
    );
    let overlapped_reads = probe.take();
    let sequential = run_held(&request, &NoopObserver, JobControl::new()).expect("cached run");
    assert_eq!(sequential.report.align_source, "cached");
    assert!(overlapped.report.tiles > 1, "several tiles");
    assert_same_output(&overlapped, &sequential, "real frames");
    assert_same_reads(&overlapped_reads, &probe.take(), "real frames");
}

/// Answers the pipeline's device question with a fixed verdict, notes the
/// plans it was asked about and counts the tiles it is handed.
struct VerdictBackend {
    inner: CappedBackend,
    device: bool,
    /// Answers every tile with `HostRequired`, so the host finishes it and the
    /// stub needs no fuse of its own (it cannot fuse a warped tile).
    refuse: bool,
    /// The key the verdict asks the run's device rate to be handed back under.
    run_key: Option<String>,
    fused: AtomicUsize,
    asked: Mutex<Vec<(u32, u32, usize)>>,
    rates: Mutex<Vec<(String, RunRate)>>,
    /// Refuses the device's second tile for lack of memory.
    out_of_memory: Option<OutOfMemory>,
    calls: AtomicUsize,
    reductions: Mutex<Vec<(usize, usize)>>,
}

#[derive(Clone, Copy)]
enum OutOfMemory {
    /// The refused tile succeeds after the tiles in flight fell from 4 to 2.
    Recovers,
    /// Tiles in flight fall from 4 to 2 to 1; that tile and every later one is
    /// refused.
    Floors,
    /// The limit is already 1, so no reduction exists to report: that tile and
    /// every later one is refused.
    AlreadyAtOne,
}

impl TileBackend for VerdictBackend {
    fn info(&self) -> BackendInfo {
        self.inner.info()
    }

    fn device_verdict(
        &self,
        query: &focusforge_core::gpu::DeviceQuery<'_>,
    ) -> Option<focusforge_core::gpu::DeviceVerdict> {
        self.asked.lock().unwrap().push((
            query.device_tile_size,
            query.host_tile_size,
            query.threads,
        ));
        Some(focusforge_core::gpu::DeviceVerdict {
            device: self.device,
            reason: "the fake verdict".to_string(),
            run_key: self.run_key.clone(),
        })
    }

    fn run_rate(&self, key: &str, rate: &RunRate) {
        self.rates.lock().unwrap().push((key.to_string(), *rate));
    }

    fn take_in_flight_reductions(&self) -> Vec<(usize, usize)> {
        std::mem::take(&mut *self.reductions.lock().unwrap())
    }

    fn tile_budget_shortfall(
        &self,
        width: u32,
        height: u32,
        samples_per_pixel: u32,
        method: FuseMethod,
        transforms: &[Transform],
        sample_format: SampleFormat,
    ) -> Option<String> {
        self.inner.tile_budget_shortfall(
            width,
            height,
            samples_per_pixel,
            method,
            transforms,
            sample_format,
        )
    }

    fn warp_tile(
        &self,
        _reader: &dyn TileReader,
        _frame_index: usize,
        _frame: (u32, u32),
        _samples_per_pixel: u32,
        _dst: Rect,
        _transform: &Transform,
    ) -> Result<WarpedTile, AlignError> {
        unimplemented!("the pipeline fuses through warp_fuse_tile")
    }

    fn warp_fuse_tile(
        &self,
        reader: &dyn TileReader,
        frame: (u32, u32),
        transforms: &TransformSlots,
        rect: Rect,
        cone: Rect,
        samples_per_pixel: u32,
        method: FuseMethod,
    ) -> Result<TileOutput, AlgorithmError> {
        self.fused.fetch_add(1, Ordering::SeqCst);
        if let Some(mode) = self.out_of_memory {
            let call = self.calls.fetch_add(1, Ordering::SeqCst);
            if call == 1 {
                let mut reductions = self.reductions.lock().unwrap();
                match mode {
                    OutOfMemory::Recovers => reductions.push((4, 2)),
                    OutOfMemory::Floors => reductions.extend([(4, 2), (2, 1)]),
                    OutOfMemory::AlreadyAtOne => {}
                }
            }
            if call >= 1 && !matches!(mode, OutOfMemory::Recovers) {
                return Err(AlgorithmError::DeviceOutOfMemory {
                    detail: "refused by the stub".to_string(),
                });
            }
        }
        if self.refuse {
            return Err(AlgorithmError::HostRequired {
                reason: "the stub fuses nothing".to_string(),
            });
        }
        self.inner.warp_fuse_tile(
            reader,
            frame,
            transforms,
            rect,
            cone,
            samples_per_pixel,
            method,
        )
    }
}

fn verdict_backend(device: bool, refuse: bool) -> &'static VerdictBackend {
    rate_backend(device, refuse, None, None)
}

/// A [`VerdictBackend`] that also hands back its run's rate under
/// `run_key` and reports `shortfall` as its tile budget's.
fn rate_backend(
    device: bool,
    refuse: bool,
    shortfall: Option<&str>,
    run_key: Option<&str>,
) -> &'static VerdictBackend {
    verdict_stub(device, refuse, shortfall, run_key, None)
}

fn verdict_stub(
    device: bool,
    refuse: bool,
    shortfall: Option<&str>,
    run_key: Option<&str>,
    out_of_memory: Option<OutOfMemory>,
) -> &'static VerdictBackend {
    Box::leak(Box::new(VerdictBackend {
        inner: CappedBackend {
            cap: u32::MAX,
            shortfall: shortfall.map(str::to_string),
            asked: Mutex::new(Vec::new()),
            budget_params: Mutex::new(Vec::new()),
            fuse_params: Mutex::new(Vec::new()),
            lost: false,
        },
        device,
        refuse,
        run_key: run_key.map(str::to_string),
        fused: AtomicUsize::new(0),
        asked: Mutex::new(Vec::new()),
        rates: Mutex::new(Vec::new()),
        out_of_memory,
        calls: AtomicUsize::new(0),
        reductions: Mutex::new(Vec::new()),
    }))
}

/// Offers every ECC level, declines it and counts the offers.
#[derive(Default)]
struct CountingAlign {
    offered: AtomicUsize,
}

impl AlignBackend for CountingAlign {
    fn min_ecc_region_px(&self) -> u64 {
        0
    }

    fn open_ecc(
        &self,
        _request: &focusforge_core::gpu::EccSessionRequest<'_>,
    ) -> Result<Option<Box<dyn focusforge_core::gpu::EccMomentSession>>, AlgorithmError> {
        self.offered.fetch_add(1, Ordering::SeqCst);
        Ok(None)
    }
}

#[derive(Default)]
struct ChoiceObserver {
    lines: Mutex<Vec<String>>,
}

impl StageObserver for ChoiceObserver {
    fn device_choice(&self, _device: bool, line: &str) {
        self.lines.lock().unwrap().push(line.to_string());
    }
}

fn verdict_run(
    label: &str,
    aligner: Option<&str>,
    backend: Option<&'static dyn TileBackend>,
    align_backend: Option<&'static CountingAlign>,
) -> (Box<FuseReport>, Vec<String>) {
    let mut explicit = ParamValues::new();
    explicit.insert("levels".to_string(), ParamValue::Int(2));
    let mut request = base_request(label, mantis_frames(3), explicit);
    request.tile_size = Some(256);
    request.cache = false;
    request.backend = backend;
    request.align_backend = align_backend.map(|b| b as &'static dyn AlignBackend);
    request.align = aligner.map(|id| AlignRequest {
        algorithm: registry::find_align(id).expect("aligner registered"),
        explicit: ParamValues::new(),
        lax: true,
    });
    let observer = ChoiceObserver::default();
    let FuseOutcome::Completed(report) =
        focusforge_core::pipeline::run(&request, &observer, JobControl::new(), None)
            .expect("the run completes")
    else {
        panic!("expected a completed run");
    };
    let lines = observer.lines.into_inner().unwrap();
    (report, lines)
}

#[test]
fn a_host_verdict_keeps_the_device_unused() {
    let control: &'static CountingAlign = Box::leak(Box::default());
    verdict_run(
        "verdict_control",
        Some("pyramidal-ecc"),
        None,
        Some(control),
    );
    assert!(
        control.offered.load(Ordering::SeqCst) > 0,
        "the counting backend is offered levels when nothing drops it"
    );

    for aligner in [None, Some("pyramidal-ecc")] {
        let label = format!("verdict_host_{}", aligner.is_some());
        let backend = verdict_backend(false, false);
        let align: &'static CountingAlign = Box::leak(Box::default());
        let (report, lines) = verdict_run(&label, aligner, Some(backend), Some(align));
        assert_eq!(backend.fused.load(Ordering::SeqCst), 0, "{label}: no tile");
        assert_eq!(report.device_tiles, 0, "{label}");
        assert_eq!(align.offered.load(Ordering::SeqCst), 0, "{label}: align");
        assert!(!report.align_backend_used, "{label}");
        assert_eq!(report.device_choice.as_deref(), Some("the fake verdict"));
        assert_eq!(lines, ["the fake verdict"], "{label}: observer");
        let asked = backend.asked.lock().unwrap();
        assert_eq!(asked.len(), 1, "{label}: asked once");
        assert!(asked[0].2 > 0, "{label}: the pool's threads are reported");
    }

    // The stub fuses identity transforms only: the unaligned device run fuses
    // on it, the aligned one is handed its tiles and refuses them.
    {
        let label = "verdict_device";
        let backend = verdict_backend(true, false);
        let (report, lines) = verdict_run(label, None, Some(backend), None);
        let fused = backend.fused.load(Ordering::SeqCst);
        assert!(fused > 0, "{label}: fused on the backend");
        assert_eq!(report.device_tiles, fused, "{label}");
        assert_eq!(report.device_choice.as_deref(), Some("the fake verdict"));
        assert_eq!(lines, ["the fake verdict"], "{label}: observer");
    }
    {
        let label = "verdict_device_aligned";
        let backend = verdict_backend(true, true);
        let (report, lines) = verdict_run(label, Some("dummy-align"), Some(backend), None);
        assert!(
            backend.fused.load(Ordering::SeqCst) > 0,
            "{label}: the backend is handed the aligned tiles"
        );
        assert_eq!(report.device_choice.as_deref(), Some("the fake verdict"));
        assert_eq!(lines, ["the fake verdict"], "{label}: observer");
    }
}

#[test]
fn out_of_memory_reports_the_lowering_and_the_host_finish() {
    let run = |label: &str, backend: Option<&'static VerdictBackend>| {
        let mut explicit = ParamValues::new();
        explicit.insert("levels".to_string(), ParamValue::Int(2));
        let mut request = base_request(label, mantis_frames(3), explicit);
        request.output = FuseOutput::Hold(scratch(&format!("{label}_hold")));
        request.tile_size = Some(256);
        request.cache = false;
        request.backend = backend.map(|b| b as &'static dyn TileBackend);
        let observer = NoticeObserver::default();
        let FuseOutcome::Completed(report) =
            focusforge_core::pipeline::run(&request, &observer, JobControl::new(), None)
                .expect("the run completes")
        else {
            panic!("expected a completed run");
        };
        (held_run_of(report), observer.notices.into_inner().unwrap())
    };
    let with = |mode: OutOfMemory| verdict_stub(true, false, None, Some("run key"), Some(mode));
    let (plain, _) = run("oom_plain", None);

    let recovering = with(OutOfMemory::Recovers);
    let (recovered, notices) = run("oom_recovers", Some(recovering));
    let tiles = recovered.report.tiles;
    assert!(tiles > 2, "ragged tiles: {tiles}");
    assert_eq!(recovered.report.device_tiles, tiles);
    assert!(recovered.report.gpu_fallback.is_none());
    assert_eq!(
        notices,
        [
            "GPU ran out of device memory in fuse; tiles in flight 4 → 2; every tile fused on the device"
        ]
    );
    assert!(
        recovering.rates.lock().unwrap().is_empty(),
        "no rate reported"
    );
    assert!(recovered.composite == plain.composite, "composite");

    let flooring = with(OutOfMemory::Floors);
    let (finished, notices) = run("oom_floors", Some(flooring));
    let tiles = finished.report.tiles;
    let reported = finished
        .report
        .gpu_fallback
        .as_deref()
        .expect("the host finish is reported");
    for part in [
        "GPU ran out of device memory in fuse at tile index".to_string(),
        "(refused by the stub)".to_string(),
        "tiles in flight 4 → 2 → 1".to_string(),
        format!("the host fused {} of {tiles} tiles", tiles - 1),
    ] {
        assert!(reported.contains(&part), "{part:?} not in {reported:?}");
    }
    assert_eq!(notices, [reported], "the line is also the one notice");
    assert_eq!(finished.report.device_tiles, 1);
    assert!(
        flooring.rates.lock().unwrap().is_empty(),
        "no rate reported"
    );
    assert!(
        finished.composite == plain.composite,
        "composite on the host"
    );
    assert!(finished.zmap == plain.zmap, "Z-Map on the host");

    // A count cap of one leaves nothing to lower: the host finish is still
    // reported once, without a tiles-in-flight clause.
    let alone = with(OutOfMemory::AlreadyAtOne);
    let (finished, notices) = run("oom_already_at_one", Some(alone));
    let tiles = finished.report.tiles;
    let reported = finished
        .report
        .gpu_fallback
        .as_deref()
        .expect("the host finish is reported without a reduction");
    assert!(
        reported.contains("GPU ran out of device memory in fuse at tile index"),
        "{reported:?}"
    );
    let tail = format!(
        "(refused by the stub); the host fused {} of {tiles} tiles",
        tiles - 1
    );
    assert!(
        reported.ends_with(&tail),
        "{tail:?} not the end of {reported:?}"
    );
    assert!(
        !reported.contains("tiles in flight"),
        "no clause for a lowering that did not happen: {reported:?}"
    );
    assert_eq!(notices, [reported], "the line is also the one notice");
    assert_eq!(finished.report.device_tiles, 1);
    assert!(
        finished.composite == plain.composite,
        "composite on the host"
    );
    assert!(finished.zmap == plain.zmap, "Z-Map on the host");
}

#[test]
fn a_finished_run_reports_its_rate_once_on_the_path_it_chose() {
    let request = |label: &str,
                   frames: usize,
                   tile: u32,
                   aligner: Option<&str>,
                   backend: &'static VerdictBackend| {
        let mut explicit = ParamValues::new();
        explicit.insert("levels".to_string(), ParamValue::Int(2));
        let mut request = base_request(label, mantis_frames(frames), explicit);
        request.output = FuseOutput::Hold(scratch(&format!("{label}_hold")));
        request.tile_size = Some(tile);
        request.cache = false;
        request.backend = Some(backend);
        request.align = aligner.map(|id| AlignRequest {
            algorithm: registry::find_align(id).expect("aligner registered"),
            explicit: ParamValues::new(),
            lax: true,
        });
        request
    };
    let finished = |request: &FuseRequest| {
        let cache = StageCache::open(&request.scratch_root).expect("stage cache must open");
        let outcome =
            focusforge_core::pipeline::run(request, &NoopObserver, JobControl::new(), Some(&cache))
                .expect("the run completes");
        let FuseOutcome::Completed(report) = outcome else {
            panic!("expected a completed run");
        };
        report
    };
    let rates = |backend: &VerdictBackend| backend.rates.lock().unwrap().clone();
    let mut levels = ParamValues::new();
    levels.insert("levels".to_string(), ParamValue::Int(2));
    let support = registry::find_stack("laplacian")
        .expect("laplacian must be registered")
        .tile_support(&levels);

    // An unaligned run, whole on the side its verdict chose, below the 512 px
    // crop, at two frame counts and two tile sizes.
    for device in [true, false] {
        for (frames, tile) in [(3, 256), (5, 192), (3, 192), (5, 256)] {
            let label = format!("rate_{device}_{frames}_{tile}");
            let backend = rate_backend(device, false, None, Some("run key"));
            let report = finished(&request(&label, frames, tile, None, backend));
            assert!(report.tiles > 1, "{label}: {} tiles", report.tiles);
            assert_eq!(report.frame_count, frames, "{label}");
            assert_eq!(
                report.device_tiles,
                if device { report.tiles } else { 0 },
                "{label}: fused wholly on its side"
            );
            let plan = focusforge_core::tile::TilePlan::new(
                report.width,
                report.height,
                report.tile_size,
                support,
            )
            .expect("the run's plan");
            let read_pixels: u64 = plan
                .tiles()
                .iter()
                .map(|tile| u64::from(tile.read().width) * u64::from(tile.read().height))
                .sum();
            let fuse = report.stages.fuse.expect("a fuse stage");
            let handed = rates(backend);
            assert_eq!(handed.len(), 1, "{label}: exactly one rate: {handed:?}");
            let (key, rate) = &handed[0];
            assert_eq!(key, "run key", "{label}");
            assert_eq!(rate.device, device, "{label}");
            let close = |got: f64, expected: f64| (got - expected).abs() <= expected * 1e-9;
            let tiles = read_pixels as f64 / 1e6 / fuse;
            assert!(close(rate.mpx_per_s, tiles), "{label}: {rate:?} {tiles}");
            let frame_pixels =
                (frames as u64 * u64::from(report.width) * u64::from(report.height)) as f64;
            let pixel_frames = frame_pixels / 1e6 / fuse;
            assert!(
                close(rate.pixel_frames_per_s, pixel_frames),
                "{label}: {rate:?} {pixel_frames}"
            );
        }
    }

    // No rate, whatever else the run does.
    let none = |label: &str, backend: &'static VerdictBackend, aligner: Option<&str>| {
        finished(&request(label, 3, 256, aligner, backend));
        assert_eq!(rates(backend), [], "{label}");
    };
    // The host finishes every tile the backend refuses.
    none(
        "rate_refused",
        rate_backend(true, true, None, Some("k")),
        Some("dummy-align"),
    );
    // The tile budget falls short once the run plans its tiles.
    none(
        "rate_shortfall",
        rate_backend(true, false, Some("over budget"), Some("k")),
        None,
    );
    // A verdict that asks for nothing back, on either side.
    none("rate_no_key", rate_backend(true, false, None, None), None);
    none(
        "rate_host_no_key",
        rate_backend(false, false, None, None),
        None,
    );
    // A host verdict whose alignment overlaps the fuse, and the same run once
    // its alignment comes from the stage cache.
    none(
        "rate_overlapped",
        rate_backend(false, false, None, Some("k")),
        Some("pyramidal-ecc"),
    );
    let backend = rate_backend(false, false, None, Some("k"));
    let mut cached = request("rate_cached", 3, 256, Some("pyramidal-ecc"), backend);
    cached.cache = true;
    finished(&cached);
    assert_eq!(rates(backend), [], "the run that computes the alignment");
    let report = finished(&cached);
    assert_eq!(report.align_source, "cached");
    assert_eq!(rates(backend).len(), 1, "the run that reads it");

    // A cancelled run, and the resumed run that finishes it.
    let backend = rate_backend(true, false, None, Some("k"));
    let mut interrupted = request("rate_interrupted", 3, 256, None, backend);
    interrupted.max_host_memory = Some(1);
    interrupted.poll = Duration::from_millis(1);
    let control = JobControl::new();
    let outcome = focusforge_core::pipeline::run(
        &interrupted,
        &CancelAfterFirstUnit(Arc::clone(&control)),
        control,
        None,
    )
    .expect("a cancel is not an error");
    assert!(
        matches!(outcome, FuseOutcome::Cancelled { .. }),
        "cancelled"
    );
    assert_eq!(rates(backend), [], "a cancelled run");
    interrupted.resume = true;
    let report = finished(&interrupted);
    assert!(report.resumed_units > 0, "the run resumes");
    assert_eq!(rates(backend), [], "a resumed run");
}

/// Featureless smoothing has no device kernel: a run with it on keeps to the
/// host before the device verdict is asked, and reports why; with it off the
/// verdict is asked, with range projection on or off.
#[test]
fn a_host_only_setting_keeps_the_run_on_the_host_before_the_verdict() {
    let smoothing = ("featureless-smoothing", ParamValue::Float(0.5));
    let projection = ("range-projection", ParamValue::Bool(true));
    let smoothing_only = "featureless smoothing has no GPU kernel; continuing on the CPU path";
    for (label, id, entries, expected) in [
        ("verdict_laplacian", "laplacian", vec![], None),
        (
            "verdict_laplacian_smoothing",
            "laplacian",
            vec![smoothing.clone()],
            Some(smoothing_only),
        ),
        ("verdict_depth_map", "depth-map", vec![], None),
        (
            "verdict_depth_map_smoothing",
            "depth-map",
            vec![smoothing.clone()],
            Some(smoothing_only),
        ),
        (
            "verdict_projection",
            "laplacian",
            vec![projection.clone()],
            None,
        ),
        (
            "verdict_both",
            "laplacian",
            vec![smoothing.clone(), projection.clone()],
            Some(smoothing_only),
        ),
    ] {
        let mut explicit = ParamValues::new();
        if id == "laplacian" {
            explicit.insert("levels".to_string(), ParamValue::Int(2));
        }
        for (param, value) in entries {
            explicit.insert(param.to_string(), value);
        }
        let mut request = base_request(label, mantis_64_frames(3), explicit);
        request.algorithm = registry::find_stack(id).expect("the algorithm is registered");
        request.tile_size = Some(256);
        request.cache = false;
        let backend = verdict_backend(false, false);
        request.backend = Some(backend);
        let FuseOutcome::Completed(report) =
            focusforge_core::pipeline::run(&request, &NoopObserver, JobControl::new(), None)
                .unwrap_or_else(|err| panic!("{label}: {err}"))
        else {
            panic!("{label}: expected a completed run");
        };
        assert_eq!(backend.fused.load(Ordering::SeqCst), 0, "{label}: no tile");
        assert_eq!(report.device_tiles, 0, "{label}");
        assert_eq!(report.gpu_fallback.as_deref(), expected, "{label}");
        let asked = backend.asked.lock().unwrap().len();
        assert_eq!(
            asked,
            usize::from(expected.is_none()),
            "{label}: the verdict is asked only without a host-only setting"
        );
    }
}
