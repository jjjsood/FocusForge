// SPDX-License-Identifier: GPL-3.0-only

//! Fusing from the window: a fuse run driven through
//! `AppController`, with no window and `backend = None`. Fast: runs use
//! `fixtures/mantis-64` with `dummy-align` unless a test names
//! `fixtures/mantis-512` and the real aligner (the alignment-timing case),
//! each run under its own tempdir and scratch root, never the crate's shared
//! `.scratch/`.

use crate::common;
use focusforge_gui::Shell;
use slint::ComponentHandle as _;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use focusforge_core::algorithm::{AlgorithmError, ReadBuf, ReadReq, TileReader, derived_read};
use focusforge_core::align::Registration;
use focusforge_core::io::{FrameDesc, FrameReader, Rect, TiffSpec, TiffWriter};
use focusforge_core::params::{ParamValue, ParamValues, Provenance};
use focusforge_core::pipeline::{self, FuseOutcome, FuseOutput, FuseRequest, StageObserver};
use focusforge_core::project::{self, BrushMode, Op, Point, Project, StrokeSource};
use focusforge_core::registry;
use focusforge_core::tile::SampleFormat;
use focusforge_core::zmap::{ZMapInfo, ZMapWriter};
use focusforge_gui::canvas::CanvasFeed;
use focusforge_gui::input_map::{Button, Modifiers, PointerKind};
use focusforge_gui::job;
use focusforge_gui::notifications::Notification;
use focusforge_gui::picker::DialogWords;
use focusforge_gui::texts::{Text, TextKey, english, english_phrases};
use focusforge_gui::viewport::PaneRect;
use focusforge_gui::{
    AppController, ChromeKey, GuardSecondary, OpenOutcome, SaveAsk, ShellEvent, ShellMode,
};

use common::{
    RAW_H, RAW_W, RAW_WHOLE, RawFiles, controller_with_frames, copy_frame, open_mantis64_tab,
    raw_dng, raw_files, raw_pending, record_events, save_to_proposed, settle_all,
};

// ---------------------------------------------------------------------
// Fixture helpers -- copies only, never the committed fixture directory
// itself, since a save writes a `.ffp` beside the frames it fused.
// ---------------------------------------------------------------------

/// A controller with two unsaved tabs, each over its own copied fixture
/// frames -- three for tab 0, two for tab 1, so a per-tab assertion cannot
/// pass on a shared frame count. Tab 0 is selected on return.
fn controller_with_two_tabs(name: &str) -> AppController {
    let mut controller = controller_with_frames(&format!("{name}_a"), 3);
    open_mantis64_tab(&mut controller, &format!("{name}_b"), 2);
    controller.select_project(0);
    controller
}

/// A controller with three unsaved tabs, each over its own copied fixture
/// frames -- three, two and four frames, so a per-tab assertion cannot pass
/// on a shared frame count. Tab 0 is selected on return.
fn controller_with_three_tabs(name: &str) -> AppController {
    let mut controller = controller_with_two_tabs(name);
    let root_c = common::tree(&format!("{name}_c_frames"));
    for i in 0..4 {
        write_synthetic_frame(&root_c.join(format!("{i:02}.tif")), 64, false);
    }
    assert!(matches!(
        common::open_and_settle(&mut controller, &[root_c]),
        OpenOutcome::Opened(_)
    ));
    controller.set_align_algorithm("dummy-align");
    controller.select_project(0);
    controller
}

/// Starts a fuse on the active tab and holds it at a pause once the
/// observer has ticked at least one unit of progress -- pausing before any
/// tick would let a later assertion read a held run at `0.0` for reasons
/// this helper does not intend to prove. The run's fuse stage is held for
/// two seconds, so the pause lands before a mantis-64 run can finish.
fn start_and_hold_at_pause(controller: &mut AppController, timeout: Duration) {
    controller.set_slow_run(1, Duration::from_secs(2));
    assert!(controller.start_fuse());
    let start = Instant::now();
    while controller.job_view().fraction <= 0.0 {
        assert!(
            start.elapsed() < timeout,
            "the run never ticked progress within {timeout:?}"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    controller.pause_or_resume();
    assert_eq!(controller.job_view().state, job::RunState::Paused);
}

// ---------------------------------------------------------------------
// A fuse run completes off the UI thread, holds its checkpoint, feeds
// the canvas.
// ---------------------------------------------------------------------

#[test]
fn fuse_runs_to_completion_off_the_ui_thread() {
    let mut controller = controller_with_frames("completion", 3);
    assert!(controller.start_fuse());
    // The call itself must not have blocked: the worker is still doing the
    // actual work the instant control returns to the caller.
    assert!(
        controller.job_running(),
        "start_fuse must return before the run finishes"
    );

    let planes = common::wait_for_settle(&mut controller, Duration::from_secs(120))
        .expect("a completed run must hand back its two materialized planes");
    assert!(planes.0.is_file() && planes.1.is_file());
    assert!(!controller.job_running());
    match controller.job_view().state {
        job::RunState::Fused { .. } => {}
        other => panic!("expected a completed fuse, got {other:?}"),
    }
    assert!(
        controller.pending_divergence().is_none(),
        "a run with no diverged frame asks nothing"
    );
    assert!(
        controller.project_tabs()[0].unsaved,
        "a fused tab stays unsaved until it is saved"
    );
}

// ---------------------------------------------------------------------
// Pause holds the run and releases its workers; resume continues rather
// than restarting, with the unit total unchanged. `control.pause()` is
// requested before the call starts, so the first segment observes it
// before any unit runs; resume runs synchronously inside `paused`, on
// the same worker thread.
// ---------------------------------------------------------------------

struct ResumeOnPause {
    calls: AtomicUsize,
    unit_total_at_pause: Mutex<Option<usize>>,
}

impl StageObserver for ResumeOnPause {
    fn paused(&self, control: &focusforge_core::job::JobControl) {
        self.calls.fetch_add(1, Ordering::SeqCst);
        *self.unit_total_at_pause.lock().unwrap() = Some(control.progress().unit_total);
        control.clear();
    }
}

fn no_align_request(label: &str, frame_count: usize) -> FuseRequest {
    let root = common::tree(label);
    for i in 0..frame_count {
        copy_frame(&root, &format!("{i:02}.tif"), i);
    }
    let frames = (0..frame_count)
        .map(|i| root.join(format!("{i:02}.tif")))
        .collect();
    FuseRequest {
        frames,
        output: FuseOutput::Seal(root.join("project.ffp")),
        scratch_root: common::tree(&format!("{label}_scratch")),
        staging_key: label.to_string(),
        algorithm: registry::find_stack("laplacian").expect("laplacian must be registered"),
        explicit: ParamValues::new(),
        align: None,
        crop: false,
        equalize: None,
        defects: None,
        tile_size: None,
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

/// Forwards to a [`job::GuiObserver`] and records the phase the bar would
/// read the moment the brightness preparation is announced, and the step text
/// it would read the moment the align stage is announced.
struct PhaseAtStage {
    inner: job::GuiObserver,
    at_prepare: Mutex<Option<job::Phase>>,
    at_align: Mutex<Option<Text>>,
}

impl PhaseAtStage {
    fn new() -> Self {
        Self {
            inner: job::GuiObserver::new(),
            at_prepare: Mutex::new(None),
            at_align: Mutex::new(None),
        }
    }
}

impl StageObserver for PhaseAtStage {
    fn stage(&self, stage: pipeline::RunStage) {
        let prepares = matches!(stage, pipeline::RunStage::Prepare { .. });
        let aligns = matches!(stage, pipeline::RunStage::Align { .. });
        StageObserver::stage(&self.inner, stage);
        if prepares {
            let phase = job::progress_phase(self.inner.last_progress().as_ref());
            *self.at_prepare.lock().unwrap() = Some(phase);
        }
        if aligns {
            let progress = self.inner.last_progress();
            let text = job::progress_text(&job::RunState::Running, progress.as_ref());
            *self.at_align.lock().unwrap() = Some(text);
        }
    }

    fn tick(&self, progress: &focusforge_core::job::JobProgress) {
        StageObserver::tick(&self.inner, progress);
    }
}

#[test]
fn the_bar_reads_preparing_from_the_moment_equalization_starts() {
    let mut request = no_align_request("preparing_phase", 3);
    request.equalize = Some(focusforge_core::equalize::EqualizeSettings {
        max_gain: 1.25,
        target_stops: 0.0,
    });
    let observer = PhaseAtStage::new();
    let control = focusforge_core::job::JobControl::new();
    pipeline::run(&request, &observer, control, None).expect("an equalized run completes");
    let at_prepare = observer
        .at_prepare
        .lock()
        .unwrap()
        .expect("an equalized run announces its preparation");
    assert_eq!(
        at_prepare,
        job::Phase::Preparing,
        "the bar must not read Fusing while the brightness gains are estimated"
    );
}

/// Forwards to a [`job::GuiObserver`] and cancels the run from the first
/// tick that reports every frame developed.
struct CancelWhenDeveloped {
    inner: job::GuiObserver,
    control: std::sync::Arc<focusforge_core::job::JobControl>,
}

impl StageObserver for CancelWhenDeveloped {
    fn stage(&self, stage: pipeline::RunStage) {
        StageObserver::stage(&self.inner, stage);
    }

    fn tick(&self, progress: &focusforge_core::job::JobProgress) {
        StageObserver::tick(&self.inner, progress);
        if progress.stage == focusforge_core::job::JobStage::Develop
            && progress.develop_done == progress.develop_total
        {
            self.control.cancel();
        }
    }
}

#[test]
fn a_cancel_as_the_develop_pass_ends_still_reads_developing() {
    let root = common::tree("cancel_developing");
    let samples = (0..64u32 * 64)
        .map(|i| (((i % 64) + (i / 64)) * 8 % 4000) as u16)
        .collect();
    let mut spec = raw_dng::DngSpec::new(12, 64, 4095, [0, 1, 1, 2], samples);
    spec.width = 64;
    spec.height = 64;
    spec.as_shot_neutral = Some([0.5, 1.0, 0.625]);
    let dngs: Vec<_> = (0..4).map(|_| raw_dng::write_dng(&spec, false)).collect();
    let mut request = no_align_request("cancel_developing_request", 0);
    request.frames = dngs.iter().map(|d| d.path().to_path_buf()).collect();
    request.equalize = Some(focusforge_core::equalize::EqualizeSettings {
        max_gain: 4.0,
        target_stops: 0.0,
    });
    request.scratch_root = root.join("scratch");
    request.cache = false;

    let control = focusforge_core::job::JobControl::new();
    let observer = CancelWhenDeveloped {
        inner: job::GuiObserver::new(),
        control: std::sync::Arc::clone(&control),
    };
    let outcome =
        pipeline::run(&request, &observer, control, None).expect("a cancelled run is not an error");
    assert!(matches!(outcome, FuseOutcome::Cancelled { .. }));
    assert_eq!(
        job::progress_phase(observer.inner.last_progress().as_ref()),
        job::Phase::Developing,
        "the cancel card reads the stage the run was in when the cancel landed"
    );
}

/// One `pipeline::run` of `request` through the stage cache under its
/// scratch root: the step text the bar reads when the align stage is
/// announced, and the report's alignment source.
fn align_stage_text(request: &FuseRequest) -> (String, String) {
    let observer = PhaseAtStage::new();
    let cache = focusforge_core::job::StageCache::open(&request.scratch_root)
        .expect("the stage cache opens under the scratch root");
    let outcome = pipeline::run(
        request,
        &observer,
        focusforge_core::job::JobControl::new(),
        Some(&cache),
    )
    .expect("the run completes");
    let FuseOutcome::Completed(report) = outcome else {
        panic!("the run was not cancelled");
    };
    let text = observer
        .at_align
        .lock()
        .unwrap()
        .clone()
        .expect("an aligned run announces its align stage");
    (english(&text), report.align_source.clone())
}

/// `no_align_request` with `dummy-align`, sealing to `name` so a repeat run
/// of the same frames never meets a previous seal.
fn dummy_align_request(label: &str, name: &str) -> FuseRequest {
    let mut request = no_align_request(label, 3);
    request.output = FuseOutput::Seal(request.scratch_root.join(name));
    request.align = Some(pipeline::AlignRequest {
        algorithm: registry::find_align("dummy-align").expect("dummy-align must be registered"),
        explicit: ParamValues::new(),
        lax: false,
    });
    request
}

#[test]
fn a_fusion_only_change_reads_from_cache_while_aligning() {
    let mut request = dummy_align_request("align_hint_cache", "first.ffp");
    assert_eq!(
        align_stage_text(&request),
        (String::new(), "computed".to_string())
    );

    request.output = FuseOutput::Seal(request.scratch_root.join("second.ffp"));
    request
        .explicit
        .insert("levels".to_string(), ParamValue::Int(3));
    assert_eq!(
        align_stage_text(&request),
        ("reused".to_string(), "cached".to_string()),
        "a fusion parameter is not part of the alignment identity"
    );

    request.output = FuseOutput::Seal(request.scratch_root.join("third.ffp"));
    request
        .align
        .as_mut()
        .expect("an aligned request")
        .explicit
        .insert("max-shift".to_string(), ParamValue::Int(8));
    assert_eq!(
        align_stage_text(&request),
        (String::new(), "computed".to_string()),
        "an alignment parameter is"
    );
}

#[test]
fn clearing_the_stage_cache_drops_the_reuse_hint() {
    let mut request = dummy_align_request("align_hint_cleared", "first.ffp");
    assert_eq!(align_stage_text(&request).1, "computed");

    job::clear_stage_cache(&request.scratch_root).expect("the cache clears");
    request.output = FuseOutput::Seal(request.scratch_root.join("second.ffp"));
    assert_eq!(
        align_stage_text(&request),
        (String::new(), "computed".to_string()),
        "a cleared cache leaves nothing to reuse"
    );
}

#[test]
fn pause_then_resume_continues() {
    let request = no_align_request("pause_then_resume", 2);
    let control = focusforge_core::job::JobControl::new();
    control.pause();
    let observer = ResumeOnPause {
        calls: AtomicUsize::new(0),
        unit_total_at_pause: Mutex::new(None),
    };
    let outcome = pipeline::run(&request, &observer, control, None)
        .expect("a run that pauses once and resumes must still complete");
    assert!(
        matches!(outcome, FuseOutcome::Completed(_)),
        "resume must let the same run continue to completion, not abandon it"
    );
    assert_eq!(
        observer.calls.load(Ordering::SeqCst),
        1,
        "paused must fire exactly once for the one segment that paused"
    );
}

/// Per method: a run paused and resumed, and a run fused again after a
/// cancel, both complete with the composite an uninterrupted run holds; the
/// cancel adds no checkpoint and leaves the tab idle.
#[test]
fn settings_journey_pause_resume_and_cancel() {
    let timeout = Duration::from_secs(120);
    let mut controller = controller_with_frames("journey_run_control", 3);
    let methods = [
        ("laplacian", "levels", ParamValue::Int(4)),
        ("weighted-average", "radius", ParamValue::Int(6)),
        ("depth-map", "score-radius", ParamValue::Int(5)),
    ];
    let newest_composite = |c: &AppController| {
        std::fs::read(&c.held_checkpoints().last().expect("a held run").composite)
            .expect("the held composite reads")
    };

    for (id, field, value) in methods {
        controller.set_fuse_algorithm(id);
        controller.set_param_value("fuse", field, value);

        assert!(controller.start_fuse(), "{id}: the reference run starts");
        common::wait_for_settle(&mut controller, timeout);
        let reference = newest_composite(&controller);
        let held = controller.held_checkpoints().len();

        start_and_hold_at_pause(&mut controller, timeout);
        controller.pause_or_resume();
        common::wait_for_settle(&mut controller, timeout);
        assert_eq!(
            controller.held_checkpoints().len(),
            held + 1,
            "{id}: resumed"
        );
        assert_eq!(newest_composite(&controller), reference, "{id}: resumed");

        let reported = controller.notifications().len();
        // Paused straight after the start, not after a progress tick: the
        // worker parks at its first boundary, so a short run cannot finish
        // while the test thread waits for a tick and the cancel lands on it.
        assert!(controller.start_fuse(), "{id}: the cancelled run starts");
        controller.pause_or_resume();
        assert_eq!(controller.job_view().state, job::RunState::Paused);
        controller.cancel_fuse();
        common::wait_for_settle(&mut controller, timeout);
        assert_eq!(
            controller.notifications().len(),
            reported,
            "{id}: a cancelled run reports nothing"
        );
        assert_eq!(controller.job_view().state, job::RunState::Idle, "{id}");
        assert_eq!(
            controller.held_checkpoints().len(),
            held + 1,
            "{id}: cancelled"
        );

        assert!(
            controller.start_fuse(),
            "{id}: fuses again after the cancel"
        );
        common::wait_for_settle(&mut controller, timeout);
        assert_eq!(
            controller.held_checkpoints().len(),
            held + 2,
            "{id}: fused again"
        );
        assert_eq!(
            newest_composite(&controller),
            reference,
            "{id}: after cancel"
        );
    }
}

/// Waits until the bar reads "Fusing" after the preparation and alignment
/// stages, which hold no pause. A freshly started run reads "Fusing" before
/// its first stage report, so the wait first gives the worker a moment to
/// leave that state.
fn wait_until_fusing(controller: &AppController) {
    let start = Instant::now();
    let mut left_fusing = false;
    loop {
        let fusing = controller.job_view().stage_word == Text::new(TextKey::PhaseFusing);
        left_fusing |= !fusing;
        if fusing && (left_fusing || start.elapsed() > Duration::from_secs(1)) {
            return;
        }
        assert!(
            start.elapsed() < Duration::from_secs(60),
            "the run never reached Fusing"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn a_slowed_run_holds_its_floor_and_matches_an_unslowed_run() {
    let timeout = Duration::from_secs(120);
    let mut controller = controller_with_frames("slow_run_floor", 3);
    controller.set_slow_run(2, Duration::from_secs(2));
    let newest_composite = |c: &AppController| {
        std::fs::read(&c.held_checkpoints().last().expect("a held run").composite)
            .expect("the held composite reads")
    };

    assert!(controller.start_fuse(), "run 1 starts");
    common::wait_for_settle(&mut controller, timeout);
    let unslowed = newest_composite(&controller);

    let started = Instant::now();
    assert!(controller.start_fuse(), "run 2 starts");
    common::wait_for_settle(&mut controller, timeout);
    assert!(
        started.elapsed() >= Duration::from_secs(2),
        "the slowed run settled after {:?}",
        started.elapsed()
    );
    assert_eq!(controller.held_checkpoints().len(), 2);
    assert_eq!(
        newest_composite(&controller),
        unslowed,
        "a slowed run must produce the unslowed run's composite"
    );
}

#[test]
fn pause_and_cancel_act_inside_a_slowed_run_and_siblings_keep_their_speed() {
    let timeout = Duration::from_secs(120);
    let floor = Duration::from_secs(20);
    let mut controller = controller_with_frames("slow_run_control", 3);
    controller.set_slow_run(2, floor);

    assert!(controller.start_fuse(), "run 1 starts");
    common::wait_for_settle(&mut controller, timeout);
    let held = controller.held_checkpoints().len();

    let run_2 = Instant::now();
    assert!(controller.start_fuse(), "run 2 starts");
    wait_until_fusing(&controller);
    controller.pause_or_resume();
    assert_eq!(controller.job_view().state, job::RunState::Paused);
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(
        controller.held_checkpoints().len(),
        held,
        "a run paused inside its hold must not complete"
    );
    assert_eq!(controller.job_view().state, job::RunState::Paused);

    // Run 2 has run for at most `ran` -- less if the pause held it -- so
    // its floor still owes at least `floor - ran` after the resume. A cancel
    // that waited out the hold settles no earlier than that, however slow
    // the host; one that acts inside it settles long before.
    let resumed = Instant::now();
    let ran = resumed - run_2;
    controller.pause_or_resume();
    controller.cancel_fuse();
    common::wait_for_settle(&mut controller, timeout);
    let cancelled = resumed.elapsed();
    assert!(
        cancelled < floor.saturating_sub(ran),
        "the cancel waited out the hold: settled {cancelled:?} after the resume, \
         {ran:?} into the {floor:?} floor"
    );
    assert_eq!(controller.job_view().state, job::RunState::Idle);
    assert_eq!(controller.held_checkpoints().len(), held);

    let run_3 = Instant::now();
    assert!(controller.start_fuse(), "run 3 starts");
    common::wait_for_settle(&mut controller, timeout);
    assert!(
        run_3.elapsed() < floor,
        "run 3 took {:?}, as long as the slowed run's floor",
        run_3.elapsed()
    );
    assert_eq!(
        controller.held_checkpoints().len(),
        held + 1,
        "the run after the slowed one is not slowed"
    );
}

#[test]
fn resume_does_not_reset_the_unit_total() {
    let request = no_align_request("resume_unit_total", 2);
    let control = focusforge_core::job::JobControl::new();
    control.pause();
    let observer = ResumeOnPause {
        calls: AtomicUsize::new(0),
        unit_total_at_pause: Mutex::new(None),
    };
    let outcome = pipeline::run(&request, &observer, control, None)
        .expect("a run that pauses once and resumes must still complete");
    let FuseOutcome::Completed(report) = outcome else {
        panic!("expected a completed run");
    };
    let unit_total_at_pause = observer
        .unit_total_at_pause
        .lock()
        .unwrap()
        .expect("paused must have recorded the unit total");
    assert_eq!(
        unit_total_at_pause, report.tiles,
        "resuming must not re-seed a fresh, different unit total"
    );
}

// ---------------------------------------------------------------------
// A cancel shows the `Cancelling` interval until the worker lands, then
// the tab is idle.
// ---------------------------------------------------------------------

#[test]
fn cancel_shows_the_cancelling_interval() {
    let mut controller = controller_with_frames("cancel_interval", 2);
    assert!(controller.start_fuse());
    // The run is still on its worker when the cancel arrives, so the toolbar
    // reads `cancelling` until the worker settles.
    controller.cancel_fuse();
    assert_eq!(controller.job_view().toolbar_run_state, "cancelling");

    common::wait_for_settle(&mut controller, Duration::from_secs(120));
    assert!(!controller.job_running());
    assert_eq!(controller.job_view().state, job::RunState::Idle);
}

// ---------------------------------------------------------------------
// Pause holds a still-aligning run: no progress moves while it is held,
// and a second press lets the same run finish.
// ---------------------------------------------------------------------

#[test]
fn pause_during_alignment_holds_align_progress() {
    // `dummy-align` finishes in microseconds; the real solver on mantis-512
    // frames is what gives the hold something to catch mid-stage.
    // Translation-only chain registration flags frames of this fixture as
    // validation-failed, so the run parks and is kept.
    let mut controller = common::controller_with_frames_from("mantis-512", "pause_align", 3);
    controller.set_align_algorithm("pyramidal-ecc");
    controller.set_param_value("align", "mode", ParamValue::Enum("translation".to_string()));
    controller.set_param_value(
        "align",
        "reference-policy",
        ParamValue::Enum("chain".to_string()),
    );
    assert!(controller.start_fuse());

    let start = Instant::now();
    while !(controller.job_view().state == job::RunState::Running
        && controller.job_view().stage_word == Text::new(TextKey::PhaseAligning))
    {
        assert!(
            start.elapsed() < Duration::from_secs(60),
            "the run never reached the align stage within 60s"
        );
        std::thread::sleep(Duration::from_millis(5));
    }

    controller.pause_or_resume();
    assert_eq!(controller.job_view().state, job::RunState::Paused);

    let held = controller.job_view();
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(
        controller.job_view(),
        held,
        "the align stage's own progress must not move while the hold is in effect"
    );

    controller.pause_or_resume();
    // A paused view shows `Paused` in place of the stage word; the first
    // view after resume reads the progress the hold froze, which must still
    // be the align stage's.
    assert_eq!(
        english(&controller.job_view().stage_word),
        "Aligning",
        "the hold must have landed in the align stage"
    );
    assert!(
        common::wait_for_settle(&mut controller, Duration::from_secs(120)).is_none(),
        "the resumed run parks on the frames the check flags"
    );
    assert!(!controller.job_running());
    controller
        .keep_fused()
        .expect("a resumed run must hand back its fused planes");
    match controller.job_view().state {
        job::RunState::Fused { .. } => {}
        other => panic!("a resumed run must settle as fused, got {other:?}"),
    }
}

// ---------------------------------------------------------------------
// A failed run is reported and retryable.
// ---------------------------------------------------------------------

/// Writes a tiny 3-channel 16-bit TIFF: a diagonal gradient (real gradient
/// information for ECC to lock onto) or a perfectly flat field (zero
/// gradient everywhere, which drives the solver's Hessian singular).
fn write_synthetic_frame(path: &Path, size: u32, flat: bool) {
    let mut writer = TiffWriter::create(
        path,
        TiffSpec {
            width: size,
            height: size,
            samples_per_pixel: 3,
            description: None,
        },
    )
    .unwrap();
    let mut samples = vec![0u16; (size * size * 3) as usize];
    if !flat {
        for y in 0..size {
            for x in 0..size {
                let v = (((x + y) * 65535 / (2 * size.max(1))) & 0xffff) as u16;
                let base = ((y * size + x) * 3) as usize;
                samples[base] = v;
                samples[base + 1] = v;
                samples[base + 2] = v;
            }
        }
    } else {
        samples.fill(32768);
    }
    writer
        .write_tile(Rect::new(0, 0, size, size), &samples)
        .unwrap();
    writer.finish().unwrap();
}

/// Opens a new tab over `frame_count` textured synthetic frames, then
/// overwrites the last one with bytes the TIFF reader refuses, so a fuse of
/// it fails inside the pipeline. The tab becomes active.
fn add_unreadable_tab(controller: &mut AppController, name: &str, frame_count: usize) {
    let root = common::tree(&format!("{name}_frames"));
    for i in 0..frame_count {
        write_synthetic_frame(&root.join(format!("{i:02}.tif")), 64, false);
    }
    assert!(matches!(
        common::open_and_settle(controller, std::slice::from_ref(&root)),
        OpenOutcome::Opened(_)
    ));
    controller.set_align_algorithm("dummy-align");
    std::fs::write(
        root.join(format!("{:02}.tif", frame_count - 1)),
        b"not a tiff",
    )
    .unwrap();
}

/// A controller with one tab over two frames, the second unreadable.
fn controller_with_an_unreadable_frame(name: &str) -> AppController {
    let mut controller = AppController::new();
    controller.set_scratch_root_for_test(common::tree(&format!("{name}_scratch")));
    add_unreadable_tab(&mut controller, name, 2);
    controller
}

/// A controller with one unsaved project over two synthetic frames that
/// `pyramidal-ecc` cannot align: a textured reference and a perfectly flat
/// second frame, whose zero gradient drives the solver's Hessian singular
/// (`focusforge_core::align::ecc`'s own divergence tests use the same
/// construction). Its fuse completes lax and parks, naming `01.tif`. The
/// scratch root is `<name>_scratch` under `CARGO_TARGET_TMPDIR`.
fn controller_with_unalignable_frames(name: &str) -> AppController {
    let root = common::tree(&format!("{name}_frames"));
    write_synthetic_frame(&root.join("00.tif"), 64, false);
    write_synthetic_frame(&root.join("01.tif"), 64, true);
    let mut controller = AppController::new();
    assert!(matches!(
        common::open_and_settle(&mut controller, &[root]),
        OpenOutcome::Opened(_)
    ));
    // The flat frame's zero gradient drives this algorithm's own solver
    // singular.
    controller.set_align_algorithm("pyramidal-ecc");
    controller.set_scratch_root_for_test(common::tree(&format!("{name}_scratch")));
    controller
}

/// Every file under `scratch` that sits in a `held` directory.
fn held_files(scratch: &Path) -> Vec<PathBuf> {
    listing(scratch)
        .into_iter()
        .filter(|p| p.components().any(|c| c.as_os_str() == "held"))
        .filter(|p| scratch.join(p).is_file())
        .collect()
}

/// [`controller_with_unalignable_frames`], fused until its run parks.
/// Returns the controller and its scratch root.
fn parked_controller(name: &str) -> (AppController, PathBuf) {
    let mut controller = controller_with_unalignable_frames(name);
    assert!(controller.start_fuse());
    assert!(
        common::wait_for_settle(&mut controller, Duration::from_secs(60)).is_none(),
        "a parked run feeds the canvas nothing"
    );
    let scratch = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("{name}_scratch"));
    (controller, scratch)
}

#[test]
fn a_diverging_run_parks_naming_the_frame() {
    let (controller, scratch) = parked_controller("parks");
    assert_eq!(controller.job_view().state, job::RunState::Idle);
    assert_eq!(controller.checkpoint_count(), Some(0));
    assert!(controller.job_failure_message().is_none());
    assert_eq!(
        controller.pending_divergence(),
        Some(&["01.tif".to_string()][..])
    );
    assert!(
        !held_files(&scratch).is_empty(),
        "the parked run's files stay on disk until a decision"
    );
}

#[test]
fn keep_commits_a_parked_run_like_a_clean_one() {
    let (mut controller, _) = parked_controller("keep");
    let planes = controller
        .keep_fused()
        .expect("a parked run is there to keep");
    assert_eq!(controller.checkpoint_count(), Some(1));
    assert!(matches!(
        controller.job_view().state,
        job::RunState::Fused { .. }
    ));
    assert!(controller.pending_divergence().is_none());
    let held = controller.held_checkpoints().last().cloned().unwrap();
    assert_eq!(planes, (held.composite.clone(), held.zmap.clone()));
    assert_eq!(controller.materialize_active_tab_planes(), Some(planes));
}

#[test]
fn discard_deletes_a_parked_run() {
    let (mut controller, scratch) = parked_controller("discard");
    controller.discard_fused();
    assert_eq!(controller.checkpoint_count(), Some(0));
    assert_eq!(controller.job_view().state, job::RunState::Idle);
    assert!(controller.pending_divergence().is_none());
    assert_eq!(held_files(&scratch), Vec::<PathBuf>::new());
}

#[test]
fn closing_a_tab_deletes_its_parked_run() {
    let (mut controller, scratch) = parked_controller("close_parked");
    controller.request_close(0);
    assert!(controller.pending_close().is_none());
    assert_eq!(controller.project_tabs().len(), 0);
    assert_eq!(held_files(&scratch), Vec::<PathBuf>::new());
}

#[test]
fn a_parked_run_makes_quit_ask() {
    let (mut controller, _) = parked_controller("quit_parked");
    controller.window_close();
    let copy = controller
        .pending_quit_copy()
        .expect("an undecided run is unsaved work");
    let body = english_phrases(&copy.body);
    assert!(body.starts_with("1 project"), "{body}");
}

#[test]
fn failure_is_reported_and_retryable() {
    let mut controller = controller_with_an_unreadable_frame("failure");
    assert!(controller.start_fuse());
    common::wait_for_settle(&mut controller, Duration::from_secs(60));
    assert!(!controller.job_running());
    let message = controller
        .job_failure_message()
        .expect("a failed run must carry its own message")
        .to_string();
    assert!(
        !message.is_empty(),
        "a failed run's message must not be empty"
    );
    match controller.job_view().state {
        job::RunState::Failed(_) => {}
        other => panic!("expected a failed run, got {other:?}"),
    }

    assert!(controller.retry_fuse(), "a failed run must be retryable");
    assert!(controller.job_running());
    common::wait_for_settle(&mut controller, Duration::from_secs(60));
    assert!(!controller.job_running());
    match controller.job_view().state {
        job::RunState::Failed(_) => {}
        other => {
            panic!("retrying the same unreadable frame must fail the same way, got {other:?}")
        }
    }
}

/// A refused volume is a setup failure whose message keeps the
/// needed-versus-free figures of every short volume.
#[test]
fn run_disk_space_refusal_is_shown() {
    let shortfall = |path: &str, needed, free| pipeline::VolumeShortfall {
        path: PathBuf::from(path),
        dirs: vec![PathBuf::from(path)],
        needed,
        free,
    };
    let refusal = pipeline::PipelineError::DiskSpace(vec![
        shortfall("/scratch/volume", 23_000_000_000, 1_500_000_000),
        shortfall("/output/volume", 7_000_000_000, 2_000_000_000),
    ]);
    let unanswered = pipeline::PipelineError::DiskSpaceQuery {
        path: PathBuf::from("/scratch/volume"),
        source: std::io::Error::other("volume query refused"),
    };
    for (error, wanted) in [
        (
            refusal,
            vec![
                "/scratch/volume",
                "23000000000 bytes",
                "1500000000 bytes",
                "/output/volume",
                "7000000000 bytes",
                "2000000000 bytes",
            ],
        ),
        (unanswered, vec!["/scratch/volume", "volume query refused"]),
    ] {
        let operation = job::FailedOperation::from(&error);
        assert_eq!(operation, job::FailedOperation::Setup);
        assert_eq!(
            focusforge_gui::texts::english(&operation.summary()),
            "Setup failed"
        );
        let text = error.to_string();
        for want in wanted {
            assert!(text.contains(want), "{want:?} missing from {text}");
        }
    }
}

/// The failure toast's short summary follows the error's typed variant, not
/// which `JobStage` the control happened to read: setup (a corrupted
/// frame), alignment (the solver singular) and fusion (a scratch root that
/// cannot stage) each append a notification naming the operation that
/// actually failed, with the tab's own full message unchanged inside it.
#[test]
fn failure_summary_names_the_failed_operation() {
    // A GUI fuse no longer fails on a per-frame alignment divergence (lax
    // mode parks it instead, see `controller_with_unalignable_frames`'s own
    // doc comment), so the `Align` classification is checked directly against
    // the error variant it actually comes from -- the solver's `Err` in
    // `pipeline::run` -- rather than through an end-to-end GUI run.
    let alignment_operation;
    let alignment_summary;
    {
        let operation = job::FailedOperation::from(&pipeline::PipelineError::Align(
            "synthetic alignment failure".to_string(),
        ));
        alignment_operation = operation;
        alignment_summary = focusforge_gui::texts::english(&operation.summary());
        assert_eq!(alignment_operation, job::FailedOperation::Alignment);
    }

    let setup_summary;
    {
        let root = common::tree("summary_setup_frames");
        copy_frame(&root, "00.tif", 0);
        copy_frame(&root, "01.tif", 1);
        let mut controller = AppController::new();
        assert!(matches!(
            common::open_and_settle(&mut controller, std::slice::from_ref(&root)),
            OpenOutcome::Opened(_)
        ));
        controller.set_scratch_root_for_test(common::tree("summary_setup_scratch"));
        // Still a file, so the missing-frame refusal never fires -- the
        // failure has to come from actually opening it.
        std::fs::write(root.join("01.tif"), b"not a tiff any more").unwrap();
        assert!(controller.start_fuse());
        common::wait_for_settle(&mut controller, Duration::from_secs(60));
        let message = controller
            .job_failure_message()
            .expect("a corrupted frame must fail the run")
            .to_string();
        let notification = controller
            .notifications()
            .last()
            .expect("the failed run must append a notification");
        assert_eq!(notification.detail.as_deref(), Some(message.as_str()));
        assert_eq!(
            focusforge_gui::texts::english(&notification.title),
            "Setup failed"
        );
        setup_summary = "Setup failed".to_string();
    }

    let fusion_summary;
    {
        let mut controller = controller_with_frames("summary_fusion", 2);
        let scratch_parent = common::tree("summary_fusion_scratch");
        let scratch_root = scratch_parent.join("as-file");
        std::fs::write(&scratch_root, b"not a directory").unwrap();
        controller.set_scratch_root_for_test(scratch_root);
        assert!(controller.start_fuse());
        common::wait_for_settle(&mut controller, Duration::from_secs(60));
        let message = controller
            .job_failure_message()
            .expect("a scratch root that is a file must fail staging")
            .to_string();
        let notification = controller
            .notifications()
            .last()
            .expect("the failed run must append a notification");
        assert_eq!(notification.detail.as_deref(), Some(message.as_str()));
        // The staging directory is made after preparation and alignment, but
        // before the fuse stage is announced, so the phase the last progress
        // sample names (Preparing, Aligning or Fusing) depends on whether the
        // poll thread ticked in between. Title and card stage must agree on it
        // whichever it was, and it is never a setup or alignment failure.
        let cards = controller.project_cards();
        let card = cards
            .iter()
            .find(|card| card.kind == "failed")
            .expect("the failed run must leave a failed card");
        let stage = english(card.stage.as_ref().expect("a failed card names its stage"));
        let title = match stage.as_str() {
            "Failed while preparing" => "Preparing failed",
            "Failed while fusing" => "Fusing failed",
            other => panic!("a staging failure must read as preparing or fusing, got {other:?}"),
        };
        assert_eq!(focusforge_gui::texts::english(&notification.title), title);
        fusion_summary = title.to_string();
    }

    let mut summaries = vec![alignment_summary, setup_summary, fusion_summary];
    summaries.sort_unstable();
    summaries.dedup();
    assert_eq!(
        summaries.len(),
        3,
        "the three summaries must be pairwise distinct"
    );
}

/// The lead names the file the error text names -- here the last of four
/// frames, not a fixed index -- with no TIFF detail, and the raw error follows
/// on the next line while the tab's own message and the card's reason stay raw.
#[test]
fn a_failed_run_names_the_damaged_file_first() {
    let mut controller = AppController::new();
    controller.set_scratch_root_for_test(common::tree("lead_scratch"));
    add_unreadable_tab(&mut controller, "lead", 4);
    assert!(controller.start_fuse());
    common::wait_for_settle(&mut controller, Duration::from_secs(60));
    let raw = controller
        .job_failure_message()
        .expect("a failed run must carry its own message")
        .to_string();
    let record = controller
        .notifications()
        .last()
        .expect("the failed run must append a notification");
    let lead = focusforge_gui::texts::english(&record.message);
    assert_eq!(lead, "03.tif can't be read. It may be damaged or changed.");
    for banned in ["IFD", "tag", "/"] {
        assert!(!lead.contains(banned), "{banned:?} in {lead:?}");
    }
    assert_eq!(record.detail.as_ref(), Some(&raw), "the raw error follows");
    let cards = controller.project_cards();
    assert_eq!(cards[0].reason, Some(Text::plain(raw)));
}

/// A worker that stops without a pipeline error names no file; its record
/// leads with the phase it stopped in, and title and stage agree.
#[test]
fn a_stopped_worker_failure_reads_plainly() {
    let frames = vec![
        PathBuf::from("/frames/00.tif"),
        PathBuf::from("/frames/01.tif"),
    ];
    let settled = job::settle(
        Err(Box::new("worker panic")),
        &frames,
        &job::GuiObserver::default(),
        Path::new("/work"),
    );
    assert_eq!(settled.failed_file, None);
    let operation = settled
        .operation
        .expect("a failed settle names its operation");
    let copy = job::failure_copy(
        operation,
        job::Phase::Fusing,
        settled.failed_file.as_deref(),
        settled.disk_full,
    );
    assert_eq!(
        focusforge_gui::texts::english(&copy.lead),
        "The run stopped while fusing."
    );
    assert_eq!(focusforge_gui::texts::english(&copy.title), "Fusing failed");
    assert_eq!(english(&copy.stage), "Failed while fusing");
}

/// A run that fails with `error`, settled against the scratch root `/work`.
fn settled_failure(error: pipeline::PipelineError) -> job::Settled {
    job::settle(
        Ok(Err(error)),
        &[],
        &job::GuiObserver::default(),
        Path::new("/work"),
    )
}

/// A full disk anywhere in the error's source chain leads the failure with the
/// working folder's disk, and a refusal reads the same texts as before.
// tier: synthetic; layer: GUI controller
#[test]
fn settle_disk_full() {
    use focusforge_core::job::ResumeError;
    use focusforge_core::tile::TileError;
    use std::io::{Error, ErrorKind};

    let io = |kind| Error::new(kind, "device is full");
    let wrapped = |kind| -> [(&str, pipeline::PipelineError); 3] {
        [
            (
                "Io",
                pipeline::PipelineError::Io {
                    text: "device is full".into(),
                    source: io(kind),
                },
            ),
            (
                "Resume",
                pipeline::PipelineError::Resume(ResumeError::Io {
                    path: PathBuf::from("/work/resume"),
                    source: io(kind),
                }),
            ),
            (
                "Tile(Scratch)",
                pipeline::PipelineError::Tile(TileError::Scratch {
                    path: PathBuf::from("/work/tiles"),
                    source: io(kind),
                }),
            ),
        ]
    };
    for (name, error) in wrapped(ErrorKind::StorageFull) {
        let text = error.to_string();
        let settled = settled_failure(error);
        assert!(settled.disk_full, "{name}: the full disk is found");
        assert!(settled.disk_trouble(), "{name}");
        assert_eq!(
            settled.state,
            job::RunState::Failed(text),
            "{name}: the raw text is unchanged"
        );
        let operation = settled
            .operation
            .expect("a failed settle names its operation");
        let copy = job::failure_copy(operation, job::Phase::Fusing, None, settled.disk_full);
        assert_eq!(
            english(&copy.lead),
            "The disk that holds the working folder is full.",
            "{name}"
        );
        assert_eq!(english(&copy.title), "Fusing failed", "{name}: title stays");
    }
    for (name, error) in wrapped(ErrorKind::PermissionDenied) {
        let settled = settled_failure(error);
        assert!(!settled.disk_full, "{name}: another kind is no full disk");
        assert!(!settled.disk_trouble(), "{name}");
        let copy = job::failure_copy(
            settled
                .operation
                .expect("a failed settle names its operation"),
            job::Phase::Fusing,
            None,
            settled.disk_full,
        );
        assert_eq!(
            english(&copy.lead),
            "The run stopped while fusing.",
            "{name}"
        );
    }
    let io_text = pipeline::PipelineError::Io {
        text: "creating /x: nope".into(),
        source: io(ErrorKind::PermissionDenied),
    }
    .to_string();
    assert_eq!(io_text, "creating /x: nope", "the Io text is its own");
}

/// The working folder's action goes where the working folder is short and
/// nowhere else: a refusal lists the folder in its shortfall's `dirs`.
// tier: synthetic; layer: GUI controller
#[test]
fn disk_space_action() {
    let shortfall = |path: &str, dirs: &[&str]| pipeline::VolumeShortfall {
        path: PathBuf::from(path),
        // Absolute, as the free-space check records them: Windows adds the drive.
        dirs: dirs
            .iter()
            .map(|dir| std::path::absolute(dir).unwrap())
            .collect(),
        needed: 10,
        free: 1,
    };
    let refused = |shortfalls| settled_failure(pipeline::PipelineError::DiskSpace(shortfalls));

    let one_volume = refused(vec![shortfall("/work", &["/work", "/out"])]);
    assert!(
        one_volume.working_folder_short && one_volume.disk_trouble(),
        "scratch and output on one volume"
    );
    let two_volumes = refused(vec![
        shortfall("/out", &["/out"]),
        shortfall("/work", &["/work"]),
    ]);
    assert!(
        two_volumes.working_folder_short,
        "scratch on its own volume"
    );
    let output_only = refused(vec![shortfall("/out", &["/out"])]);
    assert!(
        !output_only.working_folder_short && !output_only.disk_trouble(),
        "the output volume alone is not the working folder"
    );
    let sibling = refused(vec![shortfall("/", &["/workshop"])]);
    assert!(
        !sibling.working_folder_short,
        "a name that merely starts with it"
    );
    let other = settled_failure(pipeline::PipelineError::Input("bad".into()));
    assert!(!other.working_folder_short && !other.disk_full && !other.disk_trouble());
    let unanswered = settled_failure(pipeline::PipelineError::DiskSpaceQuery {
        path: PathBuf::from("/work"),
        source: std::io::Error::other("no answer"),
    });
    assert!(
        !unanswered.disk_trouble(),
        "an unanswered query is no shortage"
    );

    // The window: a refused run's record carries the action (the developed
    // store's low-space record is checked in
    // `raw_store_without_disk_space_falls_back_to_develop`).
    let mut controller = controller_with_frames("disk_space_action", 2);
    controller.set_free_space_probe_for_test(Arc::new(|_| {
        Ok(pipeline::VolumeSpace {
            volume: "work".into(),
            free: 0,
        })
    }));
    assert!(controller.start_fuse());
    common::wait_for_settle(&mut controller, Duration::from_secs(60));
    let record = controller
        .notifications()
        .iter()
        .find(|n| n.kind == focusforge_gui::notifications::Kind::Failure)
        .expect("the refused run leaves a failure record");
    assert_eq!(
        record.action,
        Some(focusforge_gui::notifications::NotificationAction::ChangeWorkingFolder)
    );
    assert_eq!(english(&record.title), "Setup failed");
}

#[test]
fn the_failure_message_names_the_frame() {
    let mut controller = controller_with_an_unreadable_frame("message");
    assert!(controller.start_fuse());
    common::wait_for_settle(&mut controller, Duration::from_secs(60));
    assert!(!controller.job_running());
    let message = controller
        .job_failure_message()
        .expect("a failed run must carry its own message")
        .to_string();
    assert!(
        message.contains("01.tif"),
        "message must name the unreadable frame's file name, got: {message}"
    );
}

// ---------------------------------------------------------------------
// The phase vocabulary is derivable from what the engine reports.
// ---------------------------------------------------------------------

#[test]
fn phases_map_onto_engine_stages() {
    use focusforge_core::job::{JobProgress, JobStage};
    use focusforge_gui::job::{Phase, RunState, current_phase};

    let aligning = JobProgress {
        stage: JobStage::Align,
        units_done: 0,
        unit_total: 0,
        align_done: 0,
        align_total: 0,
        prepare_done: 0,
        prepare_total: 0,
        develop_done: 0,
        develop_total: 0,
    };
    assert_eq!(
        current_phase(&RunState::Running, Some(&aligning)),
        Some(Phase::Aligning),
        "the engine's own Align stage must map onto the Aligning phase"
    );

    let fusing = JobProgress {
        stage: JobStage::Fuse,
        units_done: 2,
        unit_total: 10,
        align_done: 0,
        align_total: 0,
        prepare_done: 0,
        prepare_total: 0,
        develop_done: 0,
        develop_total: 0,
    };
    assert_eq!(
        current_phase(&RunState::Running, Some(&fusing)),
        Some(Phase::Fusing)
    );

    let sealing = JobProgress {
        stage: JobStage::Fuse,
        units_done: 10,
        unit_total: 10,
        align_done: 0,
        align_total: 0,
        prepare_done: 0,
        prepare_total: 0,
        develop_done: 0,
        develop_total: 0,
    };
    assert_eq!(
        current_phase(&RunState::Running, Some(&sealing)),
        Some(Phase::Writing),
        "a completed fuse stage with no engine stage of its own for the seal reads as Writing"
    );

    // No phase is fabricated for a state the engine never reported a
    // progress snapshot for.
    assert_eq!(current_phase(&RunState::Running, None), Some(Phase::Fusing));
    assert_eq!(current_phase(&RunState::Idle, None), None);
    assert_eq!(current_phase(&RunState::Paused, None), None);
}

// ---------------------------------------------------------------------
// The align stage's step text and bar fraction carry the live frame count.
// ---------------------------------------------------------------------

fn align_progress(align_done: usize, align_total: usize) -> focusforge_core::job::JobProgress {
    use focusforge_core::job::JobStage;
    focusforge_core::job::JobProgress {
        stage: JobStage::Align,
        units_done: 0,
        unit_total: 0,
        align_done,
        align_total,
        prepare_done: 0,
        prepare_total: 0,
        develop_done: 0,
        develop_total: 0,
    }
}

fn fuse_progress(units_done: usize, unit_total: usize) -> focusforge_core::job::JobProgress {
    use focusforge_core::job::JobStage;
    focusforge_core::job::JobProgress {
        stage: JobStage::Fuse,
        units_done,
        unit_total,
        align_done: 0,
        align_total: 0,
        prepare_done: 0,
        prepare_total: 0,
        develop_done: 0,
        develop_total: 0,
    }
}

#[test]
fn align_progress_text_counts_frames() {
    use focusforge_gui::job::{RunState, progress_text};

    let three_of_eight = align_progress(3, 8);
    assert_eq!(
        english(&progress_text(&RunState::Running, Some(&three_of_eight))),
        "3 of 8"
    );

    let forty_two_of_sixty_one = align_progress(42, 61);
    assert_eq!(
        english(&progress_text(
            &RunState::Running,
            Some(&forty_two_of_sixty_one)
        )),
        "42 of 61"
    );
}

#[test]
fn fuse_progress_text_is_the_percent_of_tiles_fused() {
    use focusforge_gui::job::{RunState, progress_text};

    for (done, total, expected) in [
        (0, 10, "0%"),
        (4, 10, "40%"),
        (9, 10, "90%"),
        (175, 176, "99%"),
        (0, 1, "0%"),
        (0, 0, ""),
        (10, 10, ""),
        (11, 10, ""),
    ] {
        assert_eq!(
            english(&progress_text(
                &RunState::Running,
                Some(&fuse_progress(done, total))
            )),
            expected,
            "a running fuse snapshot at {done}/{total}"
        );
    }

    for state in [
        RunState::Idle,
        RunState::Queued { position: 1 },
        RunState::Paused,
        RunState::Cancelling,
        RunState::Failed("stopped".into()),
        RunState::Fused {
            at: "now".into(),
            unaligned: 0,
        },
    ] {
        assert_eq!(
            english(&progress_text(&state, Some(&fuse_progress(4, 10)))),
            "",
            "a mid-fuse snapshot must render no count in {state:?}"
        );
    }
}

#[test]
fn write_progress_text_is_the_name_only() {
    use focusforge_gui::job::{RunState, progress_text};

    let writing = fuse_progress(10, 10);
    assert_eq!(
        english(&progress_text(&RunState::Running, Some(&writing))),
        ""
    );
}

#[test]
fn the_phase_line_and_the_cancelled_stage_are_keys() {
    use TextKey::*;
    use focusforge_gui::job::{Phase, RunState, cancelled_stage, phase_line};

    let line = |snapshot| phase_line(&RunState::Running, Some(&snapshot));
    let bare = |key| Some(Text::new(key));
    let counted = |key| Some(Text::new(key).value("3").value("8"));
    assert_eq!(line(develop_progress(3, 8)), counted(LineDevelopingStep));
    assert_eq!(line(develop_progress(0, 0)), bare(LineDeveloping));
    assert_eq!(line(prepare_progress(3, 8)), counted(LinePreparingStep));
    assert_eq!(line(prepare_progress(0, 0)), bare(LinePreparing));
    assert_eq!(line(align_progress(3, 8)), counted(LineAligningStep));
    assert_eq!(line(align_progress(0, 0)), bare(LineAligningReused));
    assert_eq!(
        line(fuse_progress(4, 10)),
        Some(Text::new(LineFusingPercent).value("40"))
    );
    assert_eq!(line(fuse_progress(0, 0)), bare(LineFusing));
    assert_eq!(phase_line(&RunState::Running, None), bare(LineFusing));
    assert_eq!(line(fuse_progress(10, 10)), bare(LineFinishing));
    assert_eq!(
        phase_line(&RunState::Paused, Some(&fuse_progress(4, 10))),
        None
    );

    for (phase, key) in [
        (Phase::Developing, CardStoppedDeveloping),
        (Phase::Preparing, CardStoppedPreparing),
        (Phase::Aligning, CardStoppedAligning),
        (Phase::Fusing, CardStoppedFusing),
        (Phase::Writing, CardStoppedFinishing),
    ] {
        assert_eq!(cancelled_stage(phase), Text::new(key), "{phase:?}");
    }
}

#[test]
fn progress_phase_names_the_preparation_pass() {
    use focusforge_core::job::{JobProgress, JobStage};
    use focusforge_gui::job::{Phase, RunState, phase_line, progress_phase, progress_text};

    // A finished-looking unit count must not read as `Writing`.
    for (done, total) in [(0, 0), (3, 3), (7, 7)] {
        let preparing = JobProgress {
            stage: JobStage::Prepare,
            units_done: done,
            unit_total: total,
            ..fuse_progress(0, 0)
        };
        assert_eq!(progress_phase(Some(&preparing)), Phase::Preparing);
        assert_eq!(
            english(&progress_text(&RunState::Running, Some(&preparing))),
            ""
        );
        assert_eq!(
            phase_line(&RunState::Running, Some(&preparing))
                .map(|line| english(&line))
                .as_deref(),
            Some("preparing")
        );
    }
}

fn prepare_progress(
    prepare_done: usize,
    prepare_total: usize,
) -> focusforge_core::job::JobProgress {
    focusforge_core::job::JobProgress {
        stage: focusforge_core::job::JobStage::Prepare,
        prepare_done,
        prepare_total,
        ..fuse_progress(0, 0)
    }
}

#[test]
fn prepare_progress_names_the_frame_count_and_fills_the_bar() {
    use focusforge_gui::job::{Phase, RunState, bar_fraction, phase_line, progress_text};

    for (done, total) in [(3, 8), (42, 61), (0, 5)] {
        let snapshot = prepare_progress(done, total);
        assert_eq!(
            english(&progress_text(&RunState::Running, Some(&snapshot))),
            format!("{done} of {total}")
        );
        assert_eq!(
            phase_line(&RunState::Running, Some(&snapshot))
                .map(|line| english(&line))
                .as_deref(),
            Some(format!("preparing, {done} of {total}").as_str())
        );
        assert_eq!(bar_fraction(Some(&snapshot)), done as f32 / total as f32);
        assert_eq!(Phase::Preparing.frames(&snapshot), Some((done, total)));
    }
}

fn develop_progress(
    develop_done: usize,
    develop_total: usize,
) -> focusforge_core::job::JobProgress {
    focusforge_core::job::JobProgress {
        stage: focusforge_core::job::JobStage::Develop,
        develop_done,
        develop_total,
        ..fuse_progress(0, 0)
    }
}

#[test]
fn develop_progress_names_the_frame_count_and_fills_the_bar() {
    use focusforge_gui::job::{
        Phase, RunState, bar_fraction, phase_line, progress_phase, progress_text, stage_word,
    };

    for (done, total) in [(3, 8), (20, 20), (0, 5)] {
        let snapshot = develop_progress(done, total);
        assert_eq!(progress_phase(Some(&snapshot)), Phase::Developing);
        assert_eq!(
            english(&stage_word(&RunState::Running, Some(&snapshot))),
            "Developing"
        );
        assert_eq!(
            english(&progress_text(&RunState::Running, Some(&snapshot))),
            format!("{done} of {total}")
        );
        assert_eq!(
            phase_line(&RunState::Running, Some(&snapshot))
                .map(|line| english(&line))
                .as_deref(),
            Some(format!("developing, {done} of {total}").as_str())
        );
        assert_eq!(bar_fraction(Some(&snapshot)), done as f32 / total as f32);
        assert_eq!(Phase::Developing.frames(&snapshot), Some((done, total)));
    }
}

#[test]
fn developing_hands_over_to_the_next_phase_from_zero() {
    use focusforge_gui::job::{Phase, bar_fraction, progress_phase};

    let finished = develop_progress(8, 8);
    assert_eq!(bar_fraction(Some(&finished)), 1.0);
    // The finished tally keeps its total, but a later stage ignores it.
    let preparing = focusforge_core::job::JobProgress {
        develop_done: 8,
        develop_total: 8,
        ..prepare_progress(0, 8)
    };
    assert_eq!(progress_phase(Some(&preparing)), Phase::Preparing);
    assert_eq!(bar_fraction(Some(&preparing)), 0.0);
    let fusing = focusforge_core::job::JobProgress {
        develop_done: 8,
        develop_total: 8,
        ..fuse_progress(0, 10)
    };
    assert_eq!(progress_phase(Some(&fusing)), Phase::Fusing);
    assert_eq!(bar_fraction(Some(&fusing)), 0.0);
    assert_eq!(Phase::Developing.frames(&develop_progress(0, 0)), None);
}

#[test]
fn develop_stage_announcement_records_the_frame_total() {
    use focusforge_core::job::JobStage;
    use focusforge_core::pipeline::{RunStage, StageObserver};

    let observer = job::GuiObserver::new();
    observer.stage(RunStage::Develop { frames: 9 });
    let recorded = observer.last_progress().expect("a Develop snapshot");
    assert_eq!(recorded.stage, JobStage::Develop);
    assert_eq!((recorded.develop_done, recorded.develop_total), (0, 9));
    assert_eq!(job::progress_phase(Some(&recorded)), job::Phase::Developing);
}

#[test]
fn prepare_stage_announcement_records_the_unit_total() {
    use focusforge_core::job::JobStage;
    use focusforge_core::pipeline::{RunStage, StageObserver};

    let observer = job::GuiObserver::new();
    observer.stage(RunStage::Prepare {
        frames: 7,
        units: 21,
        source: focusforge_core::pipeline::PrepareSource::Computed,
    });
    let recorded = observer.last_progress().expect("a Prepare snapshot");
    assert_eq!(recorded.stage, JobStage::Prepare);
    assert_eq!((recorded.prepare_done, recorded.prepare_total), (0, 21));
    assert_eq!(
        job::phase_line(&job::RunState::Running, Some(&recorded))
            .map(|line| english(&line))
            .as_deref(),
        Some("preparing, 0 of 21")
    );
}

#[test]
fn a_cached_alignment_reads_as_reused() {
    use focusforge_core::job::JobStage;
    use focusforge_core::pipeline::{AlignSource, RunStage, StageObserver};
    use focusforge_gui::job::{RunState, bar_fraction, phase_line, progress_text, stage_word};

    let cached = || RunStage::Align {
        frames: 9,
        source: AlignSource::Cached,
    };
    let alone = job::GuiObserver::new();
    alone.stage(cached());
    let after_prepare = job::GuiObserver::new();
    after_prepare.stage(RunStage::Prepare {
        frames: 5,
        units: 5,
        source: focusforge_core::pipeline::PrepareSource::Computed,
    });
    after_prepare.stage(cached());

    for observer in [&alone, &after_prepare] {
        let snapshot = observer.last_progress().expect("an Align snapshot");
        assert_eq!(snapshot.stage, JobStage::Align);
        assert_eq!(snapshot.align_total, 0);
        let running = RunState::Running;
        assert_eq!(english(&stage_word(&running, Some(&snapshot))), "Aligning");
        assert_eq!(english(&progress_text(&running, Some(&snapshot))), "reused");
        assert_eq!(bar_fraction(Some(&snapshot)), 0.0);
        assert_eq!(
            phase_line(&running, Some(&snapshot))
                .map(|line| english(&line))
                .as_deref(),
            Some("aligning, reused")
        );
        for held in [RunState::Paused, RunState::Cancelling] {
            assert_eq!(english(&progress_text(&held, Some(&snapshot))), "");
        }
    }
}

#[test]
fn a_computed_alignment_shows_no_reuse_text() {
    use focusforge_core::job::JobStage;
    use focusforge_core::pipeline::{AlignSource, RunStage, StageObserver};
    use focusforge_gui::job::{RunState, progress_text};

    let observer = job::GuiObserver::new();
    observer.stage(RunStage::Prepare {
        frames: 8,
        units: 8,
        source: focusforge_core::pipeline::PrepareSource::Computed,
    });
    observer.stage(RunStage::Align {
        frames: 8,
        source: AlignSource::Computed,
    });
    let last = observer
        .last_progress()
        .expect("the Prepare snapshot stays");
    assert_eq!(last.stage, JobStage::Prepare);

    assert_eq!(
        english(&progress_text(
            &RunState::Running,
            Some(&align_progress(3, 8))
        )),
        "3 of 8"
    );
    assert_eq!(
        english(&progress_text(
            &RunState::Running,
            Some(&fuse_progress(2, 10))
        )),
        "20%"
    );
    assert_eq!(english(&progress_text(&RunState::Running, None)), "");
}

#[test]
fn align_bar_fraction_follows_the_frame_count() {
    use focusforge_gui::job::bar_fraction;

    assert_eq!(bar_fraction(Some(&align_progress(0, 8))), 0.0);
    assert_eq!(bar_fraction(Some(&align_progress(1, 8))), 1.0 / 8.0);
    assert_eq!(bar_fraction(Some(&align_progress(7, 8))), 7.0 / 8.0);

    // The first fuse-stage snapshot follows the fuse units again.
    let fusing = fuse_progress(2, 10);
    assert_eq!(bar_fraction(Some(&fusing)), 0.2);
}

#[test]
fn progress_text_without_a_total_is_the_name_only() {
    use focusforge_gui::job::{RunState, bar_fraction, progress_text};

    // A cached alignment: `stage == Align`, but `align_total == 0` (no
    // computed stage set a total) -- the reuse text, never `0 of <n>`, and
    // never a rendered `0 of 0`.
    let cached = align_progress(0, 0);
    assert_eq!(
        english(&progress_text(&RunState::Running, Some(&cached))),
        "reused"
    );
    assert_eq!(bar_fraction(Some(&cached)), 0.0);

    // A fuse snapshot with no total yet -- the plan's totals not credited --
    // renders no count, never `0 of 0` or `0 of N` with no basis.
    let no_total = fuse_progress(0, 0);
    assert_eq!(
        english(&progress_text(&RunState::Running, Some(&no_total))),
        ""
    );

    // A fuse snapshot that still carries a finished align stage's `8/8`
    // counts tiles, never the align stage's frames -- only Aligning counts
    // frames.
    let mut finished_align_then_fusing = fuse_progress(0, 10);
    finished_align_then_fusing.align_done = 8;
    finished_align_then_fusing.align_total = 8;
    assert_eq!(
        english(&progress_text(
            &RunState::Running,
            Some(&finished_align_then_fusing)
        )),
        "0%"
    );
}

#[test]
fn progress_text_never_names_a_step() {
    use focusforge_gui::job::{RunState, progress_text};

    let states = [
        RunState::Idle,
        RunState::Running,
        RunState::Paused,
        RunState::Cancelling,
        RunState::Failed("stopped".to_string()),
        RunState::Fused {
            at: "12:00".to_string(),
            unaligned: 0,
        },
        RunState::Queued { position: 2 },
    ];
    let snapshots = [
        None,
        Some(align_progress(0, 0)),
        Some(align_progress(3, 8)),
        Some(fuse_progress(0, 0)),
        Some(fuse_progress(0, 10)),
        Some(fuse_progress(4, 10)),
        Some(fuse_progress(10, 10)),
    ];
    for state in &states {
        for snapshot in &snapshots {
            let text = english(&progress_text(state, snapshot.as_ref()));
            assert!(
                !text.contains("step"),
                "{state:?} over {snapshot:?} must never render the word 'step': {text:?}"
            );
        }
    }
}

// tier: synthetic; layer: GUI controller
#[test]
fn stage_word_and_progress_text_return_a_key_and_values() {
    use TextKey::*;
    use focusforge_gui::job::{RunState, progress_text, stage_word};

    let running = RunState::Running;
    for (progress, key) in [
        (Some(develop_progress(3, 8)), PhaseDeveloping),
        (Some(prepare_progress(3, 8)), PhasePreparing),
        (Some(align_progress(3, 8)), PhaseAligning),
        (Some(fuse_progress(4, 10)), PhaseFusing),
        (Some(fuse_progress(10, 10)), PhaseFinishing),
        (None, PhaseFusing),
    ] {
        assert_eq!(stage_word(&running, progress.as_ref()), Text::new(key));
    }

    let none = Text::plain("");
    let fused = RunState::Fused {
        at: "14:05".to_string(),
        unaligned: 0,
    };
    for (state, word) in [
        (RunState::Paused, Text::new(RunPaused)),
        (RunState::Cancelling, Text::new(RunCancelling)),
        (RunState::Failed("stopped".into()), Text::new(RunFailed)),
        (RunState::Idle, none.clone()),
        (fused, Text::new(RunFusedAt).value("14:05")),
        (
            RunState::Queued { position: 1 },
            Text::new(RunQueued).value("1"),
        ),
        (
            RunState::Queued { position: 3 },
            Text::new(RunQueued).value("3"),
        ),
    ] {
        assert_eq!(stage_word(&state, None), word, "{state:?}");
    }

    for (progress, step) in [
        (
            develop_progress(3, 8),
            Text::new(StepOf).value("3").value("8"),
        ),
        (
            align_progress(3, 8),
            Text::new(StepOf).value("3").value("8"),
        ),
        (align_progress(0, 0), Text::new(StepReused)),
        (fuse_progress(4, 10), Text::new(StepPercent).value("40")),
        (fuse_progress(10, 10), none),
    ] {
        assert_eq!(progress_text(&running, Some(&progress)), step);
    }
}

// ---------------------------------------------------------------------
// A live run disables the panel as a whole and arms only the
// transport; with no run, `Fuse stack` is refused while a field is in
// violation.
// ---------------------------------------------------------------------

#[test]
fn running_disables_the_panel_and_arms_only_the_transport() {
    let mut controller = controller_with_frames("panel_disable", 3);
    assert!(!controller.job_running());
    assert!(controller.start_fuse());
    assert!(
        controller.job_running(),
        "the panel's own whole-panel disable reads this flag"
    );
    assert_eq!(controller.job_view().toolbar_run_state, "running");
    common::wait_for_settle(&mut controller, Duration::from_secs(120));
    assert!(!controller.job_running());
}

#[test]
fn fuse_stack_is_refused_while_a_field_is_in_violation() {
    let mut controller = controller_with_frames("refused_in_violation", 2);
    controller.set_align_algorithm("pyramidal-ecc");
    let ecc = registry::find_align("pyramidal-ecc").unwrap();
    let max_iterations_id = ecc
        .params()
        .iter()
        .find(|d| d.id == "max-iterations")
        .expect("max-iterations must exist on pyramidal-ecc")
        .id
        .clone();
    controller.set_param_text("align", &max_iterations_id, "not-a-number");

    assert!(
        !controller.start_fuse(),
        "a field in violation must refuse the run"
    );
    assert!(!controller.job_running());
}

// ---------------------------------------------------------------------
// Re-fusing an already-saved tab runs the pipeline again and holds a new
// checkpoint, which the next save appends to the same file.
// ---------------------------------------------------------------------

#[test]
fn re_fusing_an_opened_tab_appends_a_checkpoint() {
    let mut controller = controller_with_frames("reopen_appends", 2);
    assert!(controller.start_fuse());
    common::wait_for_settle(&mut controller, Duration::from_secs(120));
    let project_path = save_to_proposed(&mut controller);
    assert!(
        !controller.project_tabs()[0].unsaved,
        "a save opens the written project"
    );

    assert!(
        controller.start_fuse(),
        "pressing Fuse stack on an Opened tab must run the pipeline again"
    );
    assert!(controller.job_running());
    common::wait_for_settle(&mut controller, Duration::from_secs(120));
    assert!(!controller.job_running());
    match controller.job_view().state {
        job::RunState::Fused { .. } => {}
        other => panic!("expected a completed re-fuse, got {other:?}"),
    }
    assert_eq!(controller.checkpoint_count(), Some(2));
    assert!(
        controller.project_tabs()[0].unsaved,
        "a re-fuse of a saved tab is unsaved again"
    );

    assert!(
        controller.save_active_project(|_| panic!("a saved tab never asks where")),
        "the second save writes the same file"
    );
    let chain = Project::open(&project_path)
        .unwrap()
        .checkpoint_chain()
        .unwrap();
    assert_eq!(chain.len(), 2);
}

// ---------------------------------------------------------------------
// The checkpoint count is real: zero before the first run, incrementing
// per successful run, and read back from the container on reopen.
// ---------------------------------------------------------------------

#[test]
fn checkpoint_count_increments_per_run() {
    let mut controller = controller_with_frames("count_increments", 2);
    assert_eq!(controller.checkpoint_count(), Some(0));

    assert!(controller.start_fuse());
    common::wait_for_settle(&mut controller, Duration::from_secs(120));
    assert_eq!(controller.checkpoint_count(), Some(1));

    assert!(controller.start_fuse());
    common::wait_for_settle(&mut controller, Duration::from_secs(120));
    assert_eq!(controller.checkpoint_count(), Some(2));
}

#[test]
fn a_reopened_project_reports_the_count_on_disk() {
    let mut controller = controller_with_frames("reopen_count", 2);
    assert!(controller.start_fuse());
    common::wait_for_settle(&mut controller, Duration::from_secs(120));
    assert!(controller.start_fuse());
    common::wait_for_settle(&mut controller, Duration::from_secs(120));
    assert_eq!(controller.checkpoint_count(), Some(2));

    let project_path = save_to_proposed(&mut controller);
    let mut reopened = AppController::new();
    assert!(matches!(
        common::open_and_settle(&mut reopened, &[project_path]),
        OpenOutcome::Opened(_)
    ));
    assert_eq!(
        reopened.checkpoint_count(),
        Some(2),
        "the count must come from the container, not the session that wrote it"
    );
}

// ---------------------------------------------------------------------
// The checkpoint panel follows the active tab's real count: its rows and the
// card's count phrase, updated by a tab switch and by every further fuse.
// ---------------------------------------------------------------------

#[test]
fn checkpoint_panel_rows_count_each_run() {
    let mut controller = controller_with_frames("panel_line_counts", 2);

    assert!(controller.start_fuse());
    common::wait_for_settle(&mut controller, Duration::from_secs(120));
    assert_eq!(controller.checkpoints_panel().row_count, 1);
    let last_part =
        |controller: &AppController| controller.project_cards()[0].meta_text.last().map(english);
    assert_eq!(last_part(&controller).as_deref(), Some("1 checkpoint"));

    assert!(controller.start_fuse());
    common::wait_for_settle(&mut controller, Duration::from_secs(120));
    assert_eq!(controller.checkpoints_panel().row_count, 2);
    assert_eq!(last_part(&controller).as_deref(), Some("2 checkpoints"));
}

#[test]
fn checkpoint_panel_rows_follow_the_active_tab() {
    let mut controller = controller_with_two_tabs("panel_line_follows");
    controller.select_project(1);
    assert!(controller.start_fuse());
    common::wait_for_settle(&mut controller, Duration::from_secs(120));
    assert_eq!(controller.checkpoints_panel().row_count, 1);

    controller.select_project(0);
    assert_eq!(controller.checkpoints_panel().row_count, 0);

    controller.select_project(1);
    assert_eq!(controller.checkpoints_panel().row_count, 1);
}

#[test]
fn checkpoint_panel_is_pushed_with_the_projects() {
    use slint::ComponentHandle;

    common::init_window_backend();
    let app = focusforge_gui::AppWindow::new().unwrap();
    app.window().set_size(slint::PhysicalSize::new(1440, 900));

    let mut controller = controller_with_two_tabs("panel_line_pushed");
    assert!(controller.start_fuse());
    common::wait_for_settle(&mut controller, Duration::from_secs(120));
    let controller = std::sync::Arc::new(std::sync::Mutex::new(controller));

    focusforge_gui::bridge::push_projects(&app, &controller);
    assert_eq!(
        slint::Model::row_count(&app.global::<Shell>().get_checkpoint_rows()),
        1
    );

    controller.lock().unwrap().select_project(1);
    focusforge_gui::bridge::push_projects(&app, &controller);
    assert_eq!(
        slint::Model::row_count(&app.global::<Shell>().get_checkpoint_rows()),
        0
    );
    assert_eq!(
        app.global::<Shell>().get_checkpoint_line(),
        "None yet — fuse a stack"
    );
}

// ---------------------------------------------------------------------
// The fuse control is enabled at two or more frames, on an unfused and a
// fused tab alike, and disabled below that; unreachable with "+" selected
// or no tab.
// ---------------------------------------------------------------------

#[test]
fn fuse_is_enabled_from_two_frames_and_disabled_below() {
    let one = controller_with_frames("enabled_one", 1);
    assert!(!one.fuse_enabled(), "one frame is not a stack");

    let mut two = controller_with_frames("enabled_two", 2);
    assert!(two.fuse_enabled());

    assert!(two.start_fuse());
    common::wait_for_settle(&mut two, Duration::from_secs(120));
    assert!(
        two.fuse_enabled(),
        "a fused tab with its original frame count stays enabled"
    );
}

#[test]
fn toolbar_preview_holds_until_a_run_starts() {
    let none = || Text::plain("");
    let counted = Text::new(TextKey::StepOf).value("42").value("61");
    for (state, stage_word, step_text, words) in [
        ("idle", none(), none(), ["", ""]),
        (
            "running",
            Text::new(TextKey::PhaseAligning),
            counted,
            ["Aligning", "42 of 61"],
        ),
        (
            "paused",
            Text::new(TextKey::RunPaused),
            none(),
            ["Paused", ""],
        ),
        (
            "cancelling",
            Text::new(TextKey::RunCancelling),
            none(),
            ["Cancelling", ""],
        ),
        (
            "failed",
            Text::new(TextKey::RunFailed),
            none(),
            ["Failed", ""],
        ),
    ] {
        let mut controller = controller_with_frames(&format!("preview_{state}"), 3);
        controller.set_toolbar_preview(state);
        let preview = controller.job_view();
        assert_eq!(preview.toolbar_run_state, state);
        assert_eq!(preview.stage_word, stage_word, "{state}");
        assert_eq!(preview.step_text, step_text, "{state}");
        let shown = [&preview.stage_word, &preview.step_text].map(english);
        assert_eq!(shown, words, "{state}");
        assert!(preview.fuse_enabled, "{state}: a 3-frame tab can fuse");

        // A completed open adds a 1-frame tab: the preview stays, only
        // `fuse_enabled` follows the active tab.
        let single = common::tree(&format!("preview_{state}_single_frames"));
        copy_frame(&single, "00.tif", 0);
        assert!(matches!(
            common::open_and_settle(&mut controller, &[single]),
            OpenOutcome::Opened(_)
        ));
        let view = controller.job_view();
        assert!(!view.fuse_enabled, "{state}: a 1-frame tab cannot fuse");
        assert_eq!(
            JobViewHeld(&view),
            JobViewHeld(&preview),
            "{state}: held across a completed open"
        );

        controller.select_project(0);
        let view = controller.job_view();
        assert!(view.fuse_enabled, "{state}: back on the 3-frame tab");
        assert_eq!(
            JobViewHeld(&view),
            JobViewHeld(&preview),
            "{state}: held across a tab switch"
        );

        assert!(controller.start_fuse());
        assert_ne!(
            JobViewHeld(&controller.job_view()),
            JobViewHeld(&preview),
            "{state}: a started run replaces the preview"
        );
        controller.cancel_fuse();
        common::wait_for_settle(&mut controller, Duration::from_secs(120));
        // An idle preview legitimately equals the idle view a cancelled run
        // leaves behind.
        assert!(
            state == "idle" || JobViewHeld(&controller.job_view()) != JobViewHeld(&preview),
            "{state}: the preview does not return after the run"
        );
    }
}

/// A [`job::JobView`] compared without `fuse_enabled`, which follows the
/// active tab rather than the held preview.
#[derive(Debug)]
struct JobViewHeld<'a>(&'a focusforge_gui::JobView);

impl PartialEq for JobViewHeld<'_> {
    fn eq(&self, other: &Self) -> bool {
        let (a, b) = (self.0, other.0);
        a.state == b.state
            && a.toolbar_run_state == b.toolbar_run_state
            && a.stage_word == b.stage_word
            && a.step_text == b.step_text
            && a.bar_tone == b.bar_tone
            && a.fraction == b.fraction
    }
}

#[test]
fn the_plus_tab_offers_no_fuse_control() {
    let controller = AppController::new();
    assert!(controller.plus_selected());
    assert!(!controller.fuse_enabled(), "no tab means nothing to fuse");

    let mut with_frames = controller_with_frames("plus_tab", 2);
    assert!(with_frames.fuse_enabled());
    with_frames.select_plus();
    assert!(with_frames.plus_selected());
    assert!(
        !with_frames.fuse_enabled(),
        "the \"+\" tab offers no fuse control even with a project open in the background"
    );
}

// ---------------------------------------------------------------------
// A re-fuse refuses before a run starts when a recorded frame is no
// longer a file, naming it; an absolute but present source still re-fuses.
// ---------------------------------------------------------------------

#[test]
fn re_fuse_is_refused_when_a_frame_is_missing() {
    let mut controller = controller_with_frames("missing_frame", 2);
    assert!(controller.start_fuse());
    let planes = common::wait_for_settle(&mut controller, Duration::from_secs(120));
    assert!(planes.is_some());
    assert_eq!(controller.checkpoint_count(), Some(1));

    let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("missing_frame_frames");
    std::fs::remove_file(root.join("00.tif")).unwrap();

    assert!(
        !controller.start_fuse(),
        "a re-fuse with a missing frame must be refused before a run starts"
    );
    assert!(!controller.job_running());
    let message = english(
        controller
            .last_refusal()
            .expect("a refusal message must be recorded"),
    );
    assert!(
        message.contains("00.tif"),
        "the refusal must name the missing frame: {message}"
    );
}

/// A sealed project whose sources are recorded outside its own directory --
/// `AsGiven`, present on disk -- built directly through `project::seal`
/// rather than through a run and a save, which proposes the frames' own
/// directory.
fn sealed_project_with_as_given_sources(name: &str) -> PathBuf {
    let project_dir = common::tree(&format!("{name}_project"));
    let frames_dir = common::tree(&format!("{name}_frames"));
    for i in 0..2 {
        copy_frame(&frames_dir, &format!("{i:02}.tif"), i);
    }
    let sources: Vec<PathBuf> = (0..2)
        .map(|i| frames_dir.join(format!("{i:02}.tif")))
        .collect();

    let staging = common::tree(&format!("{name}_staging"));
    let composite = staging.join("composite.tif");
    std::fs::copy(common::fixture_frame("mantis-64", 0), &composite).unwrap();
    let zmap = staging.join("zmap.tif");
    let mut writer = ZMapWriter::create(&zmap, ZMapInfo::new(4, 4, 2).unwrap()).unwrap();
    writer
        .write_tile(Rect::new(0, 0, 4, 4), &[0u16; 16])
        .unwrap();
    writer.finish().unwrap();

    let project_path = project_dir.join("demo.ffp");
    project::seal(project::SealRequest {
        project_path: &project_path,
        staged_composite: &composite,
        staged_zmap: &zmap,
        sources: &sources,
        algorithm: "laplacian",
        params: &ParamValues::new(),
        align: None,
        registration: focusforge_core::align::Registration::default(),
        composite_description: "staged composite".to_string(),
        label: None,
        metrics: project::Metrics::default(),
    })
    .expect("seal must succeed");
    project_path
}

#[test]
fn an_absolute_but_present_source_still_re_fuses() {
    let project_path = sealed_project_with_as_given_sources("as_given");
    for source in &Project::open(&project_path).unwrap().manifest().sources {
        assert_eq!(source.resolution, project::SourceResolution::AsGiven);
    }

    let mut controller = AppController::new();
    assert!(matches!(
        common::open_and_settle(&mut controller, &[project_path]),
        OpenOutcome::Opened(_)
    ));
    controller.set_scratch_root_for_test(common::tree("as_given_scratch"));

    assert!(
        controller.start_fuse(),
        "a recorded absolute source that is present must not refuse the re-fuse"
    );
    assert!(controller.last_refusal().is_none());
    common::wait_for_settle(&mut controller, Duration::from_secs(120));
    match controller.job_view().state {
        job::RunState::Fused { .. } => {}
        other => panic!("expected a completed re-fuse, got {other:?}"),
    }
}

// ---------------------------------------------------------------------
// A re-fuse reports as a run in its own right: the idle line afterwards
// reflects the head checkpoint's own time, not a rendered clock reading.
// ---------------------------------------------------------------------

#[test]
fn a_second_run_reports_its_own_completion_time() {
    let mut controller = controller_with_frames("second_run_time", 2);
    assert!(controller.start_fuse());
    common::wait_for_settle(&mut controller, Duration::from_secs(120));
    assert!(controller.start_fuse());
    common::wait_for_settle(&mut controller, Duration::from_secs(120));

    let job::RunState::Fused { at, unaligned: _ } = controller.job_view().state else {
        panic!("expected a completed fuse");
    };

    let project_path = save_to_proposed(&mut controller);
    let project = Project::open(&project_path).unwrap();
    let expected = focusforge_gui::checkpoints::local_hhmm(project.checkpoint().created_at);
    assert_eq!(
        at, expected,
        "the idle line must reflect the head checkpoint's own time"
    );
}

// ---------------------------------------------------------------------
// Every project carries its own run: the bottom bar, the transport, the
// whole-panel disable and the overlay's cards all read the tab that owns
// them, never the last run's.
// ---------------------------------------------------------------------

#[test]
fn switching_to_an_idle_tab_clears_the_running_tabs_words() {
    let mut controller = controller_with_two_tabs("idle_clears");
    start_and_hold_at_pause(&mut controller, Duration::from_secs(120));
    assert!(controller.job_view().fraction > 0.0);

    controller.select_project(1);
    let view = controller.job_view();
    assert_eq!(english(&view.stage_word), "");
    assert_eq!(english(&view.step_text), "");
    assert_eq!(view.fraction, 0.0);

    controller.select_project(0);
    controller.cancel_fuse();
    common::wait_for_settle(&mut controller, Duration::from_secs(120));
}

#[test]
fn returning_to_the_running_tab_restores_its_live_progress() {
    let mut controller = controller_with_two_tabs("returns_restores");
    start_and_hold_at_pause(&mut controller, Duration::from_secs(120));
    let held_fraction = controller.job_view().fraction;
    assert!(held_fraction > 0.0);

    controller.select_project(1);
    assert_eq!(controller.job_view().fraction, 0.0);

    controller.select_project(0);
    let view = controller.job_view();
    assert_eq!(english(&view.stage_word), "Paused");
    assert_eq!(
        view.fraction, held_fraction,
        "the same non-zero fraction the bar read before the switch"
    );

    controller.cancel_fuse();
    common::wait_for_settle(&mut controller, Duration::from_secs(120));
}

#[test]
fn a_fused_tab_keeps_its_own_completion_after_a_later_run() {
    let mut controller = controller_with_two_tabs("fused_keeps");
    assert!(controller.start_fuse());
    common::wait_for_settle(&mut controller, Duration::from_secs(120));
    let job::RunState::Fused { at, unaligned: _ } = controller.job_view().state else {
        panic!("expected tab 0 to complete");
    };

    controller.select_project(1);
    assert!(controller.start_fuse());
    common::wait_for_settle(&mut controller, Duration::from_secs(120));
    match controller.job_view().state {
        job::RunState::Fused { .. } => {}
        other => panic!("expected tab 1 to complete too, got {other:?}"),
    }

    controller.select_project(0);
    assert_eq!(
        controller.job_view().state,
        job::RunState::Fused { at, unaligned: 0 },
        "tab 0's own completion must survive tab 1's later run"
    );
}

#[test]
fn two_failures_keep_their_own_messages_and_requests() {
    let mut controller = AppController::new();
    controller.set_scratch_root_for_test(common::tree("two_failures_scratch"));

    add_unreadable_tab(&mut controller, "two_failures_a", 2);
    assert!(controller.start_fuse());
    common::wait_for_settle(&mut controller, Duration::from_secs(60));
    let message_a = controller
        .job_failure_message()
        .expect("tab A must carry its own failure message")
        .to_string();

    add_unreadable_tab(&mut controller, "two_failures_b", 3);
    assert!(controller.start_fuse());
    common::wait_for_settle(&mut controller, Duration::from_secs(60));
    let message_b = controller
        .job_failure_message()
        .expect("tab B must carry its own failure message")
        .to_string();

    controller.select_project(0);
    assert_eq!(
        controller.job_view().state,
        job::RunState::Failed(message_a.clone())
    );
    controller.select_project(1);
    assert_eq!(
        controller.job_view().state,
        job::RunState::Failed(message_b)
    );

    assert!(
        controller.retry_fuse(),
        "retry on the active tab must start a run"
    );
    assert!(
        controller.job_running(),
        "the retried tab must read its own run as live"
    );
    assert!(
        !controller.project_cards()[0].fusing,
        "the other tab's card must stay idle while this one retries"
    );

    common::wait_for_settle(&mut controller, Duration::from_secs(60));
    assert!(!controller.job_running());

    controller.select_project(0);
    assert_eq!(
        controller.job_view().state,
        job::RunState::Failed(message_a),
        "tab A's own failure must survive tab B's retry"
    );
}

/// Notification records outlive the toast queue they came from: a second
/// failure queues its toast behind the first, each retry appends its own
/// record, and switching tabs afterwards drops nothing. Every record keeps
/// its own tab's title, path and full message.
#[test]
fn failure_notifications_outlive_the_toast() {
    let mut controller = AppController::new();
    controller.set_scratch_root_for_test(common::tree("outlive_scratch"));

    add_unreadable_tab(&mut controller, "outlive_a", 2);
    let title_a = controller.project_tabs()[0].title.clone();
    let path_a = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("outlive_a_frames");
    assert!(controller.start_fuse());
    common::wait_for_settle(&mut controller, Duration::from_secs(60));
    let message_a = controller
        .job_failure_message()
        .expect("tab A must fail")
        .to_string();

    add_unreadable_tab(&mut controller, "outlive_b", 3);
    let title_b = controller.project_tabs()[1].title.clone();
    let path_b = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("outlive_b_frames");
    assert!(controller.start_fuse());
    common::wait_for_settle(&mut controller, Duration::from_secs(60));
    let message_b = controller
        .job_failure_message()
        .expect("tab B must fail")
        .to_string();

    // The second failure queues its toast behind the first; both records stay.
    let latest = controller
        .notifications()
        .last()
        .cloned()
        .expect("the most recent failure must be recorded");
    assert_eq!(latest.detail.as_ref(), Some(&message_b));

    let mut retry_messages = Vec::new();
    for _ in 0..2 {
        assert!(
            controller.retry_fuse(),
            "retry on the active tab must start a run"
        );
        common::wait_for_settle(&mut controller, Duration::from_secs(60));
        retry_messages.push(
            controller
                .job_failure_message()
                .expect("the retried tab must fail the same way")
                .to_string(),
        );
    }

    controller.select_project(0);

    let notifications = controller.notifications();
    assert_eq!(
        notifications.len(),
        4,
        "every failure must be recorded, in order"
    );

    assert_eq!(notifications[0].detail.as_ref(), Some(&message_a));
    assert_eq!(
        focusforge_gui::texts::english(&notifications[0].title),
        "Setup failed"
    );
    assert_eq!(notifications[0].project_title, Some(Text::plain(title_a)));
    assert_eq!(notifications[0].project_path, Some(path_a));
    assert_eq!(notifications[0].target, None);

    for (notification, message) in [
        (&notifications[1], &message_b),
        (&notifications[2], &retry_messages[0]),
        (&notifications[3], &retry_messages[1]),
    ] {
        assert_eq!(notification.detail.as_ref(), Some(message));
        assert_eq!(
            focusforge_gui::texts::english(&notification.title),
            "Setup failed"
        );
        assert_eq!(
            notification.project_title,
            Some(Text::plain(title_b.clone()))
        );
        assert_eq!(notification.project_path, Some(path_b.clone()));
        assert_eq!(notification.target, None);
    }
}

/// A failure that settles while the Projects overview is open raises no
/// toast regardless of which tab is active, the overview stays open, and
/// closing it afterwards replays nothing: the record stays unread and is the
/// only trace of the failure. The run starts on the tab that will fail, a
/// different tab is then selected, and the overview opens before it settles.
#[test]
fn projects_suppresses_a_failure_toast_without_replay() {
    use slint::ComponentHandle;
    use std::sync::{Arc, Mutex};

    common::init_window_backend();
    let app = focusforge_gui::AppWindow::new().unwrap();
    app.window().set_size(slint::PhysicalSize::new(1440, 900));

    let mut controller = controller_with_frames("toast_suppressed_by_projects", 3);
    add_unreadable_tab(&mut controller, "toast_suppressed_failing", 2);
    let controller = Arc::new(Mutex::new(controller));
    let slot = std::rc::Rc::new(std::cell::RefCell::new(None));
    let _installed = focusforge_gui::bridge::install(
        &app,
        controller.clone(),
        common::empty_canvas(),
        slot.clone(),
    );
    app.global::<Shell>().set_project_loaded(true);

    // The failing tab (index 1, made active by `add_unreadable_tab`) starts
    // the run; a different tab is selected before it settles.
    app.global::<Shell>().invoke_fuse_requested();
    controller.lock().unwrap().select_project(0);
    controller.lock().unwrap().toggle_projects_overlay();
    focusforge_gui::bridge::push_projects_overlay(&app, &controller.lock().unwrap());

    common::settle_via_job_timer(&controller, Duration::from_secs(60));
    assert!(
        !app.global::<Shell>().get_toast_open(),
        "Projects shows no toast, regardless of which tab is active"
    );
    assert_eq!(controller.lock().unwrap().unread_notifications(), 1);
    assert!(
        app.global::<Shell>().get_projects_overlay_open(),
        "the overview must stay open"
    );

    controller.lock().unwrap().toggle_projects_overlay();
    focusforge_gui::bridge::push_toast(&app, &controller, &slot);
    assert!(
        !app.global::<Shell>().get_toast_open(),
        "closing Projects replays nothing"
    );
    let controller = controller.lock().unwrap();
    assert_eq!(
        controller.unread_notifications(),
        1,
        "the record stays unread"
    );
    assert_eq!(controller.notifications().len(), 1);
}

#[test]
fn a_tab_switch_updates_the_bar_without_a_job_event() {
    use slint::ComponentHandle;

    common::init_window_backend();
    let app = focusforge_gui::AppWindow::new().unwrap();
    app.window().set_size(slint::PhysicalSize::new(1440, 900));

    let mut controller = controller_with_two_tabs("bar_without_event");
    start_and_hold_at_pause(&mut controller, Duration::from_secs(120));
    let controller = std::sync::Arc::new(std::sync::Mutex::new(controller));

    focusforge_gui::bridge::push_projects(&app, &controller);
    assert_eq!(app.global::<Shell>().get_stage_word(), "Paused");

    // Only the tab switch, no `JobChanged`/poll event of its own.
    controller.lock().unwrap().select_project(1);
    focusforge_gui::bridge::push_projects(&app, &controller);

    assert_eq!(app.global::<Shell>().get_stage_word(), "");
    assert_eq!(app.global::<Shell>().get_step_text(), "");

    let mut guard = controller.lock().unwrap();
    guard.select_project(0);
    guard.cancel_fuse();
    common::wait_for_settle(&mut guard, Duration::from_secs(120));
}

#[test]
fn an_idle_tab_stays_editable_while_another_tab_fuses() {
    let mut controller = controller_with_two_tabs("idle_editable");
    start_and_hold_at_pause(&mut controller, Duration::from_secs(120));

    controller.select_project(1);
    assert!(
        !controller.job_running(),
        "the idle tab must not read another tab's run as its own"
    );
    controller.toggle_frame_excluded(0);
    assert!(
        controller.images_panel().rows[0].excluded,
        "the idle tab's own images panel must stay editable while another tab fuses"
    );

    controller.select_project(0);
    controller.cancel_fuse();
    common::wait_for_settle(&mut controller, Duration::from_secs(120));
}

// ---------------------------------------------------------------------
// A second `Fuse stack` press while a run is live queues the tab instead
// of refusing the press, the queue runs in press order, a queued tab's
// position renumbers when the queue changes, and a queued tab holds no
// worker of its own.
// ---------------------------------------------------------------------

#[test]
fn a_second_fuse_queues_and_then_runs() {
    let mut controller = controller_with_two_tabs("second_fuse_queues");
    start_and_hold_at_pause(&mut controller, Duration::from_secs(120));

    controller.select_project(1);
    assert!(
        controller.start_fuse(),
        "a press on the second tab while the first runs must enqueue it"
    );
    assert_eq!(
        controller.job_view().state,
        job::RunState::Queued { position: 2 },
        "the queued tab reads its own position"
    );

    controller.select_project(0);
    controller.pause_or_resume();
    common::wait_for_settle(&mut controller, Duration::from_secs(120));
    assert_eq!(
        controller.checkpoint_count(),
        Some(1),
        "the first tab holds a checkpoint"
    );

    // The queue promotes the second tab once the first settles.
    common::wait_for_settle(&mut controller, Duration::from_secs(120));
    controller.select_project(1);
    match controller.job_view().state {
        job::RunState::Fused { .. } => {}
        other => panic!("expected the queued tab to complete, got {other:?}"),
    }
    assert_eq!(controller.checkpoint_count(), Some(1));
}

#[test]
fn the_queue_runs_in_press_order() {
    let mut controller = controller_with_three_tabs("queue_runs_in_press_order");
    start_and_hold_at_pause(&mut controller, Duration::from_secs(120));

    // Press on tab 2 before tab 1 -- the strip's own order is 0, 1, 2, so
    // the queue must run 2 before 1 to prove it is press order, not tab
    // order.
    controller.select_project(2);
    assert!(controller.start_fuse());
    controller.select_project(1);
    assert!(controller.start_fuse());
    assert_eq!(
        controller.job_view().state,
        job::RunState::Queued { position: 3 },
        "the later press sits behind the earlier one"
    );

    controller.select_project(0);
    controller.pause_or_resume();
    common::wait_for_settle(&mut controller, Duration::from_secs(120));

    // The queue's head (tab 2, pressed first) runs next.
    common::wait_for_settle(&mut controller, Duration::from_secs(120));
    controller.select_project(2);
    match controller.job_view().state {
        job::RunState::Fused { .. } => {}
        other => panic!("expected the first-pressed tab to run next, got {other:?}"),
    }

    // Tab 1 (pressed second) runs last.
    common::wait_for_settle(&mut controller, Duration::from_secs(120));
    controller.select_project(1);
    match controller.job_view().state {
        job::RunState::Fused { .. } => {}
        other => panic!("expected the second-pressed tab to run last, got {other:?}"),
    }
}

#[test]
fn cancelling_a_queued_tab_spares_the_running_one_and_renumbers() {
    let mut controller = controller_with_three_tabs("cancel_queued_spares_and_renumbers");
    start_and_hold_at_pause(&mut controller, Duration::from_secs(120));

    controller.select_project(1);
    assert!(controller.start_fuse());
    controller.select_project(2);
    assert!(controller.start_fuse());

    controller.select_project(1);
    assert_eq!(
        controller.job_view().state,
        job::RunState::Queued { position: 2 }
    );
    controller.cancel_fuse();
    assert_eq!(
        controller.job_view().state,
        job::RunState::Idle,
        "cancelling a queued tab returns it to Idle"
    );

    controller.select_project(0);
    assert_eq!(
        controller.job_view().state,
        job::RunState::Paused,
        "the running tab is untouched by a queued cancel"
    );

    controller.select_project(2);
    assert_eq!(
        controller.job_view().state,
        job::RunState::Queued { position: 2 },
        "the tab behind the cancelled one renumbers into its place"
    );

    controller.select_project(0);
    controller.pause_or_resume();
    common::wait_for_settle(&mut controller, Duration::from_secs(120));
    common::wait_for_settle(&mut controller, Duration::from_secs(120));

    controller.select_project(1);
    assert_eq!(
        controller.job_view().state,
        job::RunState::Idle,
        "the cancelled tab never ran"
    );
    assert_eq!(
        controller.checkpoint_count(),
        Some(0),
        "the cancelled tab never gained a checkpoint"
    );
    controller.select_project(2);
    match controller.job_view().state {
        job::RunState::Fused { .. } => {}
        other => panic!("expected the promoted tab to complete, got {other:?}"),
    }
}

#[test]
fn cancelling_the_running_tab_promotes_the_queue() {
    let mut controller = controller_with_two_tabs("cancel_running_promotes_the_queue");
    assert!(controller.start_fuse());

    controller.select_project(1);
    assert!(controller.start_fuse());
    assert_eq!(
        controller.job_view().state,
        job::RunState::Queued { position: 2 }
    );

    controller.select_project(0);
    // Cancelled essentially the instant the worker starts -- real alignment
    // takes measurably longer than this call, so the cancel reliably lands
    // before the tiny fixture could complete on its own.
    controller.cancel_fuse();
    common::wait_for_settle(&mut controller, Duration::from_secs(120));

    assert_eq!(
        controller.job_view().state,
        job::RunState::Idle,
        "the cancelled tab is not re-queued"
    );

    controller.select_project(1);
    match controller.job_view().state {
        job::RunState::Fused { .. } => {}
        other => panic!("expected the promoted tab to complete after the cancel, got {other:?}"),
    }
}

#[test]
fn closing_a_queued_tab_leaves_the_queue_and_the_rest_still_run() {
    let mut controller = controller_with_three_tabs("closing_queued_leaves_the_rest");
    start_and_hold_at_pause(&mut controller, Duration::from_secs(120));

    controller.select_project(1);
    assert!(controller.start_fuse());
    controller.select_project(2);
    assert!(controller.start_fuse());
    assert_eq!(
        controller.job_view().state,
        job::RunState::Queued { position: 3 }
    );

    // Tab 1 is next in line; closing it must not disturb the running tab
    // or the tab still behind it.
    controller.close_project(1);
    assert_eq!(controller.project_tabs().len(), 2);

    controller.select_project(0);
    assert_eq!(controller.job_view().state, job::RunState::Paused);

    controller.select_project(1);
    assert_eq!(
        controller.job_view().state,
        job::RunState::Queued { position: 2 },
        "the tab behind the closed one renumbers into its place"
    );

    controller.select_project(0);
    controller.pause_or_resume();
    common::wait_for_settle(&mut controller, Duration::from_secs(120));
    common::wait_for_settle(&mut controller, Duration::from_secs(120));

    controller.select_project(1);
    match controller.job_view().state {
        job::RunState::Fused { .. } => {}
        other => panic!("expected the remaining queued tab to complete, got {other:?}"),
    }
}

#[test]
fn closing_a_tab_before_the_running_one_does_not_misidentify_the_run() {
    let mut controller = controller_with_three_tabs("close_before_running");
    controller.select_project(1);
    start_and_hold_at_pause(&mut controller, Duration::from_secs(120));

    controller.select_project(2);
    assert!(controller.start_fuse());
    assert_eq!(
        controller.job_view().state,
        job::RunState::Queued { position: 2 }
    );

    // Closing an earlier tab shifts every later index down by one -- the
    // running tab was index 1, the queued tab index 2.
    controller.close_project(0);
    assert_eq!(controller.project_tabs().len(), 2);

    controller.select_project(0);
    assert_eq!(
        controller.job_view().state,
        job::RunState::Paused,
        "the run must still be attached to its own tab after an earlier tab closes"
    );
    assert!(controller.any_job_running());

    controller.select_project(1);
    assert_eq!(
        controller.job_view().state,
        job::RunState::Queued { position: 2 },
        "the queued tab must still resolve after an earlier tab closes"
    );

    controller.select_project(0);
    controller.pause_or_resume();
    common::wait_for_settle(&mut controller, Duration::from_secs(120));
    common::wait_for_settle(&mut controller, Duration::from_secs(120));

    controller.select_project(1);
    match controller.job_view().state {
        job::RunState::Fused { .. } => {}
        other => panic!("expected the promoted tab to complete, got {other:?}"),
    }
}

#[test]
fn a_run_keeps_its_tab_when_an_earlier_tab_closes() {
    let mut controller = controller_with_two_tabs("run_keeps_its_tab");
    let root_c = common::tree("run_keeps_its_tab_c_frames");
    for i in 0..4 {
        write_synthetic_frame(&root_c.join(format!("{i:02}.tif")), 64, false);
    }
    assert!(matches!(
        common::open_and_settle(&mut controller, &[root_c]),
        OpenOutcome::Opened(_)
    ));
    controller.set_align_algorithm("dummy-align");

    // Tab 2 (four frames) runs; tabs 0 and 1 stay idle.
    controller.select_project(2);
    start_and_hold_at_pause(&mut controller, Duration::from_secs(120));

    // Closing an earlier tab shifts every later index down by one -- the
    // running tab was index 2, becomes index 1.
    controller.close_project(0);
    assert_eq!(controller.project_tabs().len(), 2);

    controller.select_project(1);
    assert_eq!(
        controller.job_view().state,
        job::RunState::Paused,
        "the run must still be attached to its own tab after an earlier tab closes"
    );

    controller.pause_or_resume();
    common::wait_for_settle(&mut controller, Duration::from_secs(120));

    assert_eq!(
        controller.checkpoint_count(),
        Some(1),
        "the completed run's checkpoint lands on its own tab"
    );
    controller.select_project(0);
    assert_eq!(
        controller.checkpoint_count(),
        Some(0),
        "the run's outcome must not land on the surviving idle tab"
    );
}

#[test]
fn a_queued_run_reads_the_settings_current_when_it_starts() {
    let mut controller = controller_with_two_tabs("queued_reads_current_settings");
    start_and_hold_at_pause(&mut controller, Duration::from_secs(120));

    controller.select_project(1);
    controller.set_fuse_algorithm("depth-map");
    assert!(controller.start_fuse());
    assert_eq!(
        controller.job_view().state,
        job::RunState::Queued { position: 2 }
    );

    // A queued tab stays editable -- this value differs from the panel's
    // own default, so a request built at enqueue time would fail the
    // assertion below.
    controller.set_param_value("fuse", "score-radius", ParamValue::Int(7));

    controller.select_project(0);
    controller.pause_or_resume();
    common::wait_for_settle(&mut controller, Duration::from_secs(120));
    common::wait_for_settle(&mut controller, Duration::from_secs(120));

    controller.select_project(1);
    let project_path = save_to_proposed(&mut controller);
    let manifest = Project::open(&project_path).unwrap().manifest().clone();
    assert_eq!(
        manifest.params.get("score-radius"),
        Some(&ParamValue::Int(7)),
        "the queued run must use the settings current when it started, not when it was queued"
    );
}

/// Fuses `count` frames on the default method under `dummy-align`, which
/// shifts every frame but the reference, with `auto-crop` set as given.
fn held_after_fuse(name: &str, count: usize, auto_crop: bool) -> job::HeldCheckpoint {
    let mut controller = controller_with_frames(name, count);
    controller.set_param_value("finish", "auto-crop", ParamValue::Bool(auto_crop));
    assert!(controller.start_fuse());
    common::wait_for_settle(&mut controller, Duration::from_secs(120));
    controller
        .held_checkpoints()
        .last()
        .cloned()
        .expect("a completed run is held until saved")
}

#[test]
fn auto_crop_off_runs_at_full_extent() {
    use focusforge_core::io::TiffStack;

    for count in [2, 3] {
        let off = held_after_fuse(&format!("crop_off_{count}"), count, false);
        let on = held_after_fuse(&format!("crop_on_{count}"), count, true);
        let (width, height) = TiffStack::open_files(&off.sources).unwrap().dimensions();

        assert_eq!(
            (off.width, off.height),
            (width, height),
            "{count} frames, crop off: the composite keeps the frame extent"
        );
        assert_eq!(off.registration.crop, None, "{count} frames, crop off");
        assert!(
            u64::from(on.width) * u64::from(on.height) < u64::from(width) * u64::from(height),
            "{count} frames, crop on: the composite is the interior of the aligned frames"
        );
        let rect = on
            .registration
            .crop
            .expect("a cropped run records its rect");
        assert_eq!((rect.width, rect.height), (on.width, on.height));
    }
}

#[test]
fn alignment_values_reach_the_request() {
    let mut controller = controller_with_frames("align_values_reach_request", 2);
    controller.set_param_value("align", "max-shift", ParamValue::Int(3));
    assert!(controller.start_fuse());
    common::wait_for_settle(&mut controller, Duration::from_secs(120));

    let held_all = controller.held_checkpoints();
    let held = held_all.last().unwrap();
    let align = held.align.as_ref().expect("the run records its alignment");
    assert_eq!(align.algorithm, "dummy-align");
    assert_eq!(align.params.get("max-shift"), Some(&ParamValue::Int(3)));
}

#[test]
fn editor_opens_over_every_method() {
    use focusforge_core::zmap::NO_SOURCE;

    for method in ["laplacian", "weighted-average", "depth-map"] {
        let mut controller = controller_with_frames(&format!("editor_over_{method}"), 3);
        controller.set_fuse_algorithm(method);
        assert!(controller.start_fuse());
        common::wait_for_settle(&mut controller, Duration::from_secs(120));

        assert_eq!(controller.mode(), ShellMode::Editor, "{method}");
        assert!(
            controller.edit_session().is_some(),
            "{method}: the editor owns the run's Z-Map"
        );
        let (_, zmap) = controller
            .materialize_active_tab_planes()
            .unwrap_or_else(|| panic!("{method}: the run's planes are ready"));
        let reader = focusforge_core::zmap::ZMapReader::open(&zmap).unwrap();
        let tile = Rect::new(0, 0, reader.info().width(), reader.info().height());
        let mut indices = vec![0u16; reader.info().tile_len(tile)];
        reader.read_tile_into(tile, &mut indices).unwrap();
        assert!(
            indices
                .iter()
                .all(|&i| i == NO_SOURCE || usize::from(i) < 3),
            "{method}: every index names one of the three frames or NO_SOURCE"
        );
    }
}

#[test]
fn an_invalid_tab_is_refused_rather_than_queued() {
    // Case 1: a field in violation.
    let mut controller = controller_with_two_tabs("invalid_field_not_queued");
    start_and_hold_at_pause(&mut controller, Duration::from_secs(120));

    controller.select_project(1);
    controller.set_align_algorithm("pyramidal-ecc");
    let ecc = registry::find_align("pyramidal-ecc").unwrap();
    let max_iterations_id = ecc
        .params()
        .iter()
        .find(|d| d.id == "max-iterations")
        .expect("max-iterations must exist on pyramidal-ecc")
        .id
        .clone();
    controller.set_param_text("align", &max_iterations_id, "not-a-number");

    assert!(
        !controller.start_fuse(),
        "a field in violation must be refused, not queued, even while another run is live"
    );
    assert_eq!(
        controller.job_view().state,
        job::RunState::Idle,
        "the invalid tab does not enter the queue"
    );

    controller.select_project(0);
    assert_eq!(
        controller.job_view().state,
        job::RunState::Paused,
        "the running tab is untouched by a refused enqueue"
    );
    controller.cancel_fuse();
    common::wait_for_settle(&mut controller, Duration::from_secs(120));

    // Case 2: a recorded frame no longer on disk.
    let mut controller = controller_with_frames("invalid_frame_not_queued", 2);
    assert!(controller.start_fuse());
    common::wait_for_settle(&mut controller, Duration::from_secs(120));
    assert_eq!(controller.checkpoint_count(), Some(1));

    let root_b = common::tree("invalid_frame_not_queued_b_frames");
    for i in 0..2 {
        copy_frame(&root_b, &format!("{i:02}.tif"), i);
    }
    assert!(matches!(
        common::open_and_settle(&mut controller, &[root_b]),
        OpenOutcome::Opened(_)
    ));
    controller.select_project(1);
    start_and_hold_at_pause(&mut controller, Duration::from_secs(120));

    controller.select_project(0);
    let frames_root =
        PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("invalid_frame_not_queued_frames");
    std::fs::remove_file(frames_root.join("00.tif")).unwrap();

    let before = controller.job_view().state;
    assert!(
        !controller.start_fuse(),
        "a re-fuse with a missing frame must be refused before it can be queued"
    );
    let message = english(
        controller
            .last_refusal()
            .expect("a refusal message must be recorded"),
    );
    assert!(message.contains("00.tif"));
    assert_eq!(
        controller.job_view().state,
        before,
        "the invalid tab's run state is untouched by a refused enqueue -- not Queued, not reset"
    );

    controller.select_project(1);
    assert_eq!(
        controller.job_view().state,
        job::RunState::Paused,
        "the running tab is untouched by a refused enqueue"
    );
    controller.cancel_fuse();
    common::wait_for_settle(&mut controller, Duration::from_secs(120));
}

#[test]
fn a_queued_tab_that_can_no_longer_run_is_refused_and_the_next_one_starts() {
    let mut controller = controller_with_three_tabs("queued_tab_dropped_at_promotion");
    start_and_hold_at_pause(&mut controller, Duration::from_secs(120));

    controller.select_project(1);
    assert!(controller.start_fuse());
    controller.select_project(2);
    assert!(controller.start_fuse());

    // Tab 1's frames go away while it waits, so the promotion that reaches
    // it cannot build a run for it.
    let frames_b =
        PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("queued_tab_dropped_at_promotion_b_frames");
    std::fs::remove_file(frames_b.join("00.tif")).unwrap();

    controller.select_project(0);
    controller.pause_or_resume();
    common::wait_for_settle(&mut controller, Duration::from_secs(120));

    controller.select_project(1);
    assert_eq!(
        controller.job_view().state,
        job::RunState::Idle,
        "a queued tab dropped at promotion returns to Idle rather than waiting forever"
    );
    let message = english(
        controller
            .last_refusal()
            .expect("the dropped tab must say why it left the queue"),
    );
    assert!(message.contains("00.tif"), "got {message}");

    controller.select_project(2);
    assert!(
        matches!(
            controller.job_view().state,
            job::RunState::Running | job::RunState::Fused { .. }
        ),
        "the tab behind the dropped one is promoted in its place"
    );
    assert!(
        controller.work_pending(),
        "the promoted tab still owes the clock a poll"
    );

    common::wait_for_settle(&mut controller, Duration::from_secs(120));
    assert!(
        !controller.work_pending(),
        "the clock stops once the queue has drained"
    );
    controller.select_project(1);
    assert_eq!(
        controller.job_view().state,
        job::RunState::Idle,
        "the dropped tab is still idle after the queue drains, so it can be fused again"
    );
}

#[test]
fn the_clock_keeps_running_while_work_is_pending() {
    let mut controller = controller_with_two_tabs("clock_keeps_running");
    assert!(!controller.work_pending());

    start_and_hold_at_pause(&mut controller, Duration::from_secs(120));
    assert!(controller.work_pending());

    controller.select_project(1);
    assert!(controller.start_fuse());
    assert!(
        controller.work_pending(),
        "a queued tab has no worker but still owes the clock a poll"
    );

    controller.select_project(0);
    controller.pause_or_resume();
    common::wait_for_settle(&mut controller, Duration::from_secs(120));
    assert!(
        controller.work_pending(),
        "the promoted tab is now the live worker"
    );

    common::wait_for_settle(&mut controller, Duration::from_secs(120));
    assert!(
        !controller.work_pending(),
        "the clock may stop once the queue is empty and no run is live"
    );
}

#[test]
fn the_strip_marks_the_fusing_tab_and_the_queued_ones() {
    let mut controller = controller_with_three_tabs("strip_marks_fusing_and_queued");
    start_and_hold_at_pause(&mut controller, Duration::from_secs(120));

    controller.select_project(1);
    assert!(controller.start_fuse());

    // The third tab is selected but takes no part in the run -- its mark
    // must stay clear, and the marks on the other two must be readable
    // without switching to them.
    controller.select_project(2);

    let tabs = controller.project_tabs();
    assert_eq!(
        tabs[0].run_mark_icon, "play",
        "the running tab reads its own mark from the strip alone"
    );
    assert_eq!(
        tabs[1].run_mark_icon, "ellipsis",
        "the queued tab reads its own mark from the strip alone"
    );
    assert_eq!(
        tabs[2].run_mark_icon, "",
        "the selected but idle tab carries no run mark"
    );
    assert_eq!(
        controller.job_view().toolbar_run_state,
        "idle",
        "the bottom bar reports only the active tab, not the run happening elsewhere"
    );

    controller.select_project(0);
    controller.pause_or_resume();
    common::wait_for_settle(&mut controller, Duration::from_secs(120));
    common::wait_for_settle(&mut controller, Duration::from_secs(120));

    let tabs = controller.project_tabs();
    assert_eq!(tabs[0].run_mark_icon, "", "the completed tab's mark clears");
    assert_eq!(
        tabs[1].run_mark_icon, "",
        "the completed, promoted tab's mark clears once it settles"
    );
}

#[test]
fn retry_queues_while_another_run_is_live() {
    let mut controller = AppController::new();
    controller.set_scratch_root_for_test(common::tree("retry_queues_scratch"));
    add_unreadable_tab(&mut controller, "retry_queues_a", 2);
    assert!(controller.start_fuse());
    common::wait_for_settle(&mut controller, Duration::from_secs(120));
    match controller.job_view().state {
        job::RunState::Failed(_) => {}
        other => panic!("expected the first tab to fail, got {other:?}"),
    }

    open_mantis64_tab(&mut controller, "retry_queues_b", 3);

    controller.select_project(1);
    start_and_hold_at_pause(&mut controller, Duration::from_secs(120));

    controller.select_project(0);
    assert!(
        controller.retry_fuse(),
        "retry on a failed tab while another run is live must enqueue rather than refuse"
    );
    assert_eq!(
        controller.job_view().state,
        job::RunState::Queued { position: 2 }
    );

    controller.select_project(1);
    controller.pause_or_resume();
    common::wait_for_settle(&mut controller, Duration::from_secs(120));
    common::wait_for_settle(&mut controller, Duration::from_secs(120));

    controller.select_project(0);
    match controller.job_view().state {
        job::RunState::Failed(_) => {}
        other => {
            panic!("expected the retried tab to fail the same way once promoted, got {other:?}")
        }
    }
}

#[test]
fn a_second_start_queues_while_a_run_is_live() {
    let mut controller = controller_with_two_tabs("second_start_queues");
    start_and_hold_at_pause(&mut controller, Duration::from_secs(120));

    controller.select_project(1);
    assert!(
        controller.start_fuse(),
        "starting a second fuse while one is live must enqueue it, not refuse it"
    );
    assert_eq!(
        controller.job_view().state,
        job::RunState::Queued { position: 2 },
        "the second tab reads its own queued position"
    );

    controller.select_project(0);
    assert_eq!(
        controller.job_view().state,
        job::RunState::Paused,
        "the first run must be unaffected by the enqueued second start"
    );

    controller.cancel_fuse();
    common::wait_for_settle(&mut controller, Duration::from_secs(120));
}

#[test]
fn closing_the_owning_tab_mid_run_promotes_nothing() {
    let mut controller = AppController::new();
    controller.set_scratch_root_for_test(common::tree("closing_mid_run_scratch"));
    add_unreadable_tab(&mut controller, "closing_mid_run_a", 2);
    // The survivor: a different frame count than tab A's, so a leaked value
    // could not pass by coincidence.
    open_mantis64_tab(&mut controller, "closing_mid_run_b", 3);

    controller.select_project(0);
    assert!(controller.start_fuse());
    assert!(controller.any_job_running());

    controller.close_project(0);
    assert_eq!(controller.project_tabs().len(), 1);
    assert!(
        controller.any_job_running(),
        "the orphaned run keeps running until it settles"
    );

    assert!(
        controller.start_fuse(),
        "a press on the survivor while the orphaned run is still live enqueues it, rather than refusing"
    );
    assert_eq!(
        controller.job_view().state,
        job::RunState::Queued { position: 2 },
        "the survivor waits behind the orphaned run rather than starting immediately"
    );

    common::wait_for_settle(&mut controller, Duration::from_secs(120));
    assert!(!controller.any_job_running());

    assert_eq!(
        controller.project_cards().len(),
        1,
        "the orphaned run's failure card must not land on the survivor"
    );
    match controller.job_view().state {
        job::RunState::Fused { .. } => {}
        other => panic!("expected the promoted queued run to complete, got {other:?}"),
    }
    assert_eq!(controller.checkpoint_count(), Some(1));
}

// ---------------------------------------------------------------------
// A fuse writes no project: every checkpoint is held until the user saves,
// and a save is the one path that creates or changes a `.ffp`.
// ---------------------------------------------------------------------

/// Every path under `dir`, relative to it, sorted -- a directory tree's
/// whole state for a before/after comparison.
fn listing(dir: &Path) -> Vec<PathBuf> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            let path = entry.path();
            out.push(path.strip_prefix(root).unwrap().to_path_buf());
            if path.is_dir() {
                walk(root, &path, out);
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, dir, &mut out);
    out.sort();
    out
}

/// The frames directory `controller_with_frames(name, ..)` copied into.
fn frames_dir(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("{name}_frames"))
}

fn fuse_and_settle(controller: &mut AppController) {
    assert!(controller.start_fuse());
    common::wait_for_settle(controller, Duration::from_secs(120)).expect("the fuse must complete");
    // A commit now auto-enters Editor on the viewed tab; this file's tests
    // build fixtures through repeated fuses and frame-set changes, which are
    // Stacking-only, so back out to that baseline after every fuse.
    controller.set_mode(ShellMode::Stacking);
}

/// The project's record for composite blob `hash`, if it holds one.
fn blob_record(project: &Path, hash: &str) -> Option<Vec<u8>> {
    use focusforge_core::project::container::Index;
    let index = Index::read(project).unwrap();
    let name = format!("blobs/{hash}.zst");
    index
        .contains(&name)
        .then(|| index.read_entry(project, &name).unwrap())
}

#[test]
fn held_result_is_compressed_before_save() {
    use focusforge_core::project::Plane;
    use focusforge_core::project::blob::{self, ZSTD_LEVEL};

    let mut controller = controller_with_frames("held_compressed", 3);
    fuse_and_settle(&mut controller);
    controller.finish_compressions();
    let held = controller.held_checkpoints().pop().unwrap();
    let blob = held
        .compressed_composite
        .clone()
        .expect("the fused composite is compressed in the background");
    assert!(blob.path.is_file());
    let compressed = std::fs::read(&blob.path).unwrap();

    // Saving needs no second compression: the TIFF is gone.
    std::fs::remove_file(&held.composite).unwrap();
    let project = save_to_proposed(&mut controller);
    assert_eq!(
        blob_record(&project, &blob.blob.hash),
        Some(compressed),
        "the saved record is the background blob"
    );

    // A save right after the next fuse waits for its compression.
    controller.toggle_frame_excluded(2);
    fuse_and_settle(&mut controller);
    let held = controller.held_checkpoints().pop().unwrap();
    assert_eq!(held.sources.len(), 2);
    assert!(
        held.compressed_composite.is_none(),
        "nothing joined the compression yet"
    );
    let expected = blob::stage_plane(
        &held.composite,
        Plane::Composite,
        ZSTD_LEVEL,
        &common::tree("held_compressed_expected"),
    )
    .unwrap();
    assert!(controller.save_active_project(|_| panic!("an opened tab never asks where")));
    assert!(blob_record(&project, &expected.blob.hash).is_some());
}

/// Appends `len` dead bytes to the project through the container.
fn append_dead_bytes(project: &Path, len: u64) {
    use focusforge_core::project::container::{ContainerWriter, Index};
    use std::io::Read;
    let index = Index::read(project).unwrap();
    let mut writer = ContainerWriter::append(project, &index).unwrap();
    writer
        .put("filler.bin", &mut std::io::repeat(0).take(len))
        .unwrap();
    writer.drop_entry("filler.bin");
    writer.finish().unwrap();
}

#[test]
fn tab_reopens_after_compaction() {
    use focusforge_core::project::container::Index;

    let mut controller = controller_with_frames("compaction_reopen", 2);
    fuse_and_settle(&mut controller);
    let path = save_to_proposed(&mut controller);
    let head = Project::open(&path).unwrap().checkpoint().id.clone();
    append_dead_bytes(&path, 8 << 20);
    assert!(Index::read(&path).unwrap().mostly_dead());

    // Closing compacts in the background; reopening waits for it.
    controller.close_project(0);
    assert!(matches!(
        common::open_and_settle(&mut controller, std::slice::from_ref(&path)),
        OpenOutcome::Opened(_)
    ));
    assert_eq!(Index::read(&path).unwrap().dead_bytes(), 0);
    assert_eq!(Project::open(&path).unwrap().checkpoint().id, head);
    assert_eq!(controller.checkpoint_count(), Some(1));

    // Quitting compacts a tab that is still open.
    append_dead_bytes(&path, 8 << 20);
    assert!(Index::read(&path).unwrap().mostly_dead());
    controller.finish_compactions();
    assert_eq!(Index::read(&path).unwrap().dead_bytes(), 0);
    assert!(!project::partial_path(&path).exists());
    assert_eq!(Project::open(&path).unwrap().checkpoint().id, head);
}

#[test]
fn a_first_fuse_writes_no_project_file() {
    let mut controller = common::controller_with_frames("first_fuse_writes_nothing", 3);
    let root = frames_dir("first_fuse_writes_nothing");
    let before = listing(&root);

    fuse_and_settle(&mut controller);

    assert_eq!(
        listing(&root),
        before,
        "a fuse leaves the frames directory exactly as it was"
    );
    assert!(controller.project_tabs()[0].unsaved);
    assert_eq!(controller.checkpoint_count(), Some(1));
    match controller.canvas_feed(None) {
        CanvasFeed::Load {
            composite, zmap, ..
        } => {
            let zmap = zmap.expect("a readable Z-Map feeds the canvas");
            for plane in [&composite, &zmap] {
                assert!(plane.is_file());
                assert!(
                    !plane.starts_with(&root),
                    "{} is beside the frames",
                    plane.display()
                );
            }
        }
        other => panic!("a fused tab must feed its held planes, got {other:?}"),
    }
    let cards = controller.project_cards();
    let card = cards
        .iter()
        .find(|c| c.kind == "open")
        .expect("the tab has a card");
    assert!(card.picture.is_some());
}

#[test]
fn re_fuse_holds_each_checkpoint_in_memory() {
    let mut controller = controller_with_frames("re_fuse_holds", 2);
    let root = frames_dir("re_fuse_holds");
    let before = listing(&root);
    for count in 1..=3 {
        fuse_and_settle(&mut controller);
        assert_eq!(controller.checkpoint_count(), Some(count));
        assert_eq!(controller.held_checkpoints().len(), count);
        assert_eq!(listing(&root), before, "after fuse {count}");
    }
}

#[test]
fn save_is_enabled_only_with_unsaved_checkpoints() {
    let ctrl = Modifiers {
        ctrl: true,
        ..Modifiers::NONE
    };
    let mut controller = controller_with_frames("save_enabled", 2);
    let root = frames_dir("save_enabled");
    let before = listing(&root);

    assert!(!controller.save_enabled(), "nothing fused yet");
    controller.toggle_projects_overlay();
    assert_eq!(controller.chrome_key("s", ctrl), ChromeKey::Consumed);
    assert_eq!(listing(&root), before, "a consumed Ctrl+S writes nothing");
    controller.toggle_projects_overlay();

    fuse_and_settle(&mut controller);
    assert!(controller.save_enabled());
    controller.toggle_projects_overlay();
    assert_eq!(controller.chrome_key("s", ctrl), ChromeKey::SaveProject);

    save_to_proposed(&mut controller);
    assert!(!controller.save_enabled(), "a save leaves nothing to save");
    assert_eq!(controller.chrome_key("s", ctrl), ChromeKey::Consumed);
}

#[test]
fn ctrl_s_saves_with_the_overlay_closed() {
    let ctrl = Modifiers {
        ctrl: true,
        ..Modifiers::NONE
    };
    let mut controller = controller_with_frames("ctrl_s_closed_overlay", 2);
    let root = frames_dir("ctrl_s_closed_overlay");
    let before = listing(&root);

    assert!(!controller.projects_overlay_open());
    assert_eq!(controller.chrome_key("s", ctrl), ChromeKey::Consumed);
    assert_eq!(listing(&root), before, "a consumed Ctrl+S writes nothing");

    fuse_and_settle(&mut controller);
    assert_eq!(controller.chrome_key("s", ctrl), ChromeKey::SaveProject);

    save_to_proposed(&mut controller);
    assert_eq!(controller.chrome_key("s", ctrl), ChromeKey::Consumed);
    assert!(!controller.projects_overlay_open());
}

#[test]
fn file_chords_under_the_settings_modal() {
    let ctrl = Modifiers {
        ctrl: true,
        ..Modifiers::NONE
    };
    let mut controller = controller_with_two_tabs("file_chords_settings_modal");
    fuse_and_settle(&mut controller);
    assert!(controller.save_enabled());

    controller.open_settings();
    assert_eq!(controller.chrome_key("n", ctrl), ChromeKey::Consumed);
    assert_eq!(controller.chrome_key("o", ctrl), ChromeKey::Consumed);
    assert_eq!(
        controller.chrome_key("s", ctrl),
        ChromeKey::Consumed,
        "held checkpoints do not enable Ctrl+S under Settings"
    );
    assert!(
        controller.save_enabled(),
        "the consumed Ctrl+S wrote nothing"
    );

    controller.select_project(1);
    let tabs_before = controller.project_tabs().len();
    assert_eq!(
        controller.chrome_key("w", ctrl),
        ChromeKey::Consumed,
        "Ctrl+W closes nothing on an idle tab under Settings"
    );
    assert_eq!(
        controller.project_tabs().len(),
        tabs_before,
        "the tab is still open"
    );

    controller.close_settings();
    controller.select_project(0);
    assert_eq!(controller.chrome_key("n", ctrl), ChromeKey::NewProject);
    assert_eq!(controller.chrome_key("s", ctrl), ChromeKey::SaveProject);

    controller.select_project(1);
    assert_eq!(
        controller.chrome_key("w", ctrl),
        ChromeKey::Consumed,
        "Ctrl+W closes the idle tab once Settings is closed"
    );
    assert_eq!(controller.project_tabs().len(), tabs_before - 1);
}

#[test]
fn wheel_actions_are_blocked_under_the_settings_modal() {
    let mut controller = controller_with_frames("wheel_blocked_settings_modal", 3);
    controller.set_pane_geometry(
        PaneRect {
            x: 0.0,
            y: 0.0,
            width: 566.0,
            height: 748.0,
            scale_factor: 1.0,
        },
        PaneRect {
            x: 566.0,
            y: 0.0,
            width: 566.0,
            height: 748.0,
            scale_factor: 1.0,
        },
    );
    controller.fit_if_unfitted();
    let fitted = controller.zoom_readout();
    assert!(
        !fitted.is_empty(),
        "a fitted viewport reads a non-empty zoom"
    );

    let events: std::sync::Arc<Mutex<Vec<ShellEvent>>> =
        std::sync::Arc::new(Mutex::new(Vec::new()));
    let sink_events = events.clone();
    controller.set_sink(std::sync::Arc::new(move |event| {
        sink_events.lock().unwrap().push(event)
    }));

    controller.open_settings();
    controller.wheel(0.0, -60.0, 100.0, 100.0, Modifiers::NONE);
    assert!(
        events.lock().unwrap().is_empty(),
        "a wheel-triggered action must raise no event under Settings"
    );
    assert_eq!(
        controller.zoom_readout(),
        fitted,
        "zoom must not change under Settings"
    );

    controller.close_settings();
    controller.wheel(0.0, -60.0, 100.0, 100.0, Modifiers::NONE);
    assert!(
        !events.lock().unwrap().is_empty(),
        "the same wheel event fires its action once Settings is closed"
    );
    assert_ne!(
        controller.zoom_readout(),
        fitted,
        "zoom changes again once Settings is closed"
    );
}

#[test]
fn save_writes_every_held_checkpoint() {
    let mut controller = controller_with_frames("save_every_held", 3);
    let root = frames_dir("save_every_held");
    fuse_and_settle(&mut controller);
    controller.toggle_frame_excluded(2);
    fuse_and_settle(&mut controller);

    let held = controller.held_checkpoints().to_vec();
    assert_eq!(held.len(), 2);
    assert_ne!(held[0].sources, held[1].sources);

    let title = controller.project_tabs()[0].title.clone();
    let target = common::tree("save_every_held_elsewhere").join("saved.ffp");
    let mut asked = Vec::new();
    assert!(controller.save_active_project(|proposed| {
        asked.push(proposed.to_path_buf());
        Some(target.clone())
    }));
    assert_eq!(asked, [root.join(format!("{title}.ffp"))]);
    assert!(target.is_file());
    assert!(
        !listing(&root)
            .iter()
            .any(|p| p.extension().is_some_and(|e| e == "ffp")),
        "the file goes where the picker said, not beside the frames"
    );

    let chain = Project::open(&target).unwrap().checkpoint_chain().unwrap();
    assert_eq!(chain.len(), 2);
    for (checkpoint, held) in chain.iter().rev().zip(&held) {
        assert_eq!(checkpoint.created_at, held.created_at);
        assert_eq!(checkpoint.algorithm, held.algorithm);
        assert_eq!(checkpoint.params, held.params);
    }
    assert_ne!(chain[0].stack_fingerprint, chain[1].stack_fingerprint);

    assert!(!controller.project_tabs()[0].unsaved);
    assert_eq!(controller.checkpoint_count(), Some(2));
    for checkpoint in &held {
        let dir = checkpoint.composite.parent().unwrap();
        assert!(!dir.exists(), "{} survived the save", dir.display());
        assert!(
            !dir.parent().unwrap().exists(),
            "the tab's held directory is emptied away"
        );
    }
}

#[test]
fn refuse_after_save_leaves_the_file_untouched() {
    let mut controller = controller_with_frames("refuse_after_save", 2);
    fuse_and_settle(&mut controller);
    let path = save_to_proposed(&mut controller);
    let untouched = |path: &Path| {
        (
            std::fs::read(path).unwrap(),
            std::fs::metadata(path).unwrap().modified().unwrap(),
        )
    };

    let before = untouched(&path);
    fuse_and_settle(&mut controller);
    assert_eq!(untouched(&path), before, "a re-fuse of a saved tab");
    assert!(controller.project_tabs()[0].unsaved);
    assert!(controller.save_active_project(|_| panic!("a saved tab never asks where")));
    let chain_len = |path: &Path| {
        Project::open(path)
            .unwrap()
            .checkpoint_chain()
            .unwrap()
            .len()
    };
    assert_eq!(chain_len(&path), 2);

    let mut reopened = AppController::new();
    assert!(matches!(
        common::open_and_settle(&mut reopened, std::slice::from_ref(&path)),
        OpenOutcome::Opened(_)
    ));
    reopened.set_scratch_root_for_test(common::tree("refuse_after_save_reopened_scratch"));
    assert!(!reopened.project_tabs()[0].unsaved);

    let before = untouched(&path);
    fuse_and_settle(&mut reopened);
    fuse_and_settle(&mut reopened);
    assert_eq!(untouched(&path), before, "a re-fuse of a reopened project");
    assert!(reopened.project_tabs()[0].unsaved);
    assert!(reopened.save_active_project(|_| panic!("an opened project never asks where")));
    assert_eq!(chain_len(&path), 4, "two fuses since the last save");
}

#[cfg(unix)]
#[test]
fn a_failed_save_keeps_the_project_in_memory() {
    let mut controller = controller_with_frames("failed_save", 2);
    fuse_and_settle(&mut controller);
    let held_before: Vec<PathBuf> = controller
        .held_checkpoints()
        .iter()
        .map(|h| h.composite.clone())
        .collect();
    let still_in_memory = |controller: &mut AppController| {
        assert!(controller.project_tabs()[0].unsaved);
        let held: Vec<PathBuf> = controller
            .held_checkpoints()
            .iter()
            .map(|h| h.composite.clone())
            .collect();
        assert_eq!(held, held_before);
        assert!(held.iter().all(|p| p.is_file()));
        assert!(matches!(
            controller.canvas_feed(None),
            CanvasFeed::Load { .. }
        ));
    };

    assert!(!controller.save_active_project(|_| None));
    assert!(
        controller.notifications().is_empty(),
        "a cancelled dialog is not a failure"
    );
    assert!(
        controller.notifications().is_empty(),
        "a cancelled dialog appends no record"
    );
    still_in_memory(&mut controller);

    let Some(empty) = common::readonly_dir("failed_save_read_only_empty", 0o555, |_| {}) else {
        return;
    };
    let target = empty.join("saved.ffp");
    let saved = controller.save_active_project(|_| Some(target.clone()));
    let left = listing(&empty);
    assert!(!saved);
    assert!(left.is_empty(), "nothing was left behind: {left:?}");
    let notification = controller
        .notifications()
        .last()
        .cloned()
        .expect("a failed save says why");
    assert_eq!(notification.target, Some(target.clone()));
    assert_failed_save(&notification, &target);
    let cause = &notification.message.values[1];
    assert!(cause.contains("Permission denied"), "{cause}");
    assert_eq!(controller.notifications().len(), 1);
    still_in_memory(&mut controller);

    let Some(holding) = common::readonly_dir("failed_save_read_only_existing", 0o555, |dir| {
        std::fs::write(dir.join("existing.ffp"), b"an earlier project").unwrap();
    }) else {
        return;
    };
    let existing = holding.join("existing.ffp");
    let saved = controller.save_active_project(|_| Some(existing.clone()));
    let left = listing(&holding);
    assert!(!saved);
    assert_eq!(left, [PathBuf::from("existing.ffp")]);
    assert_eq!(std::fs::read(&existing).unwrap(), b"an earlier project");
    let notification = controller
        .notifications()
        .last()
        .cloned()
        .expect("a failed save says why");
    assert_eq!(notification.target, Some(existing.clone()));
    assert_failed_save(&notification, &existing);
    assert_eq!(controller.notifications().len(), 2);
    still_in_memory(&mut controller);
}

// ---------------------------------------------------------------------
// The unsaved-close guard: every close path asks the same question when a
// tab holds checkpoints no `.ffp` contains, and only then.
// ---------------------------------------------------------------------

#[test]
fn a_close_asks_only_with_held_checkpoints() {
    let mut controller = controller_with_three_tabs("asks_only_with_held");
    controller.select_project(1);
    fuse_and_settle(&mut controller);
    controller.select_project(2);
    fuse_and_settle(&mut controller);
    save_to_proposed(&mut controller);

    let mut now = Instant::now();
    let tabs_before = controller.project_tabs().len();
    controller.request_close_at(0, now);
    assert!(
        controller.pending_close().is_none(),
        "a never-fused tab closes at once"
    );
    assert_eq!(controller.project_tabs().len(), tabs_before - 1);

    now += Duration::from_secs(1);
    let tabs_before = controller.project_tabs().len();
    controller.request_close_at(1, now);
    assert!(
        controller.pending_close().is_none(),
        "a fused-then-saved tab closes at once"
    );
    assert_eq!(controller.project_tabs().len(), tabs_before - 1);

    now += Duration::from_secs(1);
    let tabs_before = controller.project_tabs().len();
    controller.request_close_at(0, now);
    assert!(
        controller.pending_close().is_some(),
        "a fused, unsaved tab asks first"
    );
    assert_eq!(
        controller.project_tabs().len(),
        tabs_before,
        "asking leaves the tab open"
    );
}

#[test]
fn every_close_path_asks_the_same_question() {
    let ctrl = Modifiers {
        ctrl: true,
        ..Modifiers::NONE
    };
    let mut controller = controller_with_two_tabs("every_close_path_asks");
    fuse_and_settle(&mut controller);
    controller.select_project(1);
    fuse_and_settle(&mut controller);
    fuse_and_settle(&mut controller);

    let title1 = controller.project_tabs()[1].title.clone();
    assert_eq!(controller.chrome_key("w", ctrl), ChromeKey::Consumed);
    let copy = controller
        .pending_close()
        .expect("Ctrl+W on the active, fused tab asks");
    assert_eq!(english(&copy.context), format!("Closing {title1}"));
    let body = english_phrases(&copy.body);
    assert!(body.starts_with("2 unsaved checkpoints"), "{body}");
    controller.cancel_close();

    let title0 = controller.project_tabs()[0].title.clone();
    controller.request_close(0);
    let copy = controller
        .pending_close()
        .expect("request_close on the inactive, fused tab asks");
    assert_eq!(english(&copy.context), format!("Closing {title0}"));
    let body = english_phrases(&copy.body);
    assert!(body.starts_with("1 unsaved checkpoint"), "{body}");
}

#[test]
fn cancelling_a_close_keeps_everything() {
    let mut controller = controller_with_frames("cancelling_a_close", 2);
    fuse_and_settle(&mut controller);
    let held_before: Vec<PathBuf> = controller
        .held_checkpoints()
        .iter()
        .map(|h| h.composite.clone())
        .collect();

    controller.request_close(0);
    assert!(controller.pending_close().is_some());
    controller.cancel_close();

    assert!(controller.pending_close().is_none());
    assert_eq!(controller.project_tabs().len(), 1);
    assert!(controller.save_enabled());
    let held_after: Vec<PathBuf> = controller
        .held_checkpoints()
        .iter()
        .map(|h| h.composite.clone())
        .collect();
    assert_eq!(held_after, held_before);
    for path in &held_after {
        assert!(
            path.is_file(),
            "{} must survive a cancelled close",
            path.display()
        );
    }
}

#[test]
fn closing_without_saving_drops_the_held_checkpoints() {
    let mut controller = controller_with_frames("closing_without_saving", 2);
    let root = frames_dir("closing_without_saving");
    let before = listing(&root);
    fuse_and_settle(&mut controller);
    let held = controller.held_checkpoints().to_vec();
    assert!(!held.is_empty());

    controller.request_close(0);
    assert!(controller.pending_close().is_some());
    controller.close_without_saving();

    assert!(controller.pending_close().is_none());
    assert_eq!(controller.project_tabs().len(), 0);
    assert_eq!(
        listing(&root),
        before,
        "closing without saving leaves the frames directory untouched"
    );
    assert!(
        !listing(&root)
            .iter()
            .any(|p| p.extension().is_some_and(|e| e == "ffp")),
        "no .ffp was written"
    );
    for checkpoint in &held {
        let dir = checkpoint.composite.parent().unwrap();
        assert!(
            !dir.exists(),
            "{} survived closing without saving",
            dir.display()
        );
    }
}

#[test]
fn save_and_close_saves_that_tab_then_closes_it() {
    let outer = "save_and_close_saves_that_tab";
    let mut controller = controller_with_two_tabs(outer);
    let root_b = frames_dir(&format!("{outer}_b"));

    fuse_and_settle(&mut controller);
    let title0 = controller.project_tabs()[0].title.clone();
    let held0_before: Vec<PathBuf> = controller
        .held_checkpoints()
        .iter()
        .map(|h| h.composite.clone())
        .collect();

    controller.select_project(1);
    fuse_and_settle(&mut controller);
    controller.select_project(0);

    controller.request_close(1);
    assert!(controller.pending_close().is_some());
    let target = common::tree(&format!("{outer}_elsewhere")).join("tab1.ffp");
    let mut asked = Vec::new();
    assert!(controller.save_and_close(|proposed| {
        asked.push(proposed.to_path_buf());
        Some(target.clone())
    }));
    assert!(
        asked[0].starts_with(&root_b),
        "a never-saved tab proposes a path inside its own frames directory: {asked:?}"
    );
    assert!(target.is_file());
    assert!(controller.pending_close().is_none());
    assert_eq!(controller.project_tabs().len(), 1);
    assert_eq!(
        controller.project_tabs()[0].title,
        title0,
        "the other tab is untouched"
    );
    let held0_after: Vec<PathBuf> = controller
        .held_checkpoints()
        .iter()
        .map(|h| h.composite.clone())
        .collect();
    assert_eq!(held0_after, held0_before);

    // Past `AppController::CLOSE_DEBOUNCE`, so the next close is not the
    // one just above's double-click guard swallowing it.
    std::thread::sleep(Duration::from_millis(350));

    // A cancelled picker leaves a never-saved, fused tab open with its
    // checkpoints held.
    open_mantis64_tab(&mut controller, &format!("{outer}_c"), 2);
    let new_index = controller.project_tabs().len() - 1;
    fuse_and_settle(&mut controller);
    let tabs_before = controller.project_tabs().len();

    controller.request_close(new_index);
    assert!(controller.pending_close().is_some());
    assert!(!controller.save_and_close(|_| None));
    assert!(
        controller.pending_close().is_none(),
        "the question clears either way"
    );
    assert_eq!(
        controller.project_tabs().len(),
        tabs_before,
        "a cancelled picker leaves the tab open"
    );
    assert!(!controller.held_checkpoints().is_empty());

    // Reopening and re-fusing the tab saved above appends without asking.
    assert!(matches!(
        common::open_and_settle(&mut controller, std::slice::from_ref(&target)),
        OpenOutcome::Opened(_)
    ));
    let reopened_index = controller.project_tabs().len() - 1;
    fuse_and_settle(&mut controller);
    let tabs_before = controller.project_tabs().len();

    controller.request_close(reopened_index);
    assert!(controller.pending_close().is_some());
    assert!(controller.save_and_close(|_| panic!("an opened tab never asks where")));
    assert_eq!(controller.project_tabs().len(), tabs_before - 1);

    let chain = Project::open(&target).unwrap().checkpoint_chain().unwrap();
    assert_eq!(
        chain.len(),
        2,
        "the second fuse appended onto the same file"
    );
}

#[test]
fn chords_are_consumed_while_a_close_is_pending() {
    let ctrl = Modifiers {
        ctrl: true,
        ..Modifiers::NONE
    };
    let mut controller = controller_with_frames("chords_consumed_pending", 2);
    let root = frames_dir("chords_consumed_pending");
    fuse_and_settle(&mut controller);
    controller.request_close(0);
    assert!(controller.pending_close().is_some());

    let before = listing(&root);
    let tabs_before = controller.project_tabs().len();
    for key in ["n", "o", "s", "w"] {
        assert_eq!(
            controller.chrome_key(key, ctrl),
            ChromeKey::Consumed,
            "{key} while a close is pending"
        );
    }
    assert_eq!(controller.project_tabs().len(), tabs_before);
    assert_eq!(
        listing(&root),
        before,
        "nothing is written while the question is open"
    );
    assert!(
        controller.pending_close().is_some(),
        "the question is still pending"
    );
}

#[test]
fn close_guard_is_pushed_to_the_window() {
    use slint::ComponentHandle;

    common::init_window_backend();
    let app = focusforge_gui::AppWindow::new().unwrap();
    app.window().set_size(slint::PhysicalSize::new(1440, 900));

    let mut controller = controller_with_two_tabs("close_guard_pushed");
    fuse_and_settle(&mut controller);
    let now = Instant::now();
    controller.request_close_at(0, now);
    assert!(controller.pending_close().is_some());

    let controller = std::sync::Arc::new(std::sync::Mutex::new(controller));
    focusforge_gui::bridge::push_projects(&app, &controller);
    assert!(app.global::<Shell>().get_close_guard_open());
    assert!(!app.global::<Shell>().get_close_guard_body().is_empty());

    controller.lock().unwrap().cancel_close();
    focusforge_gui::bridge::push_projects(&app, &controller);
    assert!(!app.global::<Shell>().get_close_guard_open());

    let tabs_before = controller.lock().unwrap().project_tabs().len();
    controller
        .lock()
        .unwrap()
        .request_close_at(1, now + Duration::from_millis(100));
    assert_eq!(
        controller.lock().unwrap().project_tabs().len(),
        tabs_before - 1,
        "tab 1 has nothing held and closes at once"
    );

    let tabs_before = controller.lock().unwrap().project_tabs().len();
    controller
        .lock()
        .unwrap()
        .request_close_at(0, now + Duration::from_millis(200));
    focusforge_gui::bridge::push_projects(&app, &controller);
    assert!(
        !app.global::<Shell>().get_close_guard_open(),
        "inside the debounce, the request is ignored"
    );
    assert_eq!(
        controller.lock().unwrap().project_tabs().len(),
        tabs_before,
        "a debounced request neither closes nor asks"
    );
}

#[test]
fn quit_asks_only_with_held_checkpoints() {
    let mut controller = controller_with_two_tabs("quit_asks_only");

    let events: std::sync::Arc<Mutex<Vec<ShellEvent>>> =
        std::sync::Arc::new(Mutex::new(Vec::new()));
    let sink_events = events.clone();
    controller.set_sink(std::sync::Arc::new(move |event| {
        sink_events.lock().unwrap().push(event)
    }));

    controller.window_close();
    assert!(
        events
            .lock()
            .unwrap()
            .iter()
            .any(|e| matches!(e, ShellEvent::WindowCloseRequested)),
        "an all-idle window quits at once"
    );
    assert!(controller.pending_quit_copy().is_none());

    events.lock().unwrap().clear();
    fuse_and_settle(&mut controller);
    let tabs_before = controller.project_tabs().len();
    controller.window_close();
    assert!(
        !events
            .lock()
            .unwrap()
            .iter()
            .any(|e| matches!(e, ShellEvent::WindowCloseRequested)),
        "a window with a fused tab does not quit at once"
    );
    assert!(controller.pending_quit_copy().is_some());
    assert_eq!(
        controller.project_tabs().len(),
        tabs_before,
        "no tab is touched while the quit question is open"
    );
}

#[test]
fn cancelling_or_forcing_a_quit() {
    let mut controller = controller_with_two_tabs("cancelling_or_forcing_a_quit");
    fuse_and_settle(&mut controller);
    let held0: Vec<PathBuf> = controller
        .held_checkpoints()
        .iter()
        .map(|h| h.composite.clone())
        .collect();
    assert!(!held0.is_empty());

    controller.select_project(1);
    fuse_and_settle(&mut controller);
    let held1: Vec<PathBuf> = controller
        .held_checkpoints()
        .iter()
        .map(|h| h.composite.clone())
        .collect();
    assert!(!held1.is_empty());

    controller.window_close();
    assert!(controller.pending_quit_copy().is_some());
    controller.cancel_quit();

    assert!(controller.pending_quit_copy().is_none());
    assert_eq!(controller.project_tabs().len(), 2);
    controller.select_project(0);
    assert_eq!(
        controller
            .held_checkpoints()
            .iter()
            .map(|h| h.composite.clone())
            .collect::<Vec<_>>(),
        held0,
        "tab 0's held checkpoints survive Cancel"
    );
    controller.select_project(1);
    assert_eq!(
        controller
            .held_checkpoints()
            .iter()
            .map(|h| h.composite.clone())
            .collect::<Vec<_>>(),
        held1,
        "tab 1's held checkpoints survive Cancel"
    );

    let events: std::sync::Arc<Mutex<Vec<ShellEvent>>> =
        std::sync::Arc::new(Mutex::new(Vec::new()));
    let sink_events = events.clone();
    controller.set_sink(std::sync::Arc::new(move |event| {
        sink_events.lock().unwrap().push(event)
    }));

    controller.window_close();
    assert!(controller.pending_quit_copy().is_some());
    controller.quit_without_saving();

    assert!(
        events
            .lock()
            .unwrap()
            .iter()
            .any(|e| matches!(e, ShellEvent::WindowCloseRequested)),
        "Quit without saving emits WindowCloseRequested"
    );
    assert!(controller.pending_quit_copy().is_none());
    for path in held0.iter().chain(held1.iter()) {
        assert!(
            path.is_file(),
            "{} must survive quitting without saving -- nothing is written or removed",
            path.display()
        );
    }
}

#[test]
fn save_all_and_quit_saves_every_unsaved_tab() {
    let outer = "save_all_and_quit";
    let mut controller = controller_with_two_tabs(outer);
    let root_b = frames_dir(&format!("{outer}_b"));

    // Tab 0: saved once, then re-fused so it holds one more unsaved
    // checkpoint an opened project appends onto.
    fuse_and_settle(&mut controller);
    let target0 = save_to_proposed(&mut controller);
    fuse_and_settle(&mut controller);
    assert!(!controller.held_checkpoints().is_empty());

    // Tab 1: never saved.
    controller.select_project(1);
    fuse_and_settle(&mut controller);
    controller.select_project(0);

    let target1 = common::tree(&format!("{outer}_elsewhere")).join("tab1.ffp");
    let asked = std::cell::RefCell::new(Vec::new());
    controller.window_close();
    assert!(controller.pending_quit_copy().is_some());
    assert!(controller.save_all_and_quit(|proposed| {
        asked.borrow_mut().push(proposed.to_path_buf());
        Some(target1.clone())
    }));
    let asked = asked.into_inner();

    assert_eq!(
        asked.len(),
        1,
        "the picker is asked only for the never-saved tab: {asked:?}"
    );
    assert!(
        asked[0].starts_with(&root_b),
        "a never-saved tab proposes a path inside its own frames directory: {asked:?}"
    );
    assert!(target1.is_file());
    let chain0 = Project::open(&target0).unwrap().checkpoint_chain().unwrap();
    assert_eq!(
        chain0.len(),
        2,
        "the opened tab appended with no picker call"
    );
    assert!(controller.pending_quit_copy().is_none());
    controller.select_project(0);
    assert!(controller.held_checkpoints().is_empty());
    controller.select_project(1);
    assert!(controller.held_checkpoints().is_empty());

    // A second run: tab 0 (opened, re-fused) saves first, then tab 1
    // (never-saved) cancels the picker -- the quit is cancelled but tab 0's
    // save earlier in this same run is not undone.
    let outer2 = "save_all_and_quit_cancelled";
    let mut controller = controller_with_two_tabs(outer2);
    fuse_and_settle(&mut controller);
    let target0b = save_to_proposed(&mut controller);
    fuse_and_settle(&mut controller);
    assert!(!controller.held_checkpoints().is_empty());

    controller.select_project(1);
    fuse_and_settle(&mut controller);
    let held1_before: Vec<PathBuf> = controller
        .held_checkpoints()
        .iter()
        .map(|h| h.composite.clone())
        .collect();
    assert!(!held1_before.is_empty());
    controller.select_project(0);

    controller.window_close();
    assert!(controller.pending_quit_copy().is_some());
    assert!(!controller.save_all_and_quit(|_| None));

    assert!(
        controller.pending_quit_copy().is_none(),
        "the quit is cancelled either way"
    );
    let chain0b = Project::open(&target0b)
        .unwrap()
        .checkpoint_chain()
        .unwrap();
    assert_eq!(
        chain0b.len(),
        2,
        "tab 0's save, already done this run, is not undone by the cancellation"
    );
    controller.select_project(0);
    assert!(
        controller.held_checkpoints().is_empty(),
        "tab 0 is saved and no longer holds anything"
    );
    controller.select_project(1);
    assert_eq!(
        controller
            .held_checkpoints()
            .iter()
            .map(|h| h.composite.clone())
            .collect::<Vec<_>>(),
        held1_before,
        "tab 1's checkpoint stays held after the picker cancels"
    );
}

#[test]
fn quit_and_close_questions_cannot_overlap() {
    let mut controller = controller_with_two_tabs("quit_and_close_cannot_overlap");
    fuse_and_settle(&mut controller);
    controller.select_project(1);
    fuse_and_settle(&mut controller);
    controller.select_project(0);

    // `window_close` is a no-op while a close question is pending.
    controller.request_close(0);
    assert!(controller.pending_close().is_some());
    let tabs_before = controller.project_tabs().len();
    controller.window_close();
    assert!(
        controller.pending_quit_copy().is_none(),
        "window_close is a no-op while a close question is pending"
    );
    assert_eq!(controller.project_tabs().len(), tabs_before);
    controller.cancel_close();

    // `request_close_at` is a no-op while a quit question is pending.
    controller.window_close();
    assert!(controller.pending_quit_copy().is_some());
    let now = Instant::now();
    let tabs_before = controller.project_tabs().len();
    controller.request_close_at(1, now);
    assert!(
        controller.pending_close().is_none(),
        "request_close_at is a no-op while a quit question is pending"
    );
    assert_eq!(controller.project_tabs().len(), tabs_before);
}

// ---------------------------------------------------------------------
// Unsaved strokes: the fuse, close and quit questions, the unsaved mark
// and the Projects card's checkpoint count.
// ---------------------------------------------------------------------

/// A one-dab brush stroke of source 1 at `(x, 10)`.
fn dab(x: i32) -> job::Op {
    job::Op::frame_stroke(1, vec![Point { x, y: 10 }], 0.5, 0.0)
}

/// Enters the editor on the active tab and paints `strokes` dabs.
fn paint_strokes(controller: &mut AppController, strokes: i32) {
    common::enter_editor(controller);
    for i in 0..strokes {
        common::paint(controller, dab(10 + 4 * i));
    }
}

fn live_ops(controller: &AppController) -> usize {
    controller.edit_session().map_or(0, |s| s.op_count())
}

/// An unsaved fused tab over `frames` frames, back in Stacking mode with
/// `strokes` strokes in live.
fn painted_tab(name: &str, frames: usize, strokes: i32) -> AppController {
    let mut controller = controller_with_frames(name, frames);
    fuse_and_settle(&mut controller);
    paint_strokes(&mut controller, strokes);
    controller.set_mode(ShellMode::Stacking);
    controller
}

/// An opened tab holding two saved checkpoints and nothing else, in
/// Stacking mode.
fn two_saved(name: &str) -> (AppController, PathBuf) {
    let mut controller = controller_with_frames(name, 2);
    fuse_and_settle(&mut controller);
    let path = save_to_proposed(&mut controller);
    fuse_and_settle(&mut controller);
    assert!(controller.save_active_project(|_| panic!("a saved tab never asks where")));
    assert_eq!(controller.checkpoints_panel().row_count, 2);
    (controller, path)
}

/// Queues the delete of the first listed row `pick` accepts.
fn delete_listed(
    controller: &mut AppController,
    pick: impl Fn(&focusforge_gui::checkpoints::CheckpointEntry) -> bool,
) {
    let row = controller
        .checkpoints_panel()
        .entries
        .iter()
        .position(|entry| entry.id.is_some() && pick(entry))
        .expect("a listed row matches");
    controller.request_checkpoint_delete(row);
    assert!(controller.pending_checkpoint_delete_copy().is_some());
    controller.confirm_checkpoint_delete();
}

fn is_held(entry: &focusforge_gui::checkpoints::CheckpointEntry) -> bool {
    entry
        .id
        .as_deref()
        .is_some_and(|id| id.starts_with("held:"))
}

/// `(id, parent, op count, fused)` of every checkpoint `.ffp` holds.
fn saved_rows(path: &Path) -> Vec<(String, Option<String>, usize, bool)> {
    Project::open(path)
        .unwrap()
        .history()
        .all()
        .iter()
        .map(|c| {
            (
                c.id.clone(),
                c.parent.clone(),
                c.ops.len(),
                c.fuse.is_some(),
            )
        })
        .collect()
}

fn count_of(events: &Mutex<Vec<ShellEvent>>, wanted: ShellEvent) -> usize {
    events
        .lock()
        .unwrap()
        .iter()
        .filter(|e| **e == wanted)
        .count()
}

/// The Projects card of the active tab.
fn active_card(controller: &AppController) -> focusforge_gui::overlay::CardView {
    let title = controller.project_tabs()[controller.active_project().unwrap()]
        .title
        .clone();
    controller
        .project_cards()
        .into_iter()
        .find(|card| card.opened && card.project_name == title)
        .expect("the active tab has a card")
}

#[test]
fn a_fuse_asks_before_dropping_unsaved_ops() {
    // One stroke: the question, its copy, and no close or quit over it.
    let mut c = painted_tab("fuse_asks_one", 2, 1);
    assert!(!c.start_fuse(), "a press over a stroke starts nothing");
    let copy = c.pending_fuse_copy().expect("the press asks");
    assert_eq!(english(&copy.title), "Save your edits first?");
    assert_eq!(
        english(&copy.context),
        format!("Fusing {}", c.project_tabs()[0].title)
    );
    assert_eq!(
        english_phrases(&copy.body),
        "1 unsaved brush stroke will be lost."
    );
    assert_eq!(english(&copy.secondary_label), "Save and fuse");
    assert_eq!(english(&copy.confirm_label), "Fuse anyway");
    assert!(!c.any_job_running());
    c.window_close();
    c.request_close(0);
    assert!(c.pending_quit_copy().is_none() && c.pending_close().is_none());
    assert_eq!(c.project_tabs().len(), 1);
    assert!(!c.start_fuse());
    assert!(
        !c.any_job_running(),
        "a second press under the question starts nothing"
    );

    // Cancel keeps the stroke and starts nothing.
    c.close_guard_cancelled();
    assert!(c.pending_fuse_copy().is_none());
    assert_eq!(live_ops(&c), 1);
    assert!(!c.any_job_running());

    // The save answer keeps the stroke as one checkpoint of the origin, then
    // fuses on top of it.
    assert!(!c.start_fuse());
    let rows = c.checkpoints_panel().row_count;
    assert!(c.close_guard_secondary_pressed(|_| None));
    assert!(c.any_job_running());
    assert_eq!(c.checkpoints_panel().row_count, rows + 1);
    assert_eq!(live_ops(&c), 0);
    settle_all(&mut c);
    let path = save_to_proposed(&mut c);
    let rows = saved_rows(&path);
    assert_eq!(rows.len(), 3);
    let origin = rows.iter().find(|r| r.1.is_none()).expect("the origin");
    let snapshot = rows
        .iter()
        .find(|r| r.2 == 1)
        .expect("the strokes' checkpoint");
    assert_eq!(snapshot.1.as_deref(), Some(origin.0.as_str()));
    let result = rows
        .iter()
        .find(|r| r.3 && r.1.is_some())
        .expect("the fused result");
    assert_eq!(result.1.as_deref(), Some(snapshot.0.as_str()));

    // The destructive answer fuses and the strokes are gone once it commits.
    let mut c = painted_tab("fuse_asks_confirm", 2, 3);
    assert!(!c.start_fuse());
    assert_eq!(
        english_phrases(&c.pending_fuse_copy().unwrap().body),
        "3 unsaved brush strokes will be lost."
    );
    c.close_guard_confirmed();
    assert!(c.any_job_running());
    settle_all(&mut c);
    assert_eq!(live_ops(&c), 0);
    assert_eq!(
        c.held_checkpoints().len(),
        2,
        "no checkpoint of the strokes"
    );

    // No strokes: both a never-fused and a fused tab start at once.
    let mut c = controller_with_frames("fuse_asks_none", 2);
    assert!(c.start_fuse());
    assert!(c.pending_fuse_copy().is_none());
    settle_all(&mut c);
    assert!(c.start_fuse());
    assert!(c.pending_fuse_copy().is_none());
    settle_all(&mut c);

    // Retry asks the same question.
    let mut c = painted_tab("fuse_asks_retry", 2, 1);
    assert!(!c.retry_fuse());
    assert!(c.pending_fuse_copy().is_some());
    c.close_guard_cancelled();
    assert!(!c.any_job_running());
    assert!(!c.retry_fuse());
    assert!(c.close_guard_secondary_pressed(|_| None));
    assert!(c.any_job_running());
    settle_all(&mut c);

    // A confirmed frame-set change asks before its re-fuse; Cancel leaves
    // the frames changed.
    let mut c = painted_tab("fuse_asks_frames", 3, 1);
    c.remove_frame(1);
    assert!(c.pending_frame_change().is_some());
    assert!(!c.confirm_frame_change());
    assert!(c.pending_fuse_copy().is_some());
    c.close_guard_cancelled();
    assert!(!c.any_job_running());
    assert_eq!(live_ops(&c), 1);
    assert_eq!(common::frame_rows(&c).len(), 2);

    // `Run again` after a cancelled run asks.
    let mut c = painted_tab("fuse_asks_run_again", 2, 1);
    assert!(!c.start_fuse());
    // The first fuse cached the alignment; a re-fuse that reuses it would
    // be too short to cancel.
    let scratch =
        std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("fuse_asks_run_again_scratch");
    std::fs::remove_dir_all(scratch.join("stage-cache"))
        .expect("the first fuse cached its alignment");
    c.close_guard_confirmed();
    // Held before the run can reach its last boundary: a two-frame run
    // that is only paused once it has ticked can finish first.
    c.pause_or_resume();
    c.cancel_fuse();
    settle_all(&mut c);
    assert_eq!(live_ops(&c), 1, "a cancelled run keeps the strokes");
    let card = c
        .project_cards()
        .iter()
        .position(|card| card.kind == "cancelled")
        .expect("the cancelled card");
    assert!(!c.run_gallery_action(card));
    assert!(c.pending_fuse_copy().is_some());
    c.close_guard_cancelled();
    assert!(!c.any_job_running());
    assert!(!c.run_gallery_action(card));
    assert!(c.close_guard_secondary_pressed(|_| None));
    assert!(c.any_job_running());
    settle_all(&mut c);

    // While another tab's run is live the question still comes first and no
    // queue slot is taken until it is answered.
    let mut c = controller_with_two_tabs("fuse_asks_other_run");
    fuse_and_settle(&mut c);
    paint_strokes(&mut c, 1);
    c.set_mode(ShellMode::Stacking);
    c.select_project(1);
    assert!(c.start_fuse());
    c.select_project(0);
    assert!(!c.start_fuse());
    assert!(c.pending_fuse_copy().is_some());
    assert_eq!(c.project_tabs()[0].run_mark_icon, "");
    c.close_guard_cancelled();
    assert_eq!(c.project_tabs()[0].run_mark_icon, "");
    assert!(!c.start_fuse());
    c.close_guard_confirmed();
    assert_eq!(c.project_tabs()[0].run_mark_icon, "ellipsis");
    settle_all(&mut c);

    // A save that makes no checkpoint starts no run.
    let mut c = painted_tab("fuse_asks_no_checkpoint", 2, 1);
    assert!(!c.start_fuse());
    c.set_mode(ShellMode::Editor);
    c.undo();
    assert_eq!(live_ops(&c), 0);
    assert!(!c.close_guard_secondary_pressed(|_| None));
    assert!(!c.any_job_running());
}

#[test]
fn a_close_asks_with_unsaved_ops() {
    let ctrl = Modifiers {
        ctrl: true,
        ..Modifiers::NONE
    };

    // An opened tab with two strokes and nothing in memory asks.
    let mut c = controller_with_frames("close_asks_opened", 2);
    fuse_and_settle(&mut c);
    save_to_proposed(&mut c);
    paint_strokes(&mut c, 2);
    c.request_close(0);
    let copy = c.pending_close().expect("two strokes ask");
    assert_eq!(english_phrases(&copy.body), "2 unsaved brush strokes.");
    assert_eq!(english(&copy.secondary_label), "Save and close");
    assert_eq!(english(&copy.confirm_label), "Close anyway");
    c.cancel_close();
    assert_eq!(c.chrome_key("w", ctrl), ChromeKey::Consumed);
    assert_eq!(c.pending_close().expect("Ctrl+W asks").body, copy.body);
    c.cancel_close();

    // Undoing every stroke lets it close at once.
    c.undo();
    c.undo();
    assert_eq!(live_ops(&c), 0);
    c.request_close(0);
    assert!(c.pending_close().is_none());
    assert!(c.project_tabs().is_empty());

    // A never-saved tab counts its checkpoint beside the stroke.
    let mut c = controller_with_frames("close_asks_unsaved", 2);
    fuse_and_settle(&mut c);
    paint_strokes(&mut c, 1);
    c.request_close(0);
    let copy = c.pending_close().expect("a stroke and a checkpoint ask");
    assert_eq!(
        english_phrases(&copy.body),
        "1 unsaved brush stroke, 1 unsaved checkpoint."
    );

    // A queued delete alone asks.
    let (mut c, _) = two_saved("close_asks_delete");
    delete_listed(&mut c, |entry| !entry.selected);
    c.request_close(0);
    let copy = c.pending_close().expect("a queued delete asks");
    assert_eq!(english_phrases(&copy.body), "1 checkpoint to delete.");
    c.cancel_close();

    // All three at once, in a fixed order.
    paint_strokes(&mut c, 1);
    assert!(c.save_checkpoint());
    paint_strokes(&mut c, 2);
    c.request_close(0);
    let copy = c
        .pending_close()
        .expect("strokes, a checkpoint and a delete ask");
    assert_eq!(
        english_phrases(&copy.body),
        "2 unsaved brush strokes, 1 unsaved checkpoint, 1 checkpoint to delete."
    );

    // A deleted in-memory row is neither a checkpoint nor a delete.
    let mut c = controller_with_frames("close_asks_deleted_held", 2);
    fuse_and_settle(&mut c);
    save_to_proposed(&mut c);
    paint_strokes(&mut c, 1);
    assert!(c.save_checkpoint());
    delete_listed(&mut c, is_held);
    c.request_close(0);
    assert!(c.pending_close().is_none());
    assert!(c.project_tabs().is_empty());
}

#[test]
fn quit_asks_with_unsaved_ops() {
    let mut c = controller_with_two_tabs("quit_asks_unsaved");
    fuse_and_settle(&mut c);
    let path0 = save_to_proposed(&mut c);
    paint_strokes(&mut c, 1);
    c.select_project(1);
    fuse_and_settle(&mut c);
    paint_strokes(&mut c, 1);
    let events = record_events(&mut c);

    c.window_close();
    let copy = c.pending_quit_copy().expect("two tabs hold unsaved work");
    let body = english_phrases(&copy.body);
    assert!(body.starts_with("2 projects have unsaved work"), "{body}");
    let target = common::tree("quit_asks_unsaved_out").join("tab1.ffp");
    assert!(c.close_guard_secondary_pressed(|_| Some(target.clone())));
    assert_eq!(count_of(&events, ShellEvent::WindowCloseRequested), 1);

    let rows = saved_rows(&path0);
    assert_eq!(rows.len(), 2);
    let origin = rows.iter().find(|r| r.1.is_none()).unwrap();
    let child = rows
        .iter()
        .find(|r| r.2 == 1)
        .expect("the strokes' checkpoint");
    assert_eq!(child.1.as_deref(), Some(origin.0.as_str()));
    let rows = saved_rows(&target);
    assert_eq!(rows.len(), 2);
    assert!(
        rows.iter().any(|r| r.2 == 1),
        "the second tab's strokes were written"
    );
}

#[test]
fn save_and_close_seals_unsaved_ops() {
    let (mut c, path) = two_saved("save_close_seals");
    let before = saved_rows(&path);
    let root = before.iter().find(|r| r.1.is_none()).unwrap().0.clone();
    let row = c
        .checkpoints_panel()
        .entries
        .iter()
        .position(|entry| entry.id.as_deref() == Some(root.as_str()))
        .expect("the older row is listed");
    c.select_checkpoint_row(row);
    paint_strokes(&mut c, 2);
    let live: Vec<Op> = c.edit_session().unwrap().ops().cloned().collect();

    c.request_close(0);
    assert!(c.pending_close().is_some());
    assert!(c.save_and_close(|_| panic!("an opened tab never asks where")));
    assert!(c.project_tabs().is_empty());

    let after = saved_rows(&path);
    assert_eq!(after.len(), before.len() + 1);
    let added = after
        .iter()
        .find(|r| !before.iter().any(|b| b.0 == r.0))
        .expect("one checkpoint is new");
    assert_eq!(
        added.1.as_deref(),
        Some(root.as_str()),
        "a child of the row painted on"
    );
    assert_eq!(added.2, 2);

    let project = Project::open(&path).unwrap();
    let checkpoint = project.history().get(&added.0).unwrap();
    assert_eq!(checkpoint.ops, live, "the painted strokes are the record");
    assert_eq!(
        checkpoint.zmap_blob,
        project.history().get(&root).unwrap().zmap_blob,
        "the record names its fused ancestor's Z-Map"
    );
}

#[test]
fn a_failed_save_keeps_the_tab_and_its_ops() {
    let mut c = controller_with_frames("failed_save_keeps", 2);
    fuse_and_settle(&mut c);
    paint_strokes(&mut c, 1);
    let rows = c.checkpoints_panel().row_count;

    // A declined picker changes nothing.
    c.request_close(0);
    assert!(c.pending_close().is_some());
    assert!(!c.save_and_close(|_| None));
    assert_eq!(c.project_tabs().len(), 1);
    assert_eq!(live_ops(&c), 1);
    assert_eq!(c.checkpoints_panel().row_count, rows);

    // A failed write keeps the strokes in live or in memory and says so.
    let missing = common::tree("failed_save_keeps_out")
        .join("absent")
        .join("x.ffp");
    c.request_close(0);
    assert!(!c.save_and_close(|_| Some(missing.clone())));
    assert_eq!(c.project_tabs().len(), 1);
    let note = c
        .notifications()
        .last()
        .cloned()
        .expect("the failure is reported");
    let message = focusforge_gui::texts::english(&note.message);
    assert!(
        message.contains(&missing.display().to_string()),
        "{message}"
    );
    let accounted = (live_ops(&c), c.checkpoints_panel().row_count);
    assert!(
        accounted == (1, rows) || accounted == (0, rows + 1),
        "the stroke is in live or in memory: {accounted:?}"
    );
    assert!(!missing.exists());

    // `Save all and quit` over the same failure quits nothing.
    let events = record_events(&mut c);
    c.window_close();
    assert!(!c.close_guard_secondary_pressed(|_| Some(missing.clone())));
    assert_eq!(count_of(&events, ShellEvent::WindowCloseRequested), 0);
    assert!(c.pending_quit_copy().is_none());
    assert_eq!(c.project_tabs().len(), 1);
}

#[test]
fn unsaved_op_guards_share_the_switch_guards_count() {
    let mut c = controller_with_frames("guards_share_count", 2);
    fuse_and_settle(&mut c);
    fuse_and_settle(&mut c);
    paint_strokes(&mut c, 3);

    let row = c
        .checkpoints_panel()
        .entries
        .iter()
        .position(|entry| entry.id.is_some() && !entry.selected)
        .expect("another row");
    c.select_checkpoint_row(row);
    let restore = c.pending_restore_copy().expect("the switch asks");
    let body = english_phrases(&restore.body);
    assert!(body.contains("3 brush strokes"), "{body}");
    c.close_guard_cancelled();

    assert!(!c.start_fuse());
    let fuse = c.pending_fuse_copy().expect("the press asks");
    let body = english_phrases(&fuse.body);
    assert!(body.contains("3 unsaved brush strokes"), "{body}");
    c.close_guard_cancelled();

    c.request_close(0);
    let close = c.pending_close().expect("the close asks");
    let body = english_phrases(&close.body);
    assert!(body.contains("3 unsaved brush strokes"), "{body}");
    assert!(!body.contains("fused"), "{body}");
    c.cancel_close();

    for copy in [&restore, &fuse, &close] {
        for text in [
            english(&copy.title),
            english(&copy.context),
            english_phrases(&copy.body),
        ] {
            let text = text.to_lowercase();
            for word in ["delta", "snapshot", "blob", "stored"] {
                assert!(!text.contains(word), "{word} in {text}");
            }
        }
    }
}

#[test]
fn the_unsaved_mark_follows_unsealed_ops() {
    let (mut c, _path) = two_saved("mark_follows_ops");
    let marks = |c: &AppController| (c.project_tabs()[0].unsaved, active_card(c).unsaved);
    assert_eq!(marks(&c), (false, false));

    common::enter_editor(&mut c);
    let map = c.edit_session().unwrap().info();
    let (w, h) = (map.width() as f32, map.height() as f32);
    let left = PaneRect {
        x: 0.0,
        y: 0.0,
        width: w,
        height: h,
        scale_factor: 1.0,
    };
    let right = PaneRect {
        x: w + 8.0,
        y: 0.0,
        width: w,
        height: h,
        scale_factor: 1.0,
    };
    c.set_pane_geometry(left, right);
    let events = record_events(&mut c);
    let stroke = |c: &mut AppController, dx: f32| {
        let (x, y) = (right.x + w / 2.0 + dx, h / 2.0);
        c.pointer(PointerKind::Down, Button::Left, x, y, Modifiers::NONE);
        c.pointer(PointerKind::Up, Button::Left, x, y, Modifiers::NONE);
    };

    stroke(&mut c, 0.0);
    assert_eq!(live_ops(&c), 1);
    assert_eq!(marks(&c), (true, true));
    assert_eq!(count_of(&events, ShellEvent::ProjectsChanged), 1);

    stroke(&mut c, 20.0);
    assert_eq!(live_ops(&c), 2);
    assert_eq!(
        count_of(&events, ShellEvent::ProjectsChanged),
        1,
        "a second stroke changes no mark"
    );

    c.undo();
    assert_eq!(marks(&c), (true, true));
    assert_eq!(count_of(&events, ShellEvent::ProjectsChanged), 1);
    c.undo();
    assert_eq!(marks(&c), (false, false));
    assert_eq!(count_of(&events, ShellEvent::ProjectsChanged), 2);

    delete_listed(&mut c, |entry| !entry.selected);
    assert_eq!(marks(&c), (true, true), "a queued delete lights the mark");
}

#[test]
fn the_card_counts_the_listed_checkpoints() {
    let (mut c, _path) = two_saved("card_counts_rows");
    fuse_and_settle(&mut c);
    fuse_and_settle(&mut c);
    let agrees = |c: &AppController, rows: usize| {
        assert_eq!(c.checkpoints_panel().row_count, rows);
        let phrase = if rows == 1 {
            "1 checkpoint".to_string()
        } else {
            format!("{rows} checkpoints")
        };
        let last = active_card(c).meta_text.last().map(english);
        assert_eq!(last, Some(phrase));
    };
    agrees(&c, 4);

    delete_listed(&mut c, |entry| !entry.selected && !is_held(entry));
    agrees(&c, 3);
    delete_listed(&mut c, |entry| !entry.selected && is_held(entry));
    agrees(&c, 2);
    assert!(c.save_active_project(|_| panic!("a saved tab never asks where")));
    agrees(&c, 2);
}

// ---------------------------------------------------------------------
// `job::resolve_backend`'s own wording, and `AppController::fusion_backend`
// reporting the same line from every entry point that reaches `job::spawn`.
// No GPU needed: every tab here selects `dummy-stack`, which `backend_for`
// refuses before ever probing an adapter.
// ---------------------------------------------------------------------

#[test]
fn fusion_backend_off_reports_gpu_disabled() {
    let (backend, line) = job::resolve_backend("depth-map", false, None);
    assert!(backend.is_none());
    assert_eq!(line, "fusion backend: cpu — GPU processing is off");
}

#[test]
fn fusion_backend_on_depth_map_is_not_reported_as_cpu_only() {
    let (backend, line) = job::resolve_backend("depth-map", true, None);
    assert!(line.starts_with("fusion backend: "), "{line}");
    assert!(!line.contains("has no GPU implementation"), "{line}");
    assert_eq!(
        backend.is_some(),
        line.starts_with("fusion backend: gpu"),
        "{line}"
    );
}

#[test]
fn fusion_backend_on_dummy_stack_reports_no_gpu_implementation() {
    let (backend, line) = job::resolve_backend("dummy-stack", true, None);
    assert!(backend.is_none());
    assert_eq!(
        line,
        "fusion backend: cpu — dummy-stack has no GPU implementation"
    );
}

#[test]
fn backend_line_states_device_choice() {
    use focusforge_core::pipeline::StageObserver;

    let observer = job::GuiObserver::new();
    let host = "measured CPU 25.00 Mpx/s, GPU 10.00 Mpx/s; using the CPU path";
    observer.device_choice(false, host);
    assert_eq!(
        observer.backend_line().as_deref(),
        Some(format!("fusion backend: cpu — {host}").as_str())
    );
    let device = "measured CPU 10.00 Mpx/s, GPU 25.00 Mpx/s; using the GPU path";
    observer.device_choice(true, device);
    assert_eq!(
        observer.backend_line().as_deref(),
        Some(format!("fusion backend: gpu — {device}").as_str())
    );
    let (_, off) = job::resolve_backend("laplacian", false, None);
    assert_eq!(off, "fusion backend: cpu — GPU processing is off");
}

/// Polls `AppController::fusion_backend()` until the worker thread it was
/// just handed has resolved and stored its own line.
fn wait_for_backend_line(controller: &AppController, timeout: Duration) -> String {
    let start = Instant::now();
    loop {
        if let Some(line) = controller.fusion_backend() {
            return line;
        }
        assert!(
            start.elapsed() < timeout,
            "no fusion backend line was reported within {timeout:?}"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

const NO_DEVICE_PATH_LINE: &str = "fusion backend: cpu — dummy-stack has no GPU implementation";

#[test]
fn fusion_backend_reports_on_a_paused_direct_start() {
    let mut controller = controller_with_frames("fusion_backend_direct", 2);
    controller.set_gpu_fusion(true);
    controller.set_fuse_algorithm("dummy-stack");
    start_and_hold_at_pause(&mut controller, Duration::from_secs(120));
    assert_eq!(
        wait_for_backend_line(&controller, Duration::from_secs(30)),
        NO_DEVICE_PATH_LINE
    );
}

#[test]
fn fusion_backend_reports_on_queue_promotion() {
    let mut controller = controller_with_two_tabs("fusion_backend_queue");
    controller.set_gpu_fusion(true);
    controller.set_fuse_algorithm("dummy-stack");
    start_and_hold_at_pause(&mut controller, Duration::from_secs(120));

    controller.select_project(1);
    controller.set_fuse_algorithm("dummy-stack");
    assert!(
        controller.start_fuse(),
        "a press on the second tab while the first runs must enqueue it"
    );

    controller.select_project(0);
    controller.pause_or_resume();
    common::wait_for_settle(&mut controller, Duration::from_secs(120));

    // The queue promotion inside `settle_job` has just spawned tab 1's own
    // worker; its `resolve_backend` line lands moments later.
    assert_eq!(
        wait_for_backend_line(&controller, Duration::from_secs(30)),
        NO_DEVICE_PATH_LINE
    );
    common::wait_for_settle(&mut controller, Duration::from_secs(120));
}

#[test]
fn fusion_backend_reports_on_retry() {
    let mut controller = controller_with_an_unreadable_frame("fusion_backend_retry");
    controller.set_gpu_fusion(true);
    controller.set_fuse_algorithm("dummy-stack");
    assert!(controller.start_fuse());
    common::wait_for_settle(&mut controller, Duration::from_secs(60));

    assert!(controller.retry_fuse(), "a failed run must be retryable");
    assert_eq!(
        wait_for_backend_line(&controller, Duration::from_secs(30)),
        NO_DEVICE_PATH_LINE
    );
    common::wait_for_settle(&mut controller, Duration::from_secs(60));
}

#[test]
fn fusion_backend_reports_on_run_gallery_action() {
    let mut controller = controller_with_an_unreadable_frame("fusion_backend_gallery_action");
    controller.set_gpu_fusion(true);
    controller.set_fuse_algorithm("dummy-stack");
    assert!(controller.start_fuse());
    common::wait_for_settle(&mut controller, Duration::from_secs(60));

    assert!(
        controller.run_gallery_action(0),
        "a `Run again` press on a failed card's own kept request must start a run"
    );
    assert_eq!(
        wait_for_backend_line(&controller, Duration::from_secs(30)),
        NO_DEVICE_PATH_LINE
    );
    common::wait_for_settle(&mut controller, Duration::from_secs(60));
}

// ---------------------------------------------------------------------
// The Performance settings reach the run: the request the controller
// builds, the `FuseRequest` made from it and the host budget that results.
// ---------------------------------------------------------------------

#[test]
fn performance_reaches_job_request() {
    let mut controller = controller_with_frames("performance_request", 2);
    let request = controller.job_request_for(0).expect("tab 0 is open");
    assert!(!request.gpu, "a headless controller never probes");
    assert_eq!((request.max_host_memory, request.max_vram), (None, None));

    for gpu in [true, false] {
        controller.set_gpu_fusion(gpu);
        controller.set_host_memory_cap("3GiB");
        controller.set_vram_cap("512MiB");
        let request = controller.job_request_for(0).expect("tab 0 is open");
        assert_eq!(request.gpu, gpu);
        assert_eq!(request.max_host_memory, Some(3 << 30));
        assert_eq!(request.max_vram, Some(512 << 20));
        let algorithms = job::resolve_request(&request).unwrap();
        if !gpu {
            let observer = job::GuiObserver::new();
            assert!(job::resolve_align_backend(&request, &algorithms, &observer).is_none());
        }
        let fuse = job::fuse_request(request, &algorithms, None, None);
        assert_eq!(fuse.max_host_memory, Some(3 << 30));
    }

    controller.set_host_memory_cap("");
    controller.set_vram_cap("");
    let request = controller.job_request_for(0).expect("tab 0 is open");
    assert_eq!((request.max_host_memory, request.max_vram), (None, None));
    let algorithms = job::resolve_request(&request).unwrap();
    assert_eq!(
        job::fuse_request(request, &algorithms, None, None).max_host_memory,
        None
    );

    let (backend, line) = job::resolve_backend("laplacian", false, Some(1));
    assert!(backend.is_none());
    assert_eq!(line, "fusion backend: cpu — GPU processing is off");
}

#[test]
fn performance_host_cap_only_lowers() {
    struct Noop;
    impl StageObserver for Noop {}

    let derived = job::host_budget().bytes();
    let provenance = |name: &str, cap: Option<u64>| {
        let mut controller = controller_with_frames(name, 3);
        controller.set_gpu_fusion(false);
        if let Some(cap) = cap {
            controller.set_host_memory_cap(&cap.to_string());
        }
        let request = controller.job_request_for(0).expect("tab 0 is open");
        let algorithms = job::resolve_request(&request).unwrap();
        let request = job::fuse_request(request, &algorithms, None, None);
        let outcome = pipeline::run(
            &request,
            &Noop,
            focusforge_core::job::JobControl::new(),
            None,
        )
        .expect("the run completes");
        let FuseOutcome::Completed(report) = outcome else {
            panic!("expected a completed run");
        };
        report.budget_provenance
    };

    let uncapped = provenance("performance_cap_none", None);
    assert_ne!(uncapped, Provenance::Explicit);
    assert_eq!(
        provenance("performance_cap_half", Some(derived / 2)),
        Provenance::Explicit,
        "a cap below the derived budget lowers it"
    );
    assert_eq!(
        provenance("performance_cap_max", Some(u64::MAX)),
        uncapped,
        "a cap above the derived budget changes nothing"
    );
}

#[test]
fn performance_backend_line_survives_the_run() {
    let mut controller = controller_with_frames("performance_backend_line", 2);
    controller.set_gpu_fusion(true);
    controller.set_fuse_algorithm("dummy-stack");
    assert_eq!(controller.performance_view().backend, Text::plain(""));
    assert!(controller.start_fuse());
    wait_for_backend_line(&controller, Duration::from_secs(30));
    common::wait_for_settle(&mut controller, Duration::from_secs(120));
    assert_eq!(controller.fusion_backend(), None, "the observer is gone");
    assert_eq!(
        controller.performance_view().backend,
        Text::new(TextKey::BackendCpuAlgorithm).method("dummy-stack", "Dummy Stack (test-only)")
    );
}

#[test]
fn the_performance_tab_is_refreshed_when_a_run_settles() {
    use slint::ComponentHandle;
    use std::sync::{Arc, Mutex};

    common::init_window_backend();
    let app = focusforge_gui::AppWindow::new().unwrap();
    app.window().set_size(slint::PhysicalSize::new(1440, 900));
    let mut controller = controller_with_frames("performance_settle_push", 2);
    controller.set_gpu_fusion(true);
    controller.set_fuse_algorithm("dummy-stack");
    let controller = Arc::new(Mutex::new(controller));
    let _installed = focusforge_gui::bridge::install(
        &app,
        controller.clone(),
        common::empty_canvas(),
        std::rc::Rc::new(std::cell::RefCell::new(None)),
    );
    app.global::<Shell>().set_project_loaded(true);
    app.global::<Shell>().set_settings_open(true);
    app.global::<Shell>()
        .set_settings_section("performance".into());
    focusforge_gui::bridge::push_performance_view(&app, &controller);
    assert_eq!(app.global::<Shell>().get_performance().backend, "");

    app.global::<Shell>().invoke_fuse_requested();
    common::settle_via_job_timer(&controller, Duration::from_secs(120));

    assert_eq!(
        app.global::<Shell>().get_performance().backend,
        "Processor (Dummy Stack (test-only) runs on it only)",
        "the backend row must not stay stale after the run"
    );
}

/// The Storage tab refuses the clear while a run is live and offers it again
/// when the run settles, without the modal being reopened.
#[test]
fn the_storage_tab_is_refreshed_when_a_run_settles() {
    use slint::ComponentHandle;
    use std::sync::{Arc, Mutex};

    common::init_window_backend();
    let app = focusforge_gui::AppWindow::new().unwrap();
    app.window().set_size(slint::PhysicalSize::new(1440, 900));
    let controller = Arc::new(Mutex::new(controller_with_frames("storage_settle_push", 2)));
    let _installed = focusforge_gui::bridge::install(
        &app,
        controller.clone(),
        common::empty_canvas(),
        std::rc::Rc::new(std::cell::RefCell::new(None)),
    );
    app.global::<Shell>().set_project_loaded(true);
    app.global::<Shell>().set_settings_open(true);
    app.global::<Shell>().set_settings_section("storage".into());

    app.global::<Shell>().invoke_fuse_requested();
    focusforge_gui::bridge::push_storage_view(&app, &controller);
    assert!(
        !app.global::<Shell>().get_storage().clear_enabled,
        "a live run refuses the clear"
    );
    assert_eq!(
        app.global::<Shell>().get_storage().status.as_str(),
        "Not while fusing."
    );

    common::settle_via_job_timer(&controller, Duration::from_secs(120));

    assert!(
        app.global::<Shell>().get_storage().clear_enabled,
        "the button must not stay disabled after the run"
    );
    assert_eq!(app.global::<Shell>().get_storage().status.as_str(), "");
}

// ---------------------------------------------------------------------
// The run's alignment account: the notice text, the logged line, the
// reuse of a cached alignment and the backend a small GPU-on stack reports.
// ---------------------------------------------------------------------

#[test]
fn the_alignment_line_names_source_backend_counts_and_rerun() {
    let mut summary = job::AlignSummary {
        source: "computed".to_string(),
        backend: "cpu".to_string(),
        converged: 55,
        hit_cap: 1,
        stalled: 1,
        unaligned: 4,
        rerun: None,
    };
    assert_eq!(
        summary.line(),
        "alignment computed on cpu: 55 converged, 1 hit cap, 1 stalled, 4 unaligned"
    );
    summary.rerun = Some("the device was lost".to_string());
    assert_eq!(
        summary.line(),
        "alignment computed on cpu: 55 converged, 1 hit cap, 1 stalled, 4 unaligned, \
         reran on the cpu: the device was lost"
    );
}

#[test]
fn the_observer_keeps_the_cpu_rerun_reason_of_the_align_stage() {
    let observer = job::GuiObserver::new();
    observer.notice("warning: a cache write failed");
    assert_eq!(observer.rerun_reason(), None);
    observer.notice(&format!(
        "the device was lost{}",
        pipeline::ALIGN_RERUN_NOTICE
    ));
    assert_eq!(
        observer.rerun_reason().as_deref(),
        Some("the device was lost")
    );
}

#[test]
fn a_fusion_only_change_reuses_the_alignment() {
    let mut controller = controller_with_frames("fusion_only_reuse", 3);
    let align_source = |controller: &mut AppController| {
        assert!(controller.start_fuse());
        common::wait_for_settle(controller, Duration::from_secs(120));
        let view = controller.job_view();
        assert_eq!(
            english(&view.step_text),
            "",
            "nothing about the cache stays on the bar"
        );
        assert!(
            english(&view.stage_word).starts_with("fused "),
            "a settled run reads fused HH:MM: {:?}",
            view.stage_word
        );
        controller
            .last_alignment()
            .expect("a completed run")
            .source
            .clone()
    };
    assert_eq!(align_source(&mut controller), "computed");

    controller.set_param_value("fuse", "score-radius", ParamValue::Int(3));
    assert_eq!(
        align_source(&mut controller),
        "cached",
        "a fusion parameter is not part of the alignment identity"
    );

    controller.set_param_value("align", "max-shift", ParamValue::Int(8));
    assert_eq!(
        align_source(&mut controller),
        "computed",
        "an alignment parameter is"
    );
}

#[test]
fn a_small_stack_with_gpu_on_aligns_on_the_cpu() {
    let mut controller = common::controller_with_frames("small_stack_gpu_on", 3);
    controller.set_align_algorithm("pyramidal-ecc");
    controller.set_gpu_fusion(true);
    assert!(controller.start_fuse());
    common::wait_for_settle(&mut controller, Duration::from_secs(60));
    assert!(controller.job_failure_message().is_none());
    let summary = controller.last_alignment().expect("a completed run");
    assert_eq!(
        summary.backend, "cpu",
        "no level is large enough to offload"
    );
    assert_eq!(summary.rerun, None);
}

// A Laplacian run with GPU fusion on matches the same frames' CPU run: every
// Z-Map index the two runs disagree on is a proven near-tie, a pixel where
// perturbing the frames' warped samples by ±1 LSB flips the level-0 winner,
// and the composite stays within ±1 LSB except where such a flip, at level 0
// or at a coarser pyramid level, is proven.

#[cfg(feature = "gpu-tests")]
mod gpu_fusion {
    use super::*;
    use focusforge_core::algorithm::TileReader;
    use focusforge_core::align::{
        AlignDriverOptions, FailurePolicy, WarpingReader, align_stack_with, auto_crop,
    };
    use focusforge_core::fuse::laplacian::{EligibleMasks, score_plane, score_radius};
    use focusforge_core::fuse::pyramid;
    use focusforge_core::io::{FrameReader, TiffStack};
    use std::collections::HashMap;

    const LSB_TOLERANCE: i32 = 1;

    #[derive(Clone)]
    struct Run {
        composite: Vec<u16>,
        zmap: Vec<u16>,
        held: job::HeldCheckpoint,
    }

    /// Fuses `frame_count` mantis-512 frames on `laplacian` through a fresh
    /// controller (`dummy-align`, deterministic), GPU or host, with frame
    /// `excluded` switched off first. Returns the run's composite samples,
    /// Z-Map indices and held checkpoint.
    fn run_laplacian(name: &str, frame_count: usize, excluded: Option<usize>, gpu: bool) -> Run {
        let mut controller = common::controller_with_frames_from("mantis-512", name, frame_count);
        controller.set_align_algorithm("dummy-align");
        if let Some(index) = excluded {
            controller.toggle_frame_excluded(index);
            assert!(controller.images_panel().rows[index].excluded);
        }
        controller.set_fuse_algorithm("laplacian");
        controller.set_gpu_fusion(gpu);
        assert!(controller.start_fuse());
        if gpu {
            let line = wait_for_backend_line(&controller, Duration::from_secs(120));
            assert!(
                line.starts_with("fusion backend: gpu — "),
                "a GPU fusion run must actually resolve the GPU path: {line}"
            );
        }
        let planes = common::wait_for_settle(&mut controller, Duration::from_secs(300));
        let (composite_path, zmap_path) = planes.unwrap_or_else(|| {
            panic!(
                "a completed Laplacian run must hand back its planes, got {:?}",
                controller.job_view().state
            )
        });
        let held = controller
            .held_checkpoints()
            .last()
            .cloned()
            .expect("a completed run is held until saved");
        assert_eq!(
            held.sources.len(),
            frame_count - usize::from(excluded.is_some()),
            "the run must fuse exactly the included frames"
        );

        let stack = TiffStack::open_files(&[composite_path]).unwrap();
        let (width, height) = stack.dimensions();
        assert_eq!((width, height), (held.width, held.height));
        let composite = stack
            .read_tile(0, Rect::new(0, 0, width, height))
            .unwrap()
            .samples;

        let reader = focusforge_core::zmap::ZMapReader::open(&zmap_path).unwrap();
        let tile = Rect::new(0, 0, width, height);
        let mut zmap = vec![0u16; reader.info().tile_len(tile)];
        reader.read_tile_into(tile, &mut zmap).unwrap();

        Run {
            composite,
            zmap,
            held,
        }
    }

    /// A run's frames re-aligned, warped and scored exactly as its fusion
    /// scored them: every frame's warped samples and windowed score at every
    /// pyramid level over the whole canvas, and the crop that maps a Z-Map
    /// pixel onto it.
    struct NearTieProof {
        samples: Vec<Vec<u16>>,
        /// `scores[level][frame]`, one value per pixel of that level, `-inf`
        /// where the frame is ineligible.
        scores: Vec<Vec<Vec<f32>>>,
        width: u32,
        height: u32,
        spp: u32,
        levels: u32,
        crop: Rect,
    }

    impl NearTieProof {
        fn for_run(held: &job::HeldCheckpoint) -> NearTieProof {
            let stack = TiffStack::open_files(&held.sources).unwrap();
            let ctx = stack.stack_context();
            let (width, height, spp) = (ctx.width, ctx.height, ctx.samples_per_pixel);
            let align = held.align.as_ref().expect("the run records its alignment");
            let aligner = registry::find_align(&align.algorithm).unwrap();
            let alignment = align_stack_with(
                aligner,
                ctx,
                &stack,
                &align.params,
                FailurePolicy::IdentityFallback,
                &AlignDriverOptions::default(),
            )
            .unwrap()
            .alignment;
            assert_eq!(alignment.reference, align.reference);
            let crop = auto_crop(&alignment, (width, height))
                .unwrap()
                .expect("the run was cropped, so its alignment leaves an interior");
            assert_eq!((crop.width, crop.height), (held.width, held.height));
            let levels =
                held.params
                    .get("levels")
                    .and_then(ParamValue::as_i64)
                    .expect("a Laplacian run records its resolved depth") as u32;
            let transforms = alignment.frames.iter().map(|f| f.transform).collect();
            let reader = WarpingReader::new(&stack, (width, height), spp, transforms);

            let mut proof = NearTieProof {
                samples: Vec::new(),
                scores: vec![Vec::new(); levels as usize],
                width,
                height,
                spp,
                levels,
                crop,
            };
            for frame in 0..held.sources.len() {
                let mut samples = vec![0u16; (width * height * spp) as usize];
                let covered = reader
                    .read(
                        ReadReq::plain(frame, Rect::new(0, 0, width, height)).covered(),
                        (&mut samples[..]).into(),
                    )
                    .unwrap();
                let masks =
                    covered.map(|covered| EligibleMasks::new(&covered, width, height, levels));
                let pyramid = pyramid::build(&samples, width, height, spp, levels).unwrap();
                for level in 0..levels {
                    let mut scores =
                        score_plane(&pyramid.levels()[level as usize], proof.radius(level));
                    // A frame never wins where it is ineligible, as in the fusion.
                    if let Some(masks) = &masks {
                        for (score, &ok) in scores.iter_mut().zip(&masks.levels[level as usize]) {
                            if !ok {
                                *score = f32::NEG_INFINITY;
                            }
                        }
                    }
                    proof.scores[level as usize].push(scores);
                }
                proof.samples.push(samples);
            }
            proof
        }

        fn radius(&self, level: u32) -> u32 {
            score_radius(self.levels, level)
        }

        /// The canvas pixel under Z-Map pixel `p`.
        fn canvas_pixel(&self, p: usize) -> usize {
            let x = self.crop.x as usize + p % self.crop.width as usize;
            let y = self.crop.y as usize + p / self.crop.width as usize;
            y * self.width as usize + x
        }

        /// The pixel of pyramid level `level` that canvas pixel `q` lies in.
        fn level_pixel(&self, q: usize, level: u32) -> usize {
            let x = (q % self.width as usize) >> level;
            let y = (q / self.width as usize) >> level;
            y * self.width.div_ceil(1 << level) as usize + x
        }

        /// The canvas pixel at the origin of level `level`'s pixel `m`.
        fn canvas_origin(&self, m: usize, level: u32) -> usize {
            let level_width = self.width.div_ceil(1 << level) as usize;
            ((m / level_width) << level) * self.width as usize + ((m % level_width) << level)
        }

        /// Every pixel of pyramid level `level` whose collapse footprint
        /// reaches canvas pixel `q`: `expand` spreads level pixel `m` over the
        /// canvas pixels within `2(2^level - 1)` of `2^level · m` per axis.
        fn reaching_pixels(&self, q: usize, level: u32) -> Vec<usize> {
            let step = 1i64 << level;
            let reach = 2 * (step - 1);
            let level_width = i64::from(self.width.div_ceil(1 << level));
            let level_height = i64::from(self.height.div_ceil(1 << level));
            let span = |c: i64, len: i64| {
                let lo = -(reach - c).div_euclid(step);
                let hi = (c + reach).div_euclid(step);
                lo.max(0)..=hi.min(len - 1)
            };
            let xs = span((q % self.width as usize) as i64, level_width);
            span((q / self.width as usize) as i64, level_height)
                .flat_map(|my| xs.clone().map(move |mx| (my * level_width + mx) as usize))
                .collect()
        }

        /// Level `level`'s best two frames at level pixel `m`, lowest frame
        /// first on a tie, and the winner's margin over the runner-up.
        fn top_two(&self, level: u32, m: usize) -> (usize, usize, f32) {
            let scores = &self.scores[level as usize];
            let mut frames: Vec<usize> = (0..scores.len()).collect();
            frames.sort_by(|&a, &b| scores[b][m].total_cmp(&scores[a][m]));
            let (winner, runner_up) = (frames[0], frames[1]);
            (winner, runner_up, scores[winner][m] - scores[runner_up][m])
        }

        /// Laplacian levels `0..=level` of `base` with every
        /// `(pixel, delta)` in `deltas` applied to all channels, clamped to
        /// `u16`. Level `k` depends only on the Gaussians up to `k + 1`.
        fn laplacian(&self, base: &[u16], deltas: &[(usize, i32)], level: u32) -> pyramid::Pyramid {
            let mut samples = base.to_vec();
            for &(pixel, delta) in deltas {
                for c in 0..self.spp as usize {
                    let i = pixel * self.spp as usize + c;
                    samples[i] = (i32::from(samples[i]) + delta).clamp(0, 65535) as u16;
                }
            }
            pyramid::build(&samples, self.width, self.height, self.spp, level + 1).unwrap()
        }

        /// Frame `base`'s level-`level` score at level pixel `m` with
        /// `deltas` applied, through the real `score_plane`.
        fn perturbed_score(
            &self,
            base: &[u16],
            deltas: &[(usize, i32)],
            level: u32,
            m: usize,
        ) -> f32 {
            let pyramid = self.laplacian(base, deltas, level);
            score_plane(&pyramid.levels()[level as usize], self.radius(level))[m]
        }

        /// The winner at level pixel `m` of level `level`, lowest frame
        /// winning a tie as the Laplacian selection does, with frame
        /// `replaced`'s score there read as `replaced_score` unless it is
        /// ineligible there.
        fn winner_with(&self, level: u32, m: usize, replaced: usize, replaced_score: f32) -> usize {
            let scores = &self.scores[level as usize];
            let score = |f: usize| {
                if f == replaced && scores[f][m] != f32::NEG_INFINITY {
                    replaced_score
                } else {
                    scores[f][m]
                }
            };
            (1..scores.len()).fold(0, |best, f| if score(f) > score(best) { f } else { best })
        }

        /// Z-Map pixels where `other` disagrees with `cpu` and no ±1 LSB
        /// perturbation of the frames' warped samples reaches `other`'s
        /// pick from the CPU winner at level 0, plus the total disagreement
        /// count.
        fn unproven_disagreements(&self, other: &[u16], cpu: &[u16]) -> (usize, Vec<usize>) {
            let differing: Vec<usize> = (0..cpu.len()).filter(|&p| other[p] != cpu[p]).collect();
            let unproven = differing
                .iter()
                .copied()
                .filter(|&p| {
                    let q = self.canvas_pixel(p);
                    !self.reachable_near_tie(0, q, cpu[p] as usize, other[p] as usize)
                })
                .collect();
            (differing.len(), unproven)
        }

        /// A level `1..levels` with a pixel whose collapse footprint reaches
        /// canvas pixel `q` and where a ±1 LSB perturbation moves the
        /// selection off its winner toward its runner-up, narrowest margins
        /// tried first. No run records coarser winners, so each level's top
        /// two scores stand in for them. `proven` caches each
        /// `(level, pixel)` verdict across calls.
        fn coarser_near_tie(
            &self,
            q: usize,
            proven: &mut HashMap<(u32, usize), bool>,
        ) -> Option<u32> {
            let mut candidates: Vec<(u32, usize)> = (1..self.levels)
                .flat_map(|level| {
                    self.reaching_pixels(q, level)
                        .into_iter()
                        .map(move |m| (level, m))
                })
                .collect();
            candidates.sort_by(|&(ka, a), &(kb, b)| {
                self.top_two(ka, a).2.total_cmp(&self.top_two(kb, b).2)
            });
            candidates.into_iter().find_map(|(level, m)| {
                let found = *proven.entry((level, m)).or_insert_with(|| {
                    let (winner, runner_up, margin) = self.top_two(level, m);
                    let origin = self.canvas_origin(m, level);
                    let found = self.reachable_near_tie(level, origin, winner, runner_up);
                    let level_width = self.width.div_ceil(1 << level) as usize;
                    println!(
                        "level {level} pixel ({}, {}): winner {winner} runner-up {runner_up} \
                         margin {margin} reachable near-tie {found}",
                        m % level_width,
                        m / level_width
                    );
                    found
                });
                found.then_some(level)
            })
        }

        /// Whether a ±1 LSB perturbation of the warped samples moves the
        /// level-`level` winner over canvas pixel `q` off `winner`: first
        /// each frame's own sample at `q` alone, then every sample in the
        /// level-0 score window around `q` at once, `winner` pushed to its
        /// lowest score and `challenger` to its highest.
        fn reachable_near_tie(
            &self,
            level: u32,
            q: usize,
            winner: usize,
            challenger: usize,
        ) -> bool {
            let m = self.level_pixel(q, level);
            for (frame, base) in self.samples.iter().enumerate() {
                for delta in [1, -1] {
                    let perturbed = self.perturbed_score(base, &[(q, delta)], level, m);
                    if self.winner_with(level, m, frame, perturbed) != winner {
                        return true;
                    }
                }
            }
            self.window_extreme(level, winner, q, false)
                < self.window_extreme(level, challenger, q, true)
        }

        /// Frame `frame`'s level-`level` score over canvas pixel `q` with
        /// every sample of the level-0 score window around `q` moved 1 LSB
        /// in whichever direction, tried alone, pushes the score up
        /// (`raise`) or down.
        fn window_extreme(&self, level: u32, frame: usize, q: usize, raise: bool) -> f32 {
            let base = &self.samples[frame];
            let m = self.level_pixel(q, level);
            let baseline = self.scores[level as usize][frame][m];
            if baseline == f32::NEG_INFINITY {
                // No perturbation makes an ineligible frame take part.
                return baseline;
            }
            let r = i64::from(self.radius(0));
            let (qx, qy) = (
                (q % self.width as usize) as i64,
                (q / self.width as usize) as i64,
            );
            let mut taps: Vec<usize> = (-r..=r)
                .flat_map(|dy| (-r..=r).map(move |dx| (dx, dy)))
                .map(|(dx, dy)| {
                    let x = (qx + dx).clamp(0, i64::from(self.width) - 1) as usize;
                    let y = (qy + dy).clamp(0, i64::from(self.height) - 1) as usize;
                    y * self.width as usize + x
                })
                .collect();
            taps.sort_unstable();
            taps.dedup();
            let probe = |tap: usize| {
                let plus = self.score_at(&self.laplacian(base, &[(tap, 1)], level), level, m);
                let minus = self.score_at(&self.laplacian(base, &[(tap, -1)], level), level, m);
                let plus_wins = if raise { plus >= minus } else { plus <= minus };
                let (delta, score) = if plus_wins { (1, plus) } else { (-1, minus) };
                let helps = if raise {
                    score > baseline
                } else {
                    score < baseline
                };
                helps.then_some((tap, delta))
            };
            // Each probe rebuilds a whole-canvas pyramid; spread them over
            // the cores.
            let workers = std::thread::available_parallelism().map_or(1, usize::from);
            let deltas: Vec<(usize, i32)> = std::thread::scope(|s| {
                let probe = &probe;
                let handles: Vec<_> = taps
                    .chunks(taps.len().div_ceil(workers))
                    .map(|chunk| {
                        s.spawn(move || chunk.iter().filter_map(|&t| probe(t)).collect::<Vec<_>>())
                    })
                    .collect();
                handles
                    .into_iter()
                    .flat_map(|h| h.join().expect("a tap probe does not panic"))
                    .collect()
            });
            self.perturbed_score(base, &deltas, level, m)
        }

        /// `score_plane`'s window sum at level pixel `m` alone, for ranking
        /// single-tap probes; only the summation order differs from
        /// `score_plane`.
        fn score_at(&self, pyramid: &pyramid::Pyramid, level: u32, m: usize) -> f32 {
            let plane = &pyramid.levels()[level as usize];
            let (width, height) = (plane.width() as usize, plane.height() as usize);
            let data = plane.data();
            let spp = self.spp as usize;
            let r = i64::from(self.radius(level));
            let (mx, my) = ((m % width) as i64, (m / width) as i64);
            let mut acc = 0.0f32;
            for dy in -r..=r {
                let y = (my + dy).clamp(0, height as i64 - 1) as usize;
                for dx in -r..=r {
                    let x = (mx + dx).clamp(0, width as i64 - 1) as usize;
                    let i = (y * width + x) * spp;
                    for v in &data[i..i + spp] {
                        acc += v.abs();
                    }
                }
            }
            acc
        }

        /// Every composite sample of `other` more than `LSB_TOLERANCE` off
        /// `cpu`'s, as `((x, y), delta)`, at a pixel no proven near-tie
        /// explains. A pixel whose Z-Map indices differ counts as proven:
        /// callers first require [`Self::unproven_disagreements`] to be
        /// empty. Where the indices agree, some level `1..levels` must prove
        /// a near-tie at a pixel whose collapse footprint reaches it.
        fn unexplained_composite(&self, other: &Run, cpu: &Run) -> Vec<((usize, usize), i32)> {
            let spp = cpu.composite.len() / cpu.zmap.len();
            let width = cpu.held.width as usize;
            let mut explained = vec![0usize; self.levels as usize];
            let mut proven = HashMap::new();
            let mut over_bound = Vec::new();
            for p in 0..cpu.zmap.len() {
                let deltas: Vec<i32> = (p * spp..(p + 1) * spp)
                    .map(|i| (i32::from(other.composite[i]) - i32::from(cpu.composite[i])).abs())
                    .collect();
                if deltas.iter().all(|&d| d <= LSB_TOLERANCE) {
                    continue;
                }
                let level = if other.zmap[p] != cpu.zmap[p] {
                    Some(0)
                } else {
                    self.coarser_near_tie(self.canvas_pixel(p), &mut proven)
                };
                match level {
                    Some(level) => explained[level as usize] += 1,
                    None => over_bound.extend(
                        deltas
                            .into_iter()
                            .filter(|&d| d > LSB_TOLERANCE)
                            .map(|d| ((p % width, p / width), d)),
                    ),
                }
            }
            println!("pixels over {LSB_TOLERANCE} LSB explained per level: {explained:?}");
            over_bound
        }
    }

    /// Fails unless the reconstructed scores pick exactly the CPU run's
    /// Z-Map, so the near-tie proof reads the scores that run selected on.
    fn assert_scores_reproduce(cpu_zmap: &[u16], proof: &NearTieProof) {
        let mismatched = (0..cpu_zmap.len())
            .filter(|&p| {
                let q = proof.canvas_pixel(p);
                proof.winner_with(0, q, 0, proof.scores[0][0][q]) != cpu_zmap[p] as usize
            })
            .count();
        assert_eq!(
            mismatched, 0,
            "the reconstructed level-0 scores must select the CPU run's own Z-Map"
        );
    }

    #[test]
    fn zmap_parity_rejects_a_disagreement_no_near_tie_explains() {
        let cpu = run_laplacian("zmap_parity_rejects", 2, None, false);
        let proof = NearTieProof::for_run(&cpu.held);
        assert_scores_reproduce(&cpu.zmap, &proof);

        // The pixel whose winner leads the other frame by the widest margin,
        // relabelled to that other frame with the composite left untouched.
        let (p, loser) = (0..cpu.zmap.len())
            .map(|p| {
                let q = proof.canvas_pixel(p);
                let winner = cpu.zmap[p] as usize;
                let loser = 1 - winner;
                (
                    p,
                    loser,
                    proof.scores[0][winner][q] - proof.scores[0][loser][q],
                )
            })
            .max_by(|a, b| a.2.total_cmp(&b.2))
            .map(|(p, loser, _)| (p, loser))
            .unwrap();
        let mut relabelled = cpu.zmap.clone();
        relabelled[p] = loser as u16;

        let (differing, unproven) = proof.unproven_disagreements(&relabelled, &cpu.zmap);
        assert_eq!(differing, 1);
        assert_eq!(unproven, [p], "a wide-margin relabel is no near-tie");
    }

    #[test]
    fn composite_parity_rejects_a_delta_no_coarser_near_tie_explains() {
        let cpu = run_laplacian("composite_parity_rejects", 2, None, false);
        let proof = NearTieProof::for_run(&cpu.held);
        assert_scores_reproduce(&cpu.zmap, &proof);

        // The pixel whose narrowest winner-over-loser margin across the
        // coarser pixels reaching it is the widest, its composite moved by
        // 10 LSB with the Z-Map left untouched.
        let margin = |p: usize| {
            let q = proof.canvas_pixel(p);
            (1..proof.levels)
                .flat_map(|level| {
                    let scores = &proof.scores[level as usize];
                    proof
                        .reaching_pixels(q, level)
                        .into_iter()
                        .map(move |m| (scores[0][m] - scores[1][m]).abs())
                })
                .fold(f32::INFINITY, f32::min)
        };
        let p = (0..cpu.zmap.len())
            .map(|p| (p, margin(p)))
            .max_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(p, _)| p)
            .unwrap();
        let spp = cpu.composite.len() / cpu.zmap.len();
        let mut shifted = cpu.clone();
        for sample in &mut shifted.composite[p * spp..(p + 1) * spp] {
            *sample = if *sample > 32768 {
                *sample - 10
            } else {
                *sample + 10
            };
        }

        let width = cpu.held.width as usize;
        let expected: Vec<_> = (0..spp).map(|_| ((p % width, p / width), 10)).collect();
        assert_eq!(
            proof.unexplained_composite(&shifted, &cpu),
            expected,
            "a composite delta where every level has a wide margin is no near-tie"
        );
    }

    #[test]
    fn composite_parity_exempts_a_delta_a_neighbouring_coarse_near_tie_reaches() {
        let cpu = run_laplacian("composite_parity_reach", 2, None, false);
        let proof = NearTieProof::for_run(&cpu.held);
        assert_scores_reproduce(&cpu.zmap, &proof);

        // The narrowest-margin level-1 pixel whose whole footprint lies in
        // the Z-Map, and the footprint pixel outside its own block whose
        // own coarser pixels have the widest narrowest margin.
        let (width, crop) = (proof.width as usize, proof.crop);
        let zmap_pixel = |q: usize| {
            let (x, y) = (q % width, q / width);
            let inside = (crop.x as usize..(crop.x + crop.width) as usize).contains(&x)
                && (crop.y as usize..(crop.y + crop.height) as usize).contains(&y);
            inside.then(|| (y - crop.y as usize) * crop.width as usize + x - crop.x as usize)
        };
        let footprint = |origin: usize| -> Vec<usize> {
            let (x, y) = ((origin % width) as i64, (origin / width) as i64);
            (-2..=2)
                .flat_map(|dy| (-2..=2).map(move |dx| (dx, dy)))
                .map(|(dx, dy)| {
                    let (x, y) = (x + dx, y + dy);
                    (x >= 0 && y >= 0 && (x as usize) < width)
                        .then(|| y as usize * width + x as usize)
                })
                .collect::<Option<Vec<_>>>()
                .unwrap_or_default()
        };
        let tie = (0..proof.scores[1][0].len())
            .filter(|&m| {
                let q = footprint(proof.canvas_origin(m, 1));
                q.len() == 25 && q.iter().all(|&q| zmap_pixel(q).is_some())
            })
            .min_by(|&a, &b| proof.top_two(1, a).2.total_cmp(&proof.top_two(1, b).2))
            .unwrap();
        let origin = proof.canvas_origin(tie, 1);
        let (winner, runner_up, _) = proof.top_two(1, tie);
        assert!(
            proof.reachable_near_tie(1, origin, winner, runner_up),
            "the narrowest level-1 margin must be a reachable near-tie"
        );
        let own_margin = |q: usize| {
            (1..proof.levels)
                .map(|level| proof.top_two(level, proof.level_pixel(q, level)).2)
                .fold(f32::INFINITY, f32::min)
        };
        let q = footprint(origin)
            .into_iter()
            .filter(|&q| proof.level_pixel(q, 1) != tie)
            .max_by(|&a, &b| own_margin(a).total_cmp(&own_margin(b)))
            .unwrap();
        let p = zmap_pixel(q).unwrap();

        let spp = cpu.composite.len() / cpu.zmap.len();
        let mut shifted = cpu.clone();
        for sample in &mut shifted.composite[p * spp..(p + 1) * spp] {
            *sample = if *sample > 32768 {
                *sample - 10
            } else {
                *sample + 10
            };
        }
        let unexplained = proof.unexplained_composite(&shifted, &cpu);
        assert!(
            unexplained.is_empty(),
            "a composite delta inside a coarser near-tie's collapse footprint is explained, \
             got {unexplained:?}"
        );
    }

    fn assert_gpu_matches_cpu(name: &str, frame_count: usize, excluded: Option<usize>) {
        let gpu = run_laplacian(&format!("{name}_gpu"), frame_count, excluded, true);
        let cpu = run_laplacian(&format!("{name}_cpu"), frame_count, excluded, false);
        assert_eq!(gpu.held.sources.len(), cpu.held.sources.len());
        assert_eq!(
            (gpu.held.width, gpu.held.height),
            (cpu.held.width, cpu.held.height),
            "both runs must fuse the same canvas"
        );

        let proof = NearTieProof::for_run(&cpu.held);
        assert_scores_reproduce(&cpu.zmap, &proof);
        let (differing, unproven) = proof.unproven_disagreements(&gpu.zmap, &cpu.zmap);
        assert!(
            unproven.is_empty(),
            "{} of {differing} differing Z-Map indices are no ±1 LSB-reachable near-tie: \
             pixels {unproven:?}",
            unproven.len()
        );

        // A flipped near-tie composites a different, equally valid frame whose
        // value can differ by hundreds of LSB, so pixels a proof covers are
        // exempt from the bound; every other pixel must stay within it.
        let over_bound = proof.unexplained_composite(&gpu, &cpu);
        println!(
            "gpu fusion parity ({name}): {differing} differing Z-Map index(es), all near-ties"
        );
        assert!(
            over_bound.is_empty(),
            "GPU/CPU composite must stay within {LSB_TOLERANCE} LSB wherever no near-tie is \
             proven; {} sample(s) over, ((x, y), delta): {:?}",
            over_bound.len(),
            &over_bound[..over_bound.len().min(40)]
        );
    }

    #[test]
    fn gpu_fusion_matches_cpu_on_the_full_mantis_512_stack() {
        assert_gpu_matches_cpu("gpu_fusion_full", 8, None);
    }

    #[test]
    fn gpu_fusion_matches_cpu_with_one_frame_excluded() {
        assert_gpu_matches_cpu("gpu_fusion_excluded", 8, Some(3));
    }
}

// ---------------------------------------------------------------------
// Saving writes on a worker: the write, the frozen history, and what close
// and quit wait for.
// ---------------------------------------------------------------------

/// A save target beneath a regular file -- a write there fails on every
/// filesystem, with no permission change.
fn unwritable_target(name: &str) -> PathBuf {
    let file = common::tree(name).join("plain");
    std::fs::write(&file, b"not a directory").unwrap();
    file.join("saved.ffp")
}

/// The composite and Z-Map of every fused checkpoint the active tab holds in
/// memory, oldest first.
fn held_paths(controller: &AppController) -> Vec<PathBuf> {
    controller
        .held_checkpoints()
        .iter()
        .flat_map(|h| [h.composite.clone(), h.zmap.clone()])
        .collect()
}

/// The selected flag of every listed row, in order.
fn selected_rows(controller: &AppController) -> Vec<bool> {
    controller
        .checkpoints_panel()
        .entries
        .iter()
        .filter(|entry| entry.id.is_some())
        .map(|entry| entry.selected)
        .collect()
}

/// The flat panel index of the first listed row that is not selected.
fn unselected_row(controller: &AppController) -> usize {
    controller
        .checkpoints_panel()
        .entries
        .iter()
        .position(|entry| entry.id.is_some() && !entry.selected)
        .expect("a listed row other than the selected one")
}

#[test]
fn the_write_runs_on_the_worker() {
    for opened in [false, true] {
        let name = format!("write_on_worker_{opened}");
        let mut controller = controller_with_frames(&name, 2);
        fuse_and_settle(&mut controller);
        let target = common::tree(&format!("{name}_target")).join("saved.ffp");
        if opened {
            assert!(common::save_and_settle(&mut controller, |_| Some(
                target.clone()
            )));
            fuse_and_settle(&mut controller);
        }
        let before = std::fs::metadata(&target).ok().map(|m| m.len());

        assert!(controller.start_save_active_project(|_| Some(target.clone())));
        assert!(controller.save_in_flight());
        controller.join_save();
        let after = std::fs::metadata(&target)
            .expect("the worker wrote before anything settled")
            .len();
        assert_ne!(Some(after), before, "the worker wrote the new checkpoint");
        assert!(
            controller.project_tabs()[0].unsaved,
            "nothing is applied until the outcome is settled"
        );

        let started = Instant::now();
        assert_eq!(controller.settle_save(), Some(true));
        assert!(
            started.elapsed() < Duration::from_millis(50),
            "settling only applies a computed result: {:?}",
            started.elapsed()
        );
        assert!(!controller.project_tabs()[0].unsaved);
        assert!(!controller.save_in_flight());
        assert_eq!(controller.settle_save(), None, "nothing is parked twice");
    }
}

#[test]
fn the_bridge_never_calls_the_blocking_save_entries() {
    let bridge = std::fs::read_to_string(common::src_dir().join("bridge.rs")).unwrap();
    let code = common::strip_line_comments(&bridge);
    for blocking in [
        ".save_active_project(",
        ".save_and_close(",
        ".save_all_and_quit(",
        ".close_guard_secondary_pressed(",
        ".join_save(",
        ".finish_saves(",
        ".start_save_active_project(",
        ".start_close_guard_secondary(",
        ".export_confirmed(",
        "picker::pick_",
    ] {
        assert!(!code.contains(blocking), "bridge.rs calls {blocking}");
    }
}

#[test]
fn a_running_save_reads_saving_on_the_loading_indicator() {
    use std::sync::Arc;

    common::init_window_backend();
    let app = focusforge_gui::AppWindow::new().unwrap();

    let mut controller = controller_with_frames("saving_caption", 2);
    fuse_and_settle(&mut controller);
    // Saved once first, so the next save appends onto its own file and never
    // opens a file dialog.
    let target = common::tree("saving_caption_target").join("saved.ffp");
    assert!(common::save_and_settle(&mut controller, |_| Some(
        target.clone()
    )));
    fuse_and_settle(&mut controller);

    let controller = Arc::new(Mutex::new(controller));
    let _installed = focusforge_gui::bridge::install(
        &app,
        controller.clone(),
        common::empty_canvas(),
        std::rc::Rc::new(std::cell::RefCell::new(None)),
    );
    app.global::<Shell>().set_project_loaded(true);
    assert_eq!(app.global::<Shell>().get_load_caption(), "Loading…");

    app.global::<Shell>()
        .invoke_projects_save_project_requested();
    assert!(
        app.global::<Shell>().get_load_active(),
        "a running save shows the indicator"
    );
    assert_eq!(app.global::<Shell>().get_load_caption(), "Saving…");

    let mut controller = controller.lock().unwrap();
    controller.join_save();
    assert_eq!(controller.settle_save(), Some(true));
    focusforge_gui::bridge::push_busy(&app, &controller);
    assert!(!app.global::<Shell>().get_load_active());
    assert_eq!(app.global::<Shell>().get_load_caption(), "Loading…");
}

#[test]
fn a_saving_tab_history_is_frozen() {
    let mut c = controller_with_two_tabs("history_frozen");
    let fused = Instant::now();
    fuse_and_settle(&mut c);
    let fuse_time = fused.elapsed();
    paint_strokes(&mut c, 1);
    assert!(c.save_checkpoint());
    c.set_mode(ShellMode::Stacking);
    let rows = c.checkpoints_panel().row_count;
    assert_eq!(rows, 2);
    let selected = selected_rows(&c);
    let target = common::tree("history_frozen_target").join("saved.ffp");

    assert!(c.start_save_active_project(|_| Some(target.clone())));
    assert!(c.start_fuse(), "a run may start on the saving tab");
    c.join_save();

    // Every history change is refused.
    let row = unselected_row(&c);
    let id = c.checkpoints_panel().entries[row].id.clone().unwrap();
    c.select_checkpoint_row(row);
    assert!(c.pending_restore_copy().is_none());
    assert_eq!(selected_rows(&c), selected, "no row was restored");
    c.request_checkpoint_delete(row);
    assert!(c.pending_checkpoint_delete_copy().is_none());
    assert!(!c.queue_checkpoint_delete(&id));
    assert_eq!(c.checkpoints_panel().row_count, rows);
    c.request_close(0);
    assert_eq!(c.project_tabs().len(), 2, "the saving tab stays open");
    assert!(c.pending_close().is_none());

    // A run that finished on the saving tab waits for the save.
    // Twice the time the first run took is long enough for this one to end.
    let waited = Instant::now();
    while waited.elapsed() < fuse_time * 2 {
        assert!(
            c.settle_job().is_none(),
            "a run settled on the saving tab mid-save"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(c.settle_save(), Some(true));
    common::wait_for_settle(&mut c, Duration::from_secs(60))
        .expect("the run commits once the save settled");
    assert_eq!(c.held_checkpoints().len(), 1);

    // A stroke applies while saving; keeping it as a checkpoint does not.
    assert!(c.start_save_active_project(|_| panic!("an opened tab never asks where")));
    common::enter_editor(&mut c);
    common::paint(&mut c, dab(30));
    assert!(!c.save_checkpoint());
    assert_eq!(live_ops(&c), 1, "the stroke stays live");
    c.join_save();
    assert_eq!(c.settle_save(), Some(true));
    c.set_mode(ShellMode::Stacking);

    // Another tab stays live while this one saves again.
    assert!(c.start_save_active_project(|_| panic!("an opened tab never asks where")));
    c.select_project(1);
    fuse_and_settle(&mut c);
    fuse_and_settle(&mut c);
    assert_eq!(c.checkpoint_count(), Some(2));
    let before = selected_rows(&c);
    let older = unselected_row(&c);
    c.select_checkpoint_row(older);
    assert_ne!(selected_rows(&c), before, "another tab still selects rows");
    assert!(c.save_in_flight());
    c.finish_saves();
}

#[test]
fn a_saving_tab_cannot_keep_or_discard_a_parked_run() {
    let (mut c, _) = parked_controller("frozen_parked");
    c.keep_fused().expect("the first parked run is kept");
    assert!(c.start_fuse());
    assert!(
        common::wait_for_settle(&mut c, Duration::from_secs(60)).is_none(),
        "the second run parks too"
    );
    assert!(c.pending_divergence().is_some());
    let target = common::tree("frozen_parked_target").join("saved.ffp");

    assert!(c.start_save_active_project(|_| Some(target.clone())));
    assert!(c.keep_fused().is_none(), "Keep is refused while saving");
    c.discard_fused();
    assert!(
        c.pending_divergence().is_some(),
        "Discard is refused while saving"
    );
    c.finish_saves();
    assert!(c.keep_fused().is_some(), "Keep works once the save settled");
}

#[test]
fn a_save_leaves_only_later_strokes_unsaved() {
    for opened in [false, true] {
        let name = format!("later_strokes_{opened}");
        let target = common::tree(&format!("{name}_target")).join("saved.ffp");
        let mut c = painted_tab(&name, 2, 1);
        if opened {
            assert!(common::save_and_settle(&mut c, |_| Some(target.clone())));
            fuse_and_settle(&mut c);
            paint_strokes(&mut c, 1);
            c.set_mode(ShellMode::Stacking);
        }
        assert!(c.save_checkpoint(), "a checkpoint in memory");
        common::paint(&mut c, dab(40));
        let written = held_paths(&c);
        assert!(!written.is_empty());

        assert!(c.start_save_active_project(|_| Some(target.clone())));
        common::paint(&mut c, dab(50));
        c.join_save();
        assert_eq!(c.settle_save(), Some(true));

        assert!(c.held_checkpoints().is_empty(), "nothing stays in memory");
        assert!(
            written.iter().all(|p| !p.exists()),
            "the written files are gone"
        );
        assert!(
            !c.checkpoints_panel().entries.iter().any(is_held),
            "no row is in memory"
        );
        assert_eq!(live_ops(&c), 1, "only the stroke made meanwhile is live");
        assert!(c.project_tabs()[0].unsaved);
        let saved = saved_rows(&target).len();

        assert!(common::save_and_settle(&mut c, |_| panic!(
            "an opened tab never asks where"
        )));
        let rows = saved_rows(&target);
        assert_eq!(rows.len(), saved + 1, "the later stroke is written");
        assert!(rows.iter().any(|row| row.2 == 1 && !row.3));
        assert_eq!(live_ops(&c), 0);
    }
}

#[test]
fn a_failed_save_under_a_file_keeps_everything_held() {
    let mut controller = controller_with_frames("failed_under_file", 2);
    fuse_and_settle(&mut controller);
    let held_before = held_paths(&controller);
    let rows = controller.checkpoints_panel().row_count;
    let target = unwritable_target("failed_under_file_target");

    assert!(!common::save_and_settle(&mut controller, |_| Some(
        target.clone()
    )));
    let notification = controller
        .notifications()
        .last()
        .cloned()
        .expect("a failed save says why");
    assert_eq!(notification.target, Some(target.clone()));
    assert_failed_save(&notification, &target);
    assert_eq!(held_paths(&controller), held_before);
    assert!(held_before.iter().all(|p| p.is_file()));
    assert_eq!(controller.checkpoints_panel().row_count, rows);
    assert!(!target.exists());
    assert!(controller.project_tabs()[0].unsaved);
    assert!(controller.save_enabled(), "the save can be tried again");
    assert!(!controller.save_in_flight());

    controller.request_close(0);
    assert!(controller.pending_close().is_some());
    assert!(controller.start_save_and_close(|_| Some(target.clone())));
    controller.finish_saves();
    assert!(controller.pending_close().is_none(), "no question is left");
    assert_eq!(controller.project_tabs().len(), 1, "the tab stays open");
    assert_eq!(held_paths(&controller), held_before);
    assert_eq!(controller.checkpoints_panel().row_count, rows);
    let notification = controller
        .notifications()
        .last()
        .cloned()
        .expect("Save and close says why too");
    assert_eq!(notification.target, Some(target));
}

#[test]
fn a_second_save_is_refused_while_one_runs() {
    let mut controller = controller_with_two_tabs("second_save_refused");
    fuse_and_settle(&mut controller);
    controller.select_project(1);
    fuse_and_settle(&mut controller);
    let target = common::tree("second_save_refused_target").join("first.ffp");

    controller.select_project(0);
    assert!(controller.start_save_active_project(|_| Some(target.clone())));
    assert!(controller.save_in_flight());
    assert!(!controller.save_enabled());
    assert!(
        !controller.start_save_active_project(|_| panic!("refused before asking")),
        "the saving tab cannot save twice"
    );
    controller.select_project(1);
    assert!(!controller.save_enabled(), "no tab can start a second save");
    assert!(!controller.start_save_active_project(|_| panic!("refused before asking")));

    controller.finish_saves();
    assert!(
        controller.save_enabled(),
        "the other tab can save afterwards"
    );
}

#[test]
fn save_and_close_closes_only_after_the_write() {
    let mut controller = controller_with_frames("close_after_write", 2);
    fuse_and_settle(&mut controller);
    let target = common::tree("close_after_write_target").join("saved.ffp");

    controller.request_close(0);
    assert!(controller.pending_close().is_some());
    assert!(controller.start_save_and_close(|_| Some(target.clone())));
    assert!(
        controller.pending_close().is_none(),
        "the question closes at once"
    );
    controller.request_close_at(0, Instant::now());
    assert!(
        controller.pending_close().is_none(),
        "the saving tab is not asked"
    );
    controller.close_project(0);
    assert_eq!(controller.project_tabs().len(), 1, "nor closed");
    assert!(!controller.save_enabled());

    controller.join_save();
    assert_eq!(controller.project_tabs().len(), 1, "open until settled");
    assert_eq!(controller.settle_save(), Some(true));
    assert!(controller.project_tabs().is_empty());
    let chain = Project::open(&target).unwrap().checkpoint_chain().unwrap();
    assert_eq!(chain.len(), 1);

    // A stroke painted meanwhile is unsaved work: the question comes back.
    let mut controller = controller_with_frames("close_asks_again", 2);
    fuse_and_settle(&mut controller);
    common::enter_editor(&mut controller);
    let target = common::tree("close_asks_again_target").join("saved.ffp");
    controller.request_close(0);
    assert!(controller.start_save_and_close(|_| Some(target.clone())));
    common::paint(&mut controller, dab(20));
    controller.finish_saves();
    assert_eq!(controller.project_tabs().len(), 1, "new work keeps the tab");
    assert!(
        controller.pending_close().is_some(),
        "the question is raised again"
    );
    assert_eq!(live_ops(&controller), 1);
}

#[test]
fn save_all_and_quit_quits_only_after_every_write() {
    let outer = "quit_after_writes";
    let mut controller = controller_with_two_tabs(outer);
    fuse_and_settle(&mut controller);
    controller.select_project(1);
    fuse_and_settle(&mut controller);
    let events = record_events(&mut controller);
    let dir = common::tree(outer);
    let (a, b) = (dir.join("a.ffp"), dir.join("b.ffp"));
    let asked = std::cell::Cell::new(0);
    controller.window_close();
    assert!(controller.start_save_all_and_quit(|_| {
        asked.set(asked.get() + 1);
        Some(if asked.get() == 1 {
            a.clone()
        } else {
            b.clone()
        })
    }));
    assert_eq!(
        asked.get(),
        2,
        "every picker answers before the first write"
    );
    assert_eq!(count_of(&events, ShellEvent::WindowCloseRequested), 0);
    controller.join_save();
    assert_eq!(controller.settle_save(), Some(true));
    assert_eq!(
        count_of(&events, ShellEvent::WindowCloseRequested),
        0,
        "one write of two"
    );
    controller.join_save();
    assert_eq!(controller.settle_save(), Some(true));
    assert_eq!(count_of(&events, ShellEvent::WindowCloseRequested), 1);
    assert!(a.is_file() && b.is_file());

    let outer = "quit_after_writes_failing";
    let mut controller = controller_with_two_tabs(outer);
    fuse_and_settle(&mut controller);
    controller.select_project(1);
    fuse_and_settle(&mut controller);
    let held_b = held_paths(&controller);
    let events = record_events(&mut controller);
    let a = common::tree(outer).join("a.ffp");
    let blocked = unwritable_target(&format!("{outer}_blocked"));
    let asked = std::cell::Cell::new(0);
    controller.window_close();
    assert!(controller.start_save_all_and_quit(|_| {
        asked.set(asked.get() + 1);
        Some(if asked.get() == 1 {
            a.clone()
        } else {
            blocked.clone()
        })
    }));
    controller.finish_saves();
    assert_eq!(
        count_of(&events, ShellEvent::WindowCloseRequested),
        0,
        "a failed write cancels the quit"
    );
    assert!(a.is_file(), "the first tab is saved");
    controller.select_project(0);
    assert!(controller.held_checkpoints().is_empty());
    controller.select_project(1);
    assert_eq!(held_paths(&controller), held_b);
    assert!(held_b.iter().all(|p| p.is_file()));

    // A declined pick cancels the quit and keeps the saves already queued.
    let outer = "quit_after_writes_declined";
    let mut controller = controller_with_two_tabs(outer);
    fuse_and_settle(&mut controller);
    controller.select_project(1);
    fuse_and_settle(&mut controller);
    let held_b = held_paths(&controller);
    let events = record_events(&mut controller);
    let a = common::tree(outer).join("a.ffp");
    let asked = std::cell::Cell::new(0);
    controller.window_close();
    assert!(!controller.start_save_all_and_quit(|_| {
        asked.set(asked.get() + 1);
        (asked.get() == 1).then(|| a.clone())
    }));
    controller.finish_saves();
    assert!(
        a.is_file(),
        "the first tab saved before the pick was declined"
    );
    assert_eq!(count_of(&events, ShellEvent::WindowCloseRequested), 0);
    assert!(controller.pending_quit_copy().is_none());
    assert_eq!(
        held_paths(&controller),
        held_b,
        "the second tab keeps its checkpoint"
    );
}

#[test]
fn closing_the_window_during_a_save_all_quit_raises_no_second_question() {
    let outer = "quit_then_close_again";
    let mut controller = controller_with_two_tabs(outer);
    fuse_and_settle(&mut controller);
    controller.select_project(1);
    fuse_and_settle(&mut controller);
    let dir = common::tree(outer);
    let (a, b) = (dir.join("a.ffp"), dir.join("b.ffp"));
    let asked = std::cell::Cell::new(0);
    controller.window_close();
    assert!(controller.start_save_all_and_quit(|_| {
        asked.set(asked.get() + 1);
        Some(if asked.get() == 1 {
            a.clone()
        } else {
            b.clone()
        })
    }));
    controller.window_close();
    assert!(
        controller.pending_quit_copy().is_none(),
        "the quit is already under way"
    );
    controller.finish_saves();
}

/// A saved row whose Z-Map blob fails to decode still gets its composite in
/// the plane cache; no Z-Map file is left behind.
#[test]
fn checkpoint_planes_survive_an_unreadable_zmap() {
    let mut controller = controller_with_frames("zmapless_planes", 2);
    assert!(controller.start_fuse());
    common::wait_for_settle(&mut controller, Duration::from_secs(120));
    let (project_path, id, head) = common::save_two_fuses(&mut controller);
    let blob = Project::open(&project_path)
        .unwrap()
        .history()
        .get(&id)
        .unwrap()
        .zmap_blob
        .clone();
    common::corrupt_blob(&project_path, &blob);
    let scratch = common::tree("zmapless_planes_cache");

    let (composite, zmap) =
        job::render_checkpoint_planes(&snapshot_of(&project_path), &scratch, &id, None)
            .expect("the composite renders without its Z-Map");
    assert!(composite.is_file());
    assert_eq!(zmap, None, "no Z-Map is offered");
    let cached = std::fs::read_dir(composite.parent().unwrap())
        .unwrap()
        .count();
    assert_eq!(
        cached, 2,
        "the composite and its marker; no Z-Map file, whole or partial, is left"
    );
    let project = Project::open(&project_path).unwrap();
    assert!(matches!(
        job::cached_checkpoint_planes(&project, &scratch, &id).unwrap(),
        job::CheckpointPlanes::Ready(_, None)
    ));

    let (_, head_zmap) =
        job::render_checkpoint_planes(&snapshot_of(&project_path), &scratch, &head, None)
            .expect("the head renders");
    assert!(
        head_zmap.is_some_and(|zmap| zmap.is_file()),
        "the head keeps its Z-Map"
    );
}

/// The saved parent of checkpoint `id` in the project at `path`.
fn parent_of(path: &Path, id: &str) -> String {
    saved_rows(path)
        .into_iter()
        .find(|row| row.0 == id)
        .and_then(|row| row.1)
        .expect("the checkpoint has a saved parent")
}

/// The file in a checkpoint's plane directory that is neither its
/// composite nor its Z-Map: the record that the entry is complete.
fn plane_marker(composite: &Path) -> PathBuf {
    std::fs::read_dir(composite.parent().unwrap())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| {
            let name = path.file_name().unwrap();
            name != composite.file_name().unwrap() && name != focusforge_core::io::ZMAP_FILENAME
        })
        .expect("a complete entry holds a third file")
}

/// A file's length and modification time.
fn file_stamp(path: &Path) -> (u64, std::time::SystemTime) {
    let meta = std::fs::metadata(path).unwrap();
    (meta.len(), meta.modified().unwrap())
}

fn is_ready(project: &Project, scratch: &Path, id: &str) -> bool {
    matches!(
        job::cached_checkpoint_planes(project, scratch, id).unwrap(),
        job::CheckpointPlanes::Ready(..)
    )
}

/// Polls the controller until none of its background work is left, so no
/// worker is writing into its scratch folder.
fn settle_background(c: &mut AppController) {
    let start = Instant::now();
    loop {
        let render = c.settle_checkpoint_render();
        let origin = c.settle_origin_readers();
        let session = c.settle_edit_session();
        let thumbnails = c.settle_thumbnails();
        if c.background_idle() {
            return;
        }
        assert!(
            start.elapsed() < Duration::from_secs(60),
            "background work did not settle; settled: checkpoint render {render}, \
             origin readers {origin}, edit session {session}, thumbnails {thumbnails}"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn ops_checkpoint_planes_are_reused() {
    let name = "ops_planes_reused";
    let (mut c, path, ops_id, _) = session_with_a_stroked_source(name);
    let fused_id = parent_of(&path, &ops_id);
    settle_background(&mut c);
    let scratch = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("{name}_scratch"));
    let rendered =
        job::render_checkpoint_planes(&snapshot_of(&path), &scratch, &ops_id, None).unwrap();
    let project = Project::open(&path).unwrap();
    let job::CheckpointPlanes::Ready(composite, zmap) =
        job::cached_checkpoint_planes(&project, &scratch, &ops_id).unwrap()
    else {
        panic!("a rendered checkpoint with ops is shown from the plane cache");
    };
    assert_eq!((composite.clone(), zmap), rendered);
    let before = file_stamp(&composite);

    common::stop_editing(&mut c);
    common::select_panel_row(&mut c, &fused_id);
    c.materialize_active_tab_planes();
    common::settle_render(&mut c);
    common::select_panel_row(&mut c, &ops_id);
    assert!(
        c.settle_checkpoint_render(),
        "showing the row again starts no checkpoint render"
    );
    common::settle_render(&mut c);
    common::settle_session(&mut c);
    assert_eq!(
        file_stamp(&composite),
        before,
        "the cached composite is not rewritten"
    );
}

#[test]
fn a_save_keeps_cached_checkpoint_planes_fresh() {
    let name = "fresh_planes";
    let (mut c, path, ops_id, _) = session_with_a_stroked_source(name);
    let fused_id = parent_of(&path, &ops_id);
    settle_background(&mut c);
    let scratch = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("{name}_scratch"));
    for id in [&fused_id, &ops_id] {
        job::render_checkpoint_planes(&snapshot_of(&path), &scratch, id, None).unwrap();
    }

    // A checkpoint held in memory, then the saved op row shown again.
    common::paint(&mut c, dab(40));
    assert!(c.save_checkpoint(), "a checkpoint in memory");
    common::select_panel_row(&mut c, &ops_id);
    common::open_session(&mut c);
    let shown = c
        .materialize_active_tab_planes()
        .expect("the saved row is shown");
    assert!(c.save_active_project(|_| panic!("a saved tab never asks where")));
    assert_eq!(saved_rows(&path).len(), 4, "the save adds a checkpoint");
    assert_eq!(common::panel_selected(&c).as_deref(), Some(ops_id.as_str()));

    let saved = Project::open(&path).unwrap();
    assert!(
        is_ready(&saved, &scratch, &fused_id),
        "fused, after the save"
    );
    assert!(
        is_ready(&saved, &scratch, &ops_id),
        "with ops, after the save"
    );

    // The row's planes are kept: the canvas does not ask the cache again.
    std::fs::remove_file(plane_marker(&shown.0)).unwrap();
    assert_eq!(c.materialize_active_tab_planes(), Some(shown));
    assert!(
        c.settle_checkpoint_render(),
        "no render for the kept planes"
    );

    // A held op row shows its base's planes; once saved it has its own.
    common::paint(&mut c, dab(44));
    assert!(c.save_checkpoint(), "a second checkpoint in memory");
    assert!(c.save_active_project(|_| panic!("a saved tab never asks where")));
    assert_eq!(c.materialize_active_tab_planes(), None);
    assert!(
        !c.settle_checkpoint_render(),
        "the saved held row's own planes are rendered"
    );
    common::settle_render(&mut c);
}

#[test]
fn checkpoint_plane_cache_refuses_incomplete_entries() {
    let name = "incomplete_planes";
    let mut c = controller_with_frames(name, 2);
    fuse_and_settle(&mut c);
    let path = save_to_proposed(&mut c);
    let project = Project::open(&path).unwrap();
    let checkpoint = project.checkpoint().clone();
    let (id, blob) = (checkpoint.id.clone(), checkpoint.zmap_blob.clone());
    let scratch = common::tree(&format!("{name}_cache"));
    let render =
        || job::render_checkpoint_planes(&snapshot_of(&path), &scratch, &id, None).unwrap();
    let (composite, _) = render();
    let marker = plane_marker(&composite);
    let complete = std::fs::read_to_string(&marker).unwrap();
    assert!(is_ready(&project, &scratch, &id), "a complete entry");

    let rewrite = |from: &str, to: &str| {
        assert!(complete.contains(from));
        std::fs::write(&marker, complete.replace(from, to)).unwrap();
    };
    let truncate = || {
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(&composite)
            .unwrap();
        let len = file.metadata().unwrap().len();
        file.set_len(len - 1).unwrap();
    };
    let spoils: [(&str, &dyn Fn()); 5] = [
        // Also what an older build's entry, or a render stopped before its
        // marker, leaves.
        ("no marker", &|| std::fs::remove_file(&marker).unwrap()),
        ("another checkpoint id", &|| {
            rewrite(&id, &"0".repeat(id.len()))
        }),
        ("another Z-Map blob", &|| {
            rewrite(&blob, &"0".repeat(blob.len()))
        }),
        ("a truncated composite", &truncate),
        ("a removed composite", &|| {
            std::fs::remove_file(&composite).unwrap()
        }),
    ];
    for (label, spoil) in spoils {
        spoil();
        assert!(
            !is_ready(&project, &scratch, &id),
            "{label}: answers NeedsRender"
        );
        render();
        assert!(
            is_ready(&project, &scratch, &id),
            "{label}: the re-render completes it"
        );
    }
}

#[test]
fn cached_ops_planes_still_check_their_sources() {
    let name = "cached_sources";
    let (_c, path, ops_id, _) = session_with_a_stroked_source(name);
    let scratch = common::tree(&format!("{name}_cache"));
    let fresh = common::tree(&format!("{name}_fresh"));
    job::render_checkpoint_planes(&snapshot_of(&path), &scratch, &ops_id, None).unwrap();
    let project = Project::open(&path).unwrap();
    assert!(
        is_ready(&project, &scratch, &ops_id),
        "an unchanged frame set"
    );
    let frame = project.source_path(&project.fuse_state(&ops_id).unwrap().sources[1]);
    let aside = frame.with_extension("aside");

    let cases: [(&str, &dyn Fn()); 2] = [
        ("missing: ", &|| std::fs::rename(&frame, &aside).unwrap()),
        ("changed: ", &|| {
            std::fs::rename(&aside, &frame).unwrap();
            let mut bytes = std::fs::read(&frame).unwrap();
            bytes.push(0);
            std::fs::write(&frame, bytes).unwrap();
        }),
    ];
    let name = frame.file_name().unwrap().to_string_lossy();
    for (state, change) in cases {
        change();
        let Err(cached) = job::cached_checkpoint_planes(&project, &scratch, &ops_id) else {
            panic!("{state}the cached planes are not shown");
        };
        let rendered = job::render_checkpoint_planes(&snapshot_of(&path), &fresh, &ops_id, None)
            .expect_err("a render refuses too");
        let lines = job::render_refusal_lines(&cached);
        assert_eq!(lines, job::render_refusal_lines(&rendered), "{state}");
        assert_eq!(
            lines,
            [
                Text::new(TextKey::PaneCheckpointSourcesUnavailable),
                Text::plain(format!("{state}{name}")),
            ]
        );
    }
}

#[test]
fn a_row_switch_keeps_the_frame_reader() {
    let name = "kept_reader";
    let (mut c, path, ops_id, _) = session_with_a_stroked_source(name);
    let fused_id = parent_of(&path, &ops_id);
    let reader = |c: &AppController| Arc::clone(&c.edit_session().expect("a session").sources);
    let first = reader(&c);
    for id in [&fused_id, &ops_id, &fused_id] {
        common::select_panel_row(&mut c, id);
        common::open_session(&mut c);
        assert!(Arc::ptr_eq(&first, &reader(&c)), "after switching to {id}");
    }

    // Stacking mode: the fused row holds no session, the op row opens one.
    common::stop_editing(&mut c);
    let show_ops = |c: &mut AppController| {
        common::select_panel_row(c, &fused_id);
        common::select_panel_row(c, &ops_id);
        common::open_session(c);
        common::stop_editing(c);
    };
    show_ops(&mut c);
    assert!(Arc::ptr_eq(&first, &reader(&c)), "in stacking mode");

    let kept = |c: &AppController| c.kept_frame_reader().map(Arc::clone);
    common::select_panel_row(&mut c, &fused_id);
    assert!(
        kept(&c).is_some_and(|r| Arc::ptr_eq(&first, &r)),
        "kept before the reorder"
    );
    // Moved there and back: the same frames, each move fused again.
    for round in 0..2 {
        c.move_frame(0, 1);
        // The fuse it starts settles, and commits, only in `settle_all`.
        c.confirm_frame_change();
        assert!(kept(&c).is_none(), "move {round} releases it");
        settle_all(&mut c);
        common::stop_editing(&mut c);
    }
    show_ops(&mut c);
    let reordered = reader(&c);
    assert!(
        !Arc::ptr_eq(&first, &reordered),
        "a reorder and its fuse release it"
    );

    common::select_panel_row(&mut c, &fused_id);
    assert!(
        kept(&c).is_some_and(|r| Arc::ptr_eq(&reordered, &r)),
        "kept before the new memory limit"
    );
    c.set_host_memory_cap("3GiB");
    assert!(kept(&c).is_none(), "a new memory limit releases it");
    show_ops(&mut c);
    assert!(
        !Arc::ptr_eq(&reordered, &reader(&c)),
        "a new memory limit opens a new reader"
    );
    c.set_host_memory_cap("");

    let last = reader(&c);
    open_mantis64_tab(&mut c, &format!("{name}_other"), 2);
    fuse_and_settle(&mut c);
    common::enter_editor(&mut c);
    assert!(!Arc::ptr_eq(&last, &reader(&c)), "another project's tab");
}

#[test]
fn cached_checkpoint_planes_match_a_fresh_render() {
    let name = "cached_match";
    let (c, path, ops_id, _) = session_with_a_stroked_source(name);
    let fused_id = parent_of(&path, &ops_id);
    let sources = Arc::clone(&c.edit_session().expect("a session").sources);
    let project = Project::open(&path).unwrap();
    let cache = common::tree(&format!("{name}_cache"));
    let fresh = common::tree(&format!("{name}_fresh"));
    let samples = |composite: &Path, zmap: &Path| {
        let mut session = job::open_edit_session(
            Some(zmap),
            composite,
            job::FrameSource::Reader(Arc::clone(&sources)),
            Registration::default(),
            16,
            Vec::new(),
            Vec::new(),
            std::collections::HashMap::new(),
        )
        .unwrap();
        let info = session.info();
        let whole = Rect::new(0, 0, info.width(), info.height());
        session
            .render_region_now(&job::RegionRender {
                region: whole,
                pre: job::PreImage::Base,
                ops: Vec::new(),
                ends_drag: false,
            })
            .expect("the region renders");
        let mut out = vec![0u16; (info.width() * info.height() * 3) as usize];
        session.tiles.overlay_into(whole, &mut out);
        out
    };
    for id in [&fused_id, &ops_id] {
        job::render_checkpoint_planes(&snapshot_of(&path), &cache, id, Some(1 << 20)).unwrap();
        let job::CheckpointPlanes::Ready(composite, Some(zmap)) =
            job::cached_checkpoint_planes(&project, &cache, id).unwrap()
        else {
            panic!("{id}: shown from the plane cache");
        };
        let (fresh_composite, fresh_zmap) =
            job::render_checkpoint_planes(&snapshot_of(&path), &fresh, id, None).unwrap();
        let fresh_zmap = fresh_zmap.expect("the fresh render has a Z-Map");
        assert!(
            std::fs::read(&composite).unwrap() == std::fs::read(&fresh_composite).unwrap(),
            "{id}: composite"
        );
        assert!(
            std::fs::read(&zmap).unwrap() == std::fs::read(&fresh_zmap).unwrap(),
            "{id}: Z-Map"
        );
        assert!(
            samples(&composite, &zmap) == samples(&fresh_composite, &fresh_zmap),
            "{id}: resident samples"
        );
    }
}

// ---------------------------------------------------------------------
// Interactive admission: a canvas action caps the live run's tiles and
// registrations; the cap lifts once the view has settled.
// ---------------------------------------------------------------------

const NO_CAP: usize = usize::MAX;

/// Fits both panes of `controller`'s active tab, as a window would.
fn set_fitted_panes(controller: &mut AppController) {
    let pane = |x: f32| PaneRect {
        x,
        y: 0.0,
        width: 566.0,
        height: 748.0,
        scale_factor: 1.0,
    };
    controller.set_pane_geometry(pane(0.0), pane(566.0));
    controller.fit_if_unfitted();
}

#[test]
fn a_canvas_action_caps_the_live_run_until_the_view_settles() {
    // Tab 0 is fused and edited while tab 1's run is live.
    let mut controller = controller_with_two_tabs("canvas_cap");
    assert!(controller.start_fuse());
    common::wait_for_settle(&mut controller, Duration::from_secs(120))
        .expect("the first run fuses tab 0");
    controller.select_project(1);
    assert!(controller.start_fuse());
    controller.select_project(0);

    common::enter_editor(&mut controller);
    let map = controller.edit_session().unwrap().info();
    let (w, h) = (map.width() as f32, map.height() as f32);
    let pane = |x: f32| PaneRect {
        x,
        y: 0.0,
        width: w,
        height: h,
        scale_factor: 1.0,
    };
    controller.set_pane_geometry(pane(0.0), pane(w + 8.0));

    assert_eq!(
        controller.admission_cap_for_test(),
        Some(NO_CAP),
        "tab 1's run is live and uncapped"
    );

    // A live stroke keeps the edits unsettled.
    let (x, y) = (w + 8.0 + w / 2.0, h / 2.0);
    controller.pointer(PointerKind::Down, Button::Left, x, y, Modifiers::NONE);
    assert!(!controller.edits_settled());

    controller.wheel(0.0, 60.0, x, y, Modifiers::NONE);
    assert_eq!(
        controller.admission_cap_for_test(),
        Some(job::interactive_cap())
    );

    let acted = Instant::now();
    controller.relax_admission(true, acted);
    assert_eq!(
        controller.admission_cap_for_test(),
        Some(job::interactive_cap()),
        "no quiet window has passed"
    );
    let quiet = acted + job::INTERACTION_QUIET;
    controller.relax_admission(false, quiet);
    assert_eq!(
        controller.admission_cap_for_test(),
        Some(job::interactive_cap()),
        "the exact read is still busy"
    );
    controller.relax_admission(true, quiet);
    assert_eq!(
        controller.admission_cap_for_test(),
        Some(job::interactive_cap()),
        "the stroke has not settled"
    );

    controller.pointer(PointerKind::Up, Button::Left, x, y, Modifiers::NONE);
    common::settle_region_renders(&mut controller);
    assert!(controller.edits_settled());
    // Releasing the stroke was itself a canvas action: the window restarts.
    controller.relax_admission(true, quiet);
    assert_eq!(
        controller.admission_cap_for_test(),
        Some(job::interactive_cap()),
        "the release restarted the quiet window"
    );
    controller.relax_admission(true, Instant::now() + job::INTERACTION_QUIET);
    assert_eq!(controller.admission_cap_for_test(), Some(NO_CAP));
}

#[test]
fn a_capped_run_still_completes() {
    let mut controller = controller_with_frames("capped_completes", 3);
    set_fitted_panes(&mut controller);
    assert!(controller.start_fuse());
    controller.wheel(0.0, 60.0, 100.0, 100.0, Modifiers::NONE);
    assert_eq!(
        controller.admission_cap_for_test(),
        Some(job::interactive_cap())
    );

    common::wait_for_settle(&mut controller, Duration::from_secs(120))
        .expect("a capped run still hands back its planes");
    match controller.job_view().state {
        job::RunState::Fused { .. } => {}
        other => panic!("expected a completed fuse, got {other:?}"),
    }
}

#[test]
fn cancelling_a_capped_run_settles() {
    let mut controller = controller_with_frames("capped_cancel", 3);
    set_fitted_panes(&mut controller);
    assert!(controller.start_fuse());
    controller.wheel(0.0, 60.0, 100.0, 100.0, Modifiers::NONE);
    assert_eq!(
        controller.admission_cap_for_test(),
        Some(job::interactive_cap())
    );

    controller.cancel_fuse();
    common::wait_for_settle(&mut controller, Duration::from_secs(120));
    assert!(!controller.job_running());
    assert_eq!(controller.job_view().state, job::RunState::Idle);
}

#[test]
fn a_burst_of_ticks_keeps_only_the_newest_progress() {
    const THREADS: usize = 4;
    const TICKS: usize = 2_000;
    let observer = job::GuiObserver::new();
    std::thread::scope(|scope| {
        for thread in 0..THREADS {
            let observer = &observer;
            scope.spawn(move || {
                for tick in 0..TICKS {
                    let progress = fuse_progress(thread * TICKS + tick, THREADS * TICKS);
                    StageObserver::tick(observer, &progress);
                }
            });
        }
    });
    let last = observer.last_progress().expect("a tick was recorded");
    assert_eq!(
        last.units_done % TICKS,
        TICKS - 1,
        "what remains is some thread's final tick, not an earlier one"
    );
}

#[test]
fn a_cancelled_run_reports_its_terminal_state_after_a_progress_burst() {
    let request = no_align_request("cancel_after_burst", 2);
    let control = focusforge_core::job::JobControl::new();
    let observer = job::GuiObserver::new();
    std::thread::scope(|scope| {
        for _ in 0..3 {
            let observer = &observer;
            scope.spawn(move || {
                for tick in 0..2_000 {
                    StageObserver::tick(observer, &fuse_progress(tick, 2_000));
                }
            });
        }
        control.cancel();
        let outcome = pipeline::run(&request, &observer, control, None)
            .expect("a cancelled run is not an error");
        assert!(
            matches!(outcome, FuseOutcome::Cancelled { .. }),
            "the cancel must survive the burst"
        );
    });
}

// ---------------------------------------------------------------------
// A written project is recorded in `Recent`, a save that wrote nothing is
// not, and a project saved away from its frames reopens clean.
// ---------------------------------------------------------------------

/// The `(name, folder)` a `Recent` row shows for a project saved at `path`.
fn saved_row(path: &Path) -> (String, String) {
    (
        path.file_stem().unwrap().to_string_lossy().into_owned(),
        path.parent().unwrap().display().to_string(),
    )
}

fn recent_pairs(controller: &AppController) -> Vec<(String, String)> {
    controller
        .recent_rows(0)
        .into_iter()
        .map(|row| (row.name, row.folder))
        .collect()
}

/// A fresh controller loading `config` shows the rows `controller` shows,
/// and the file names exactly `paths`.
fn assert_recent_persisted(controller: &AppController, config: &Path, paths: &[&Path]) {
    let loaded = focusforge_gui::recent::load(config);
    let on_file: Vec<&Path> = loaded.iter().map(|e| e.path.as_path()).collect();
    assert_eq!(on_file, paths);
    let mut fresh = AppController::new();
    fresh.install_recent(loaded, config.to_path_buf());
    assert_eq!(fresh.recent_rows(0), controller.recent_rows(0));
}

/// Alone in its process: the save folder is process-wide and set once.
#[test]
fn a_save_folder_receives_the_project_save_and_its_recent_row() {
    if common::ran_in_child("job::a_save_folder_receives_the_project_save_and_its_recent_row") {
        return;
    }
    let folder = common::tree("save_folder_out");
    let config = common::tree("save_folder_config");
    focusforge_gui::picker::set_save_folder(folder.clone());
    let mut c = controller_with_two_tabs("save_folder");
    c.install_recent(vec![], config);
    fuse_and_settle(&mut c);
    let current = |c: &AppController| c.project_cards().into_iter().find(|card| card.current);
    assert!(current(&c).expect("a current card").unsaved);

    let mut proposed = None;
    assert!(common::save_and_settle(&mut c, |p| {
        proposed = Some(p.to_path_buf());
        focusforge_gui::picker::pick_save_project(p, &DialogWords::default())
    }));
    let proposed = proposed.expect("a never-saved tab asks where to save");
    let saved = folder.join(proposed.file_name().unwrap());
    assert!(saved.is_file(), "{} must be written", saved.display());
    assert_eq!(saved.extension().unwrap(), "ffp");
    let frames = proposed.parent().unwrap();
    assert!(
        std::fs::read_dir(frames).unwrap().all(|e| e
            .unwrap()
            .path()
            .extension()
            .is_none_or(|x| x != "ffp")),
        "nothing may be saved beside the frames"
    );
    assert_eq!(recent_pairs(&c), [saved_row(&saved)]);
    assert!(!current(&c).expect("a current card").unsaved);
}

#[test]
fn a_saved_project_is_recorded_in_recent() {
    let out = common::tree("saved_recent_out");
    let (alpha, beta) = (out.join("alpha.ffp"), out.join("beta.ffp"));
    let config = common::tree("saved_recent_config");
    let mut c = controller_with_two_tabs("saved_recent");
    c.install_recent(vec![], config.clone());

    // A never-saved tab saved away from its frames folder.
    fuse_and_settle(&mut c);
    assert!(common::save_and_settle(&mut c, |_| Some(alpha.clone())));
    assert_eq!(recent_pairs(&c), [saved_row(&alpha)]);

    // A second tab saved by Save and close goes in front.
    c.select_project(1);
    fuse_and_settle(&mut c);
    c.request_close(1);
    assert!(c.save_and_close(|_| Some(beta.clone())));
    assert_eq!(recent_pairs(&c), [saved_row(&beta), saved_row(&alpha)]);

    // A re-save of the opened project moves its one row to the front.
    c.select_project(0);
    fuse_and_settle(&mut c);
    assert!(common::save_and_settle(&mut c, |_| {
        panic!("an opened tab never asks where")
    }));
    assert_eq!(recent_pairs(&c), [saved_row(&alpha), saved_row(&beta)]);
    assert_recent_persisted(&c, &config, &[&alpha, &beta]);

    // Save all and quit records every tab it wrote, the last one first.
    let (gamma, delta) = (out.join("gamma.ffp"), out.join("delta.ffp"));
    let quit_config = common::tree("saved_recent_quit_config");
    let mut q = controller_with_two_tabs("saved_recent_quit");
    q.install_recent(vec![], quit_config.clone());
    fuse_and_settle(&mut q);
    q.select_project(1);
    fuse_and_settle(&mut q);
    q.select_project(0);
    let first_tab = frames_dir("saved_recent_quit_a");
    q.window_close();
    assert!(q.save_all_and_quit(|proposed| {
        Some(if proposed.starts_with(&first_tab) {
            gamma.clone()
        } else {
            delta.clone()
        })
    }));
    assert_eq!(recent_pairs(&q), [saved_row(&delta), saved_row(&gamma)]);
    assert_recent_persisted(&q, &quit_config, &[&delta, &gamma]);
}

#[test]
fn a_save_that_does_not_write_leaves_recent_unchanged() {
    let config = common::tree("no_write_recent_config");
    let seeded = vec![focusforge_gui::recent::RecentEntry {
        name: "seeded".to_string(),
        folder: config.join("elsewhere"),
        path: config.join("elsewhere").join("seeded.ffp"),
        opened_at: 1_700_000_000,
    }];
    focusforge_gui::recent::save(&config, &seeded).unwrap();
    let mut c = controller_with_frames("no_write_recent", 2);
    c.install_recent(seeded, config.clone());
    fuse_and_settle(&mut c);
    let rows = c.recent_rows(0);
    let bytes = std::fs::read(config.join("settings.toml")).unwrap();

    assert!(!common::save_and_settle(&mut c, |_| None));
    let absent = common::tree("no_write_recent_out")
        .join("absent")
        .join("x.ffp");
    assert!(!common::save_and_settle(&mut c, |_| Some(absent.clone())));

    assert_eq!(c.recent_rows(0), rows);
    assert_eq!(std::fs::read(config.join("settings.toml")).unwrap(), bytes);
}

#[test]
fn an_unwritable_recent_list_does_not_fail_the_save() {
    let config = common::tree("unwritable_recent").join("config");
    std::fs::write(&config, b"a file where the directory belongs").unwrap();
    let target = common::tree("unwritable_recent_out").join("kept.ffp");
    let mut c = controller_with_frames("unwritable_recent_tab", 2);
    c.install_recent(vec![], config);
    fuse_and_settle(&mut c);

    assert!(common::save_and_settle(&mut c, |_| Some(target.clone())));
    assert!(target.is_file());
    assert_eq!(c.project_tabs()[0].title, "kept");
    assert_eq!(recent_pairs(&c), [saved_row(&target)]);
}

#[test]
fn a_project_saved_outside_its_frames_reopens_without_a_missing_card() {
    let mut c = controller_with_frames("saved_outside", 3);
    fuse_and_settle(&mut c);
    let target = common::tree("saved_outside_out").join("away.ffp");
    assert!(common::save_and_settle(&mut c, |_| Some(target.clone())));
    for source in &Project::open(&target).unwrap().manifest().sources {
        assert_eq!(source.resolution, project::SourceResolution::AsGiven);
    }

    let mut whole = AppController::new();
    common::open_and_settle(&mut whole, std::slice::from_ref(&target));
    assert_eq!(whole.project_tabs().len(), 1);
    assert!(whole.sources_notice().is_none());
    assert!(whole.gallery_failure_kind(0).is_none());

    std::fs::remove_file(frames_dir("saved_outside").join("00.tif")).unwrap();
    let mut short = AppController::new();
    common::open_and_settle(&mut short, std::slice::from_ref(&target));
    assert!(short.sources_notice().is_some());
    assert_eq!(short.gallery_failure_kind(0), Some("sources-missing"));
}

/// Three tabs in order: never saved, opened (saved once, then fused again so
/// it holds an unsaved checkpoint), never saved. Tab 0 is selected.
fn controller_with_an_opened_tab_between(outer: &str) -> AppController {
    let mut controller = controller_with_two_tabs(outer);
    open_mantis64_tab(&mut controller, &format!("{outer}_c"), 2);
    controller.select_project(1);
    fuse_and_settle(&mut controller);
    save_to_proposed(&mut controller);
    fuse_and_settle(&mut controller);
    for index in [0, 2] {
        controller.select_project(index);
        fuse_and_settle(&mut controller);
    }
    controller.select_project(0);
    controller
}

#[test]
fn save_and_export_dialogs_run_unlocked_for_saves() {
    use std::sync::Arc;

    // Save project on a never-saved tab.
    let mut controller = controller_with_frames("dialog_unlocked_save", 2);
    fuse_and_settle(&mut controller);
    let controller = Arc::new(Mutex::new(controller));
    let Some(SaveAsk::Ask(id, proposed)) = controller.lock().unwrap().save_active_request() else {
        panic!("a never-saved tab asks where to save");
    };
    assert!(controller.try_lock().is_ok(), "the dialog runs unlocked");
    let chosen = common::tree("dialog_unlocked_save_elsewhere").join("renamed.ffp");
    assert_ne!(chosen.file_name(), proposed.file_name());
    {
        let mut c = controller.lock().unwrap();
        assert!(c.save_project_chosen(id, chosen.clone()));
        assert!(c.finish_saves());
    }
    assert!(chosen.is_file());
    assert!(!proposed.exists(), "nothing is written at the proposal");

    // The close guard's "Save and close".
    let mut controller = controller_with_two_tabs("dialog_unlocked_close");
    fuse_and_settle(&mut controller);
    controller.request_close(0);
    let controller = Arc::new(Mutex::new(controller));
    let GuardSecondary::Close(SaveAsk::Ask(id, proposed)) =
        controller.lock().unwrap().close_guard_secondary_request()
    else {
        panic!("the close question asks where the never-saved tab saves");
    };
    assert!(controller.try_lock().is_ok(), "the dialog runs unlocked");
    let chosen = common::tree("dialog_unlocked_close_elsewhere").join("renamed.ffp");
    {
        let mut c = controller.lock().unwrap();
        assert!(c.save_and_close_chosen(id, Some(chosen.clone())));
        assert!(c.finish_saves());
        assert_eq!(c.project_tabs().len(), 1, "the saved tab closed");
    }
    assert!(chosen.is_file());
    assert!(!proposed.exists());

    // Save all and quit: one request per never-saved tab, all unlocked.
    let controller = Arc::new(Mutex::new(controller_with_an_opened_tab_between(
        "dialog_unlocked_all",
    )));
    controller.lock().unwrap().window_close();
    let GuardSecondary::Quit(requests) = controller.lock().unwrap().close_guard_secondary_request()
    else {
        panic!("the quit question asks for the never-saved tabs");
    };
    assert_eq!(requests.len(), 2);
    let elsewhere = common::tree("dialog_unlocked_all_elsewhere");
    let mut chosen = Vec::new();
    for (n, (id, proposed)) in requests.iter().enumerate() {
        assert!(controller.try_lock().is_ok(), "each dialog runs unlocked");
        let path = elsewhere.join(format!("renamed-{n}.ffp"));
        assert_ne!(path.file_name(), proposed.file_name());
        chosen.push((*id, path));
    }
    {
        let mut c = controller.lock().unwrap();
        assert!(c.save_all_and_quit_chosen(&chosen));
        assert!(c.finish_saves());
    }
    for (_, path) in &chosen {
        assert!(path.is_file(), "{} must be written", path.display());
    }
}

#[test]
fn save_all_and_quit_chains_its_dialogs() {
    let outer = "save_all_chain";
    let mut controller = controller_with_an_opened_tab_between(outer);
    let events = record_events(&mut controller);
    let elsewhere = common::tree(&format!("{outer}_elsewhere"));
    controller.window_close();
    let requests = controller.save_all_requests();
    assert_eq!(
        requests.len(),
        2,
        "the opened tab between them asks nothing: {requests:?}"
    );
    assert!(
        requests[0].1.starts_with(frames_dir(&format!("{outer}_a")))
            && requests[1].1.starts_with(frames_dir(&format!("{outer}_c"))),
        "tab order: {requests:?}"
    );
    let ids = [requests[0].0, requests[1].0];
    assert!(controller.project_tabs()[1].unsaved);
    let (a, c) = (elsewhere.join("a.ffp"), elsewhere.join("c.ffp"));
    assert!(controller.save_all_and_quit_chosen(&[(ids[0], a.clone()), (ids[1], c.clone())]));
    assert!(controller.finish_saves());
    assert!(a.is_file() && c.is_file());
    assert!(
        !controller.project_tabs()[1].unsaved,
        "the opened tab appended to its own file"
    );
    assert_eq!(count_of(&events, ShellEvent::WindowCloseRequested), 1);

    // Declined on the second dialog: the tabs before it are saved, the
    // window stays open and the quit is cancelled.
    let outer = "save_all_chain_declined";
    let mut controller = controller_with_an_opened_tab_between(outer);
    let events = record_events(&mut controller);
    let elsewhere = common::tree(&format!("{outer}_elsewhere"));
    controller.window_close();
    let requests = controller.save_all_requests();
    let a = elsewhere.join("a.ffp");
    assert!(!controller.save_all_and_quit_chosen(&[(requests[0].0, a.clone())]));
    controller.finish_saves();
    assert!(a.is_file(), "the first tab saved");
    assert!(
        !controller.project_tabs()[1].unsaved,
        "the opened tab before the declined one saved"
    );
    assert_eq!(count_of(&events, ShellEvent::WindowCloseRequested), 0);
    assert!(controller.pending_quit_copy().is_none());
    assert_eq!(controller.project_tabs().len(), 3);
}

#[test]
fn stale_dialog_answer_is_dropped_for_saves() {
    let outer = "stale_dialog_saves";
    let elsewhere = common::tree(&format!("{outer}_elsewhere"));
    let target = |name: &str| elsewhere.join(name);

    // Tab closed while the save dialog was up.
    let mut controller = controller_with_two_tabs(&format!("{outer}_tab"));
    fuse_and_settle(&mut controller);
    let Some(SaveAsk::Ask(id, _)) = controller.save_active_request() else {
        panic!("a never-saved tab asks");
    };
    controller.request_close(0);
    controller.close_without_saving();
    assert!(!controller.save_project_chosen(id, target("closed-tab.ffp")));
    assert!(!controller.save_in_flight());
    assert!(!target("closed-tab.ffp").exists());

    // Close question answered "Close without saving" while the dialog was up.
    let mut controller = controller_with_two_tabs(&format!("{outer}_without"));
    fuse_and_settle(&mut controller);
    controller.request_close(0);
    let Some(SaveAsk::Ask(id, _)) = controller.save_and_close_request() else {
        panic!("the close question asks");
    };
    controller.close_without_saving();
    assert!(!controller.save_and_close_chosen(id, Some(target("without.ffp"))));
    assert!(!controller.save_in_flight());
    assert!(!target("without.ffp").exists());

    // Close question cancelled while the dialog was up: the tab stays.
    let mut controller = controller_with_two_tabs(&format!("{outer}_cancel"));
    fuse_and_settle(&mut controller);
    controller.request_close(0);
    let Some(SaveAsk::Ask(id, _)) = controller.save_and_close_request() else {
        panic!("the close question asks");
    };
    controller.cancel_close();
    assert!(!controller.save_and_close_chosen(id, Some(target("cancelled.ffp"))));
    assert!(!controller.save_in_flight());
    assert!(!target("cancelled.ffp").exists());
    assert_eq!(controller.project_tabs().len(), 2);

    // Quit question cancelled while the dialogs were up: no queue, no quit.
    let mut controller = controller_with_an_opened_tab_between(&format!("{outer}_quit"));
    let events = record_events(&mut controller);
    controller.window_close();
    let requests = controller.save_all_requests();
    controller.close_guard_cancelled();
    let chosen: Vec<_> = requests
        .iter()
        .enumerate()
        .map(|(n, (id, _))| (*id, target(&format!("quit-{n}.ffp"))))
        .collect();
    assert!(!controller.save_all_and_quit_chosen(&chosen));
    assert!(!controller.save_in_flight());
    assert!(chosen.iter().all(|(_, path)| !path.exists()));
    assert_eq!(count_of(&events, ShellEvent::WindowCloseRequested), 0);

    // A cancelled close dialog clears the question and keeps the tab open.
    let mut controller = controller_with_two_tabs(&format!("{outer}_none"));
    fuse_and_settle(&mut controller);
    controller.request_close(0);
    let Some(SaveAsk::Ask(id, _)) = controller.save_and_close_request() else {
        panic!("the close question asks");
    };
    assert!(!controller.save_and_close_chosen(id, None));
    assert!(controller.pending_close().is_none());
    assert_eq!(controller.project_tabs().len(), 2);

    // A cancelled quit dialog cancels the quit, without any save.
    let mut controller = controller_with_an_opened_tab_between(&format!("{outer}_quit_none"));
    let events = record_events(&mut controller);
    controller.window_close();
    assert!(!controller.save_all_and_quit_chosen(&[]));
    assert!(controller.pending_quit_copy().is_none());
    assert_eq!(count_of(&events, ShellEvent::WindowCloseRequested), 0);
}

// ---------------------------------------------------------------------
// The Composite pane's stage view follows the run.
// ---------------------------------------------------------------------

/// Every distinct stage view the active tab showed from now until the run
/// settles, in order.
fn watch_pane(controller: &mut AppController, timeout: Duration) -> Vec<Option<job::StageView>> {
    let start = Instant::now();
    let mut seen: Vec<Option<job::StageView>> = Vec::new();
    loop {
        let view = controller.stage_view(Instant::now());
        if seen.last() != Some(&view) {
            seen.push(view);
        }
        if controller.settle_job().is_some() || !controller.work_pending() {
            common::settle_session(controller);
            return seen;
        }
        assert!(
            start.elapsed() < timeout,
            "the run did not settle within {timeout:?}"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// Polls the pane until `wanted` holds of its view, returning it.
fn wait_for_pane(
    controller: &AppController,
    wanted: impl Fn(&Option<job::StageView>) -> bool,
) -> Option<job::StageView> {
    let start = Instant::now();
    loop {
        let view = controller.stage_view(Instant::now());
        if wanted(&view) {
            return view;
        }
        assert!(
            start.elapsed() < Duration::from_secs(60),
            "the pane never showed the wanted view; last: {}",
            describe(&view)
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// An aligned frame is in the pane.
fn aligned_frame(view: &Option<job::StageView>) -> bool {
    matches!(view, Some(job::StageView::Picture(image)) if image.frame.is_some())
}

/// A result with tiles still to fuse is in the pane.
fn growing(view: &Option<job::StageView>) -> bool {
    matches!(view, Some(job::StageView::Picture(image)) if image.frame.is_none() && unfused(image) > 0)
}

/// A view in a few words; the pixels stay out of failure messages.
fn describe(view: &Option<job::StageView>) -> String {
    match view {
        None => "nothing".to_string(),
        Some(job::StageView::Placeholder { title, .. }) => format!("card {title:?}"),
        Some(job::StageView::Picture(image)) => format!(
            "image {:?} frame {:?} tiles {} fading {}",
            image.label,
            image.frame,
            image.tiles.len(),
            image.fading
        ),
    }
}

fn is_card(view: &Option<job::StageView>, wanted: TextKey) -> bool {
    matches!(view, Some(job::StageView::Placeholder { title, .. }) if *title == wanted)
}

/// The stage each image in `seen` belongs to: an aligned frame or the composite.
fn image_stages(seen: &[Option<job::StageView>]) -> Vec<u8> {
    seen.iter()
        .filter_map(|view| match view {
            Some(job::StageView::Picture(image)) if image.frame.is_some() => Some(1),
            Some(job::StageView::Picture(_)) => Some(3),
            _ => None,
        })
        .collect()
}

fn card_text(view: &Option<job::StageView>) -> Option<(TextKey, &'static str)> {
    match view {
        Some(job::StageView::Placeholder { title, body }) => Some((*title, body)),
        _ => None,
    }
}

fn images(seen: &[Option<job::StageView>]) -> Vec<&job::StageImage> {
    seen.iter()
        .filter_map(|view| match view {
            Some(job::StageView::Picture(image)) => Some(image),
            _ => None,
        })
        .collect()
}

fn unfused(image: &job::StageImage) -> usize {
    image.tiles.iter().filter(|mark| !mark.front).count()
}

fn all_previews() -> focusforge_core::display::PreviewKinds {
    focusforge_core::display::PreviewKinds {
        aligned_frame: true,
        composite: true,
        heat: true,
    }
}

/// An 8 x 8 preview of `kind`, its left half content when it is a composite.
fn small_preview(
    kind: focusforge_core::display::PreviewKind,
) -> focusforge_core::display::StagePreview {
    let mut rgba = vec![255; 8 * 8 * 4];
    if matches!(kind, focusforge_core::display::PreviewKind::Composite) {
        for (i, pixel) in rgba.chunks_mut(4).enumerate() {
            pixel[3] = if i % 8 < 4 { 255 } else { 0 };
        }
    }
    let tiles: Vec<Rect> = if matches!(
        kind,
        focusforge_core::display::PreviewKind::AlignedFrame { .. }
    ) {
        Vec::new()
    } else {
        vec![Rect::new(0, 0, 4, 8), Rect::new(4, 0, 4, 8)]
    };
    focusforge_core::display::StagePreview {
        kind,
        width: 8,
        height: 8,
        rgba,
        extent: Rect::new(0, 0, 8, 8),
        tiles: tiles.into(),
    }
}

#[test]
fn stage_view_follows_the_running_stage() {
    // Aligning: real alignment, one aligned frame after another.
    let mut controller =
        common::controller_with_frames_from("mantis-512", "stage_follows_align", 2);
    let hold = Arc::new(job::AlignHold::default());
    controller.hold_alignment_for_test(Arc::clone(&hold));
    assert!(controller.start_fuse());
    let first = controller.stage_view(Instant::now());
    assert!(
        is_card(&first, TextKey::StageCardPreparing),
        "before the first aligned frame the pane reads Preparing: {}",
        describe(&first)
    );
    hold.pass();
    let held = wait_for_pane(&controller, aligned_frame);
    hold.open();
    let mut seen = vec![held];
    seen.extend(watch_pane(&mut controller, Duration::from_secs(300)));
    let ranks = image_stages(&seen);
    assert!(
        ranks.windows(2).all(|pair| pair[0] <= pair[1]),
        "the pane went back to an earlier stage: {ranks:?}"
    );
    let aligned: Vec<&job::StageImage> = images(&seen)
        .into_iter()
        .filter(|image| image.frame.is_some())
        .collect();
    assert!(!aligned.is_empty(), "no aligned frame was ever shown");
    for image in aligned {
        let frame = image.frame.expect("filtered to aligned frames");
        assert!(frame < 2, "frame {frame} is not a frame of the run");
        assert_eq!(
            image.label,
            Text::new(TextKey::PaneAligned).value(format!("{frame:02}.tif"))
        );
        assert!(image.tiles.is_empty());
    }

    // Fusing: the result grows tile by tile, and another active tab reads
    // nothing.
    let mut controller = common::tiled_controller("stage_follows_fuse", 2);
    let other = common::tree("stage_follows_other_frames");
    for i in 0..2 {
        copy_frame(&other, &format!("{i:02}.tif"), i);
    }
    assert!(matches!(
        common::open_and_settle(&mut controller, &[other]),
        OpenOutcome::Opened(_)
    ));
    controller.select_project(0);
    controller.hold_fuse_after_for_test(Some(1));
    assert!(controller.start_fuse());
    controller.select_project(1);
    assert!(
        controller.stage_view(Instant::now()).is_none(),
        "another active tab shows no stage view"
    );
    controller.select_project(0);
    let held = wait_for_pane(&controller, growing);
    controller.hold_fuse_after_for_test(None);
    let mut seen = vec![held];
    seen.extend(watch_pane(&mut controller, Duration::from_secs(300)));
    let fusing: Vec<&job::StageImage> = images(&seen)
        .into_iter()
        .filter(|image| image.frame.is_none() && !image.tiles.is_empty())
        .collect();
    assert!(
        fusing.iter().any(|image| unfused(image) > 0),
        "no growing result was ever shown among {} images",
        images(&seen).len()
    );
    assert!(
        fusing
            .windows(2)
            .all(|pair| unfused(pair[1]) <= unfused(pair[0])),
        "the unfused tiles grew back"
    );
    for image in &fusing {
        assert_eq!(image.label, Text::new(TextKey::PaneComposite));
    }
    let landed = controller.stage_view(Instant::now());
    let Some(job::StageView::Picture(mosaic)) = landed else {
        panic!(
            "the finished mosaic stays until it is drawn: {}",
            describe(&landed)
        );
    };
    assert!(mosaic.tiles.is_empty() && !mosaic.fading);
}

#[test]
fn stage_view_clears_when_the_result_lands() {
    let mut controller = controller_with_frames("stage_lands", 3);
    assert!(controller.start_fuse());
    common::wait_for_settle(&mut controller, Duration::from_secs(120))
        .expect("the run lands its planes");
    let settled = Instant::now();
    assert!(controller.composite_ready());
    assert!(!controller.job_running());

    let Some(job::StageView::Picture(mosaic)) = controller.stage_view(settled) else {
        panic!("the mosaic stays on screen after the result lands");
    };
    assert_eq!(mosaic.label, Text::new(TextKey::PaneComposite));
    assert!(mosaic.tiles.is_empty() && !mosaic.fading);
    let pixels = Arc::clone(&mosaic.pixels);
    drop(mosaic);

    // Nothing hides the mosaic before the composite is drawn, however late.
    let Some(job::StageView::Picture(held)) =
        controller.stage_view(settled + Duration::from_secs(10))
    else {
        panic!("the mosaic stays until the composite is drawn");
    };
    assert!(!held.fading);
    drop(held);
    assert!(controller.landing_pending(settled));

    // Once drawn the mosaic fades for 400 ms, then nothing is left.
    let drawn = settled + Duration::from_millis(100);
    controller.composite_drawn(drawn);
    let fading = controller.stage_view(drawn + job::LANDING_FADE - Duration::from_millis(1));
    assert!(
        matches!(&fading, Some(job::StageView::Picture(image)) if image.fading),
        "the mosaic fades over the drawn composite: {}",
        describe(&fading)
    );
    drop(fading);
    let gone = drawn + job::LANDING_FADE;
    assert!(controller.stage_view(gone).is_none());
    assert!(!controller.landing_pending(gone));
    assert_eq!(
        Arc::strong_count(&pixels),
        1,
        "a preview buffer outlived the landing"
    );
}

#[test]
fn stage_view_clears_on_cancel_and_failure() {
    let far = || Instant::now() + Duration::from_secs(60);

    // Cancel during alignment, with an aligned frame on screen.
    let mut controller = common::controller_with_frames_from("mantis-512", "stage_cancel_align", 2);
    let hold = Arc::new(job::AlignHold::default());
    controller.hold_alignment_for_test(Arc::clone(&hold));
    assert!(controller.start_fuse());
    hold.pass();
    wait_for_pane(&controller, aligned_frame);
    controller.cancel_fuse();
    hold.open();
    common::wait_for_settle(&mut controller, Duration::from_secs(120));
    assert!(controller.stage_view(far()).is_none());
    assert!(!controller.composite_ready());

    // Cancel during fusion of a first run, with the result half grown.
    let mut controller = common::tiled_controller("stage_cancel_fuse", 2);
    controller.hold_fuse_after_for_test(Some(1));
    assert!(controller.start_fuse());
    wait_for_pane(&controller, growing);
    controller.cancel_fuse();
    common::wait_for_settle(&mut controller, Duration::from_secs(120));
    let view = controller.stage_view(far());
    assert!(
        view.is_none(),
        "after the cancel the pane shows {}; the run is {:?}",
        describe(&view),
        controller.job_view().state
    );
    assert!(
        !controller.composite_ready(),
        "a first run cancelled keeps the Not fused yet card"
    );

    // Cancel during fusion of a re-fuse: the old composite stays untouched.
    let mut controller = common::tiled_controller("stage_cancel_refuse", 2);
    assert!(controller.start_fuse());
    common::wait_for_settle(&mut controller, Duration::from_secs(120));
    let checkpoints = controller.checkpoint_count();
    assert_eq!(checkpoints, Some(1));
    controller.hold_fuse_after_for_test(Some(1));
    assert!(controller.start_fuse());
    wait_for_pane(&controller, growing);
    controller.cancel_fuse();
    common::wait_for_settle(&mut controller, Duration::from_secs(120));
    assert!(
        controller.stage_view(far()).is_none(),
        "the cancelled re-fuse left an image in the pane"
    );
    assert_eq!(controller.checkpoint_count(), checkpoints);
    assert!(controller.composite_ready());

    // A run that fails on an unreadable frame.
    let mut controller = controller_with_an_unreadable_frame("stage_failure");
    assert!(controller.start_fuse());
    common::wait_for_settle(&mut controller, Duration::from_secs(60));
    assert!(matches!(
        controller.job_view().state,
        job::RunState::Failed(_)
    ));
    assert!(controller.stage_view(far()).is_none());
    assert!(!controller.composite_ready());
}

/// The mosaic of a parked run, taken from the pane at `now`.
fn parked_mosaic(controller: &AppController, now: Instant) -> job::StageImage {
    match controller.stage_view(now) {
        Some(job::StageView::Picture(image)) => image,
        other => panic!(
            "the parked run's mosaic is in the pane: {}",
            describe(&other)
        ),
    }
}

#[test]
fn stage_view_clears_on_discard() {
    let far = || Instant::now() + job::LANDING_FADE * 4;

    let (mut controller, _) = parked_controller("stage_discard");
    let pixels = Arc::clone(&parked_mosaic(&controller, Instant::now()).pixels);
    controller.discard_fused();
    let view = controller.stage_view(Instant::now());
    assert!(
        view.is_none(),
        "the discarded run left {} in the pane",
        describe(&view)
    );
    assert!(controller.stage_view(far()).is_none());
    assert!(!controller.landing_pending(Instant::now()));
    assert_eq!(
        Arc::strong_count(&pixels),
        1,
        "a preview buffer outlived the discard"
    );
    // Nothing left to discard, and no landing to clear.
    controller.discard_fused();

    // Another tab's landing is not this run's to clear.
    let (mut controller, _) = parked_controller("stage_discard_other_tab");
    let other = common::tree("stage_discard_other_tab_second_frames");
    write_synthetic_frame(&other.join("00.tif"), 64, false);
    write_synthetic_frame(&other.join("01.tif"), 64, false);
    assert!(matches!(
        common::open_and_settle(&mut controller, &[other]),
        OpenOutcome::Opened(_)
    ));
    controller.set_align_algorithm("dummy-align");
    assert!(controller.start_fuse());
    common::wait_for_settle(&mut controller, Duration::from_secs(60))
        .expect("the second tab's run lands its planes");
    controller.select_project(0);
    controller.discard_fused();
    controller.select_project(1);
    let view = controller.stage_view(Instant::now());
    assert!(
        matches!(view, Some(job::StageView::Picture(_))),
        "discarding tab 0's run cleared tab 1's landing: {}",
        describe(&view)
    );
}

#[test]
fn stage_view_while_a_run_is_parked() {
    let drawn = |controller: &mut AppController| {
        let at = Instant::now();
        controller.composite_drawn(at);
        at
    };
    let long_after = |at: Instant| at + job::LANDING_FADE * 4;

    // A first fuse: the mosaic stays whatever the canvas draws, until Keep.
    let (mut controller, _) = parked_controller("stage_parked_first");
    let at = drawn(&mut controller);
    let held = parked_mosaic(&controller, long_after(at));
    assert!(
        !held.fading,
        "a parked run's mosaic fades before the decision"
    );
    drop(held);
    controller
        .keep_fused()
        .expect("a parked run is there to keep");
    let at = drawn(&mut controller);
    assert!(
        matches!(
            controller.stage_view(at + job::LANDING_FADE / 2),
            Some(job::StageView::Picture(image)) if image.fading
        ),
        "after Keep the mosaic fades over the kept composite"
    );
    assert!(controller.stage_view(long_after(at)).is_none());
    assert!(!controller.landing_pending(long_after(at)));

    // A re-fuse: the old composite redrawing underneath changes nothing.
    let mut controller = controller_with_unalignable_frames("stage_parked_refuse");
    controller.set_align_algorithm("dummy-align");
    assert!(controller.start_fuse());
    common::wait_for_settle(&mut controller, Duration::from_secs(60))
        .expect("the first run lands its planes");
    assert_eq!(controller.checkpoint_count(), Some(1));
    controller.set_align_algorithm("pyramidal-ecc");
    assert!(controller.start_fuse());
    assert!(common::wait_for_settle(&mut controller, Duration::from_secs(60)).is_none());
    assert!(controller.pending_divergence().is_some());
    assert!(controller.composite_ready(), "the old composite is there");
    let at = drawn(&mut controller);
    assert!(!parked_mosaic(&controller, long_after(at)).fading);
    controller
        .keep_fused()
        .expect("a parked run is there to keep");
    let at = drawn(&mut controller);
    assert!(controller.stage_view(long_after(at)).is_none());
}

#[test]
fn stage_view_shows_no_stale_image() {
    use focusforge_core::display::PreviewKind;
    use focusforge_core::pipeline::{AlignSource, RunStage};

    let now = Instant::now;
    let view = |observer: &job::GuiObserver, has_composite| {
        observer.stage_view(observer.last_progress().as_ref(), has_composite)
    };

    // Within a run: the fuse stage clears the aligned frame.
    let observer = job::GuiObserver::with_previews(all_previews(), job::HeatRamp::default());
    observer.stage(RunStage::Align {
        frames: 3,
        source: AlignSource::Computed,
    });
    observer.tick(&align_progress(1, 3));
    observer.preview(&small_preview(PreviewKind::AlignedFrame { frame: 1 }));
    assert!(matches!(
        view(&observer, false),
        Some(job::StageView::Picture(image)) if image.frame == Some(1)
    ));
    observer.stage(RunStage::Fuse);
    observer.tick(&fuse_progress(0, 4));
    assert_eq!(
        card_text(&view(&observer, false)),
        Some((TextKey::PhaseFusing, "")),
        "fusion before the first preview shows no aligned frame"
    );
    assert!(
        view(&observer, true).is_none(),
        "a re-fuse leaves its composite"
    );

    // A cached or resumed alignment drops the frame and says why.
    for source in [AlignSource::Cached, AlignSource::Resumed] {
        let observer = job::GuiObserver::with_previews(all_previews(), job::HeatRamp::default());
        observer.preview(&small_preview(PreviewKind::AlignedFrame { frame: 2 }));
        observer.stage(RunStage::Align { frames: 3, source });
        observer.tick(&align_progress(0, 0));
        assert_eq!(
            card_text(&view(&observer, false)),
            Some((TextKey::StageCardAligned, "")),
            "{source:?}"
        );
    }

    // Across runs: the second run's first image is never the first run's last.
    let mut controller = controller_with_frames("stage_stale", 3);
    controller.set_slow_run(1, Duration::from_secs(2));
    assert!(controller.start_fuse());
    let first_run = watch_pane(&mut controller, Duration::from_secs(120));
    let ranks = image_stages(&first_run);
    assert!(
        ranks.windows(2).all(|pair| pair[0] <= pair[1]),
        "the first run went back to an earlier stage: {ranks:?}"
    );
    let fusing_card = first_run
        .iter()
        .position(|view| is_card(view, TextKey::PhaseFusing));
    let first_image = first_run
        .iter()
        .position(|view| matches!(view, Some(job::StageView::Picture(_))))
        .expect("the first run shows its result");
    assert!(
        fusing_card.is_some_and(|card| card < first_image),
        "fusion before the first preview shows the Fusing card"
    );
    let Some(job::StageView::Picture(last)) = controller.stage_view(now()) else {
        panic!("the first run leaves its mosaic");
    };
    assert!(controller.start_fuse());
    assert!(
        controller.stage_view(now()).is_none(),
        "a re-fuse shows nothing until its first preview"
    );
    let second_run = watch_pane(&mut controller, Duration::from_secs(120));
    let before_image = second_run
        .iter()
        .take_while(|view| !matches!(view, Some(job::StageView::Picture(_))))
        .count();
    assert!(second_run[..before_image].iter().all(Option::is_none));
    for image in images(&second_run) {
        assert!(
            !Arc::ptr_eq(&image.pixels, &last.pixels),
            "the second run showed the first run's last image"
        );
    }
}

/// The samples of the composite file at `path`.
fn composite_samples(path: &Path) -> (u32, u32, Vec<u16>) {
    use focusforge_core::io::TiffStack;
    let stack = TiffStack::open_files(&[path.to_path_buf()]).expect("the composite opens");
    let (width, height) = stack.dimensions();
    let samples = stack
        .read_tile(0, Rect::new(0, 0, width, height))
        .expect("the composite reads")
        .samples;
    (width, height, samples)
}

fn file_names(dir: &Path) -> Vec<std::ffi::OsString> {
    let mut names: Vec<_> = std::fs::read_dir(dir)
        .expect("the directory lists")
        .map(|entry| entry.expect("an entry").file_name())
        .collect();
    names.sort();
    names
}

#[test]
fn stage_view_writes_nothing_and_keeps_the_composite_identical() {
    let mut controller = controller_with_frames("stage_writes_a", 3);
    controller.set_fuse_algorithm("laplacian");
    let frames_dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("stage_writes_a_frames");
    let scratch_a = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("stage_writes_a_scratch");
    let before = listing(&frames_dir);
    let mut request = controller
        .job_request_for(0)
        .expect("the tab has a request");
    assert!(controller.start_fuse());
    let seen = watch_pane(&mut controller, Duration::from_secs(120));
    assert!(
        !images(&seen).is_empty(),
        "the run showed no stage image, so nothing was subscribed"
    );
    let shown = controller
        .held_checkpoints()
        .last()
        .cloned()
        .expect("the run holds its checkpoint");
    assert_eq!(
        listing(&frames_dir),
        before,
        "the run wrote beside its frames"
    );
    assert!(
        listing(&scratch_a)
            .iter()
            .all(|path| path.extension().is_none_or(|ext| ext != "ffp")),
        "a first run writes no project file"
    );

    // The same request through the same worker with nothing subscribed.
    request.hold_dir = common::tree("stage_writes_b_hold");
    request.scratch_root = common::tree("stage_writes_b_scratch");
    request.staging_key = "stage-writes-b".to_string();
    let algorithms = job::resolve_request(&request).expect("the algorithms resolve");
    let outcome = job::spawn(
        request,
        algorithms,
        focusforge_core::job::JobControl::new(),
        Arc::new(job::GuiObserver::new()),
    )
    .join()
    .expect("the worker does not panic")
    .expect("the run completes");
    let FuseOutcome::Completed(report) = outcome else {
        panic!("the run was not cancelled");
    };
    let pipeline::FuseProduct::Held(plain) = &report.product else {
        panic!("a hold request reports a held checkpoint");
    };

    assert!(
        composite_samples(&shown.composite) == composite_samples(&plain.composite),
        "the subscription changed the composite"
    );
    // The window compresses its held composite on its own; the worker leaves
    // the plain file.
    let mut shown_files = file_names(
        shown
            .composite
            .parent()
            .expect("a held composite has a directory"),
    );
    shown_files.retain(|name| name != "composite.zst");
    assert_eq!(
        shown_files,
        file_names(
            plain
                .composite
                .parent()
                .expect("a held composite has a directory")
        ),
        "the subscription changed the held files"
    );
}

#[test]
fn stage_view_leaves_the_bottom_bar_unchanged() {
    use focusforge_core::display::PreviewKind;
    use focusforge_core::pipeline::{AlignSource, RunStage};

    let plain = job::GuiObserver::new();
    let shown = job::GuiObserver::with_previews(all_previews(), job::HeatRamp::default());
    let bar = |observer: &job::GuiObserver| {
        let progress = observer.last_progress();
        let running = job::RunState::Running;
        (
            format!("{progress:?}"),
            job::stage_word(&running, progress.as_ref()),
            job::progress_text(&running, progress.as_ref()),
            job::phase_line(&running, progress.as_ref()),
            job::bar_fraction(progress.as_ref()),
        )
    };
    let step = |event: &dyn Fn(&job::GuiObserver), previews: &[PreviewKind]| {
        event(&plain);
        event(&shown);
        for kind in previews {
            shown.preview(&small_preview(*kind));
        }
        assert_eq!(bar(&plain), bar(&shown));
    };

    step(
        &|o| {
            o.stage(RunStage::Prepare {
                frames: 3,
                units: 3,
                source: focusforge_core::pipeline::PrepareSource::Computed,
            });
        },
        &[],
    );
    step(
        &|o| {
            o.stage(RunStage::Align {
                frames: 3,
                source: AlignSource::Computed,
            })
        },
        &[],
    );
    step(
        &|o| o.tick(&align_progress(1, 3)),
        &[PreviewKind::AlignedFrame { frame: 1 }],
    );
    step(
        &|o| o.tick(&align_progress(3, 3)),
        &[PreviewKind::AlignedFrame { frame: 2 }],
    );
    step(&|o| o.stage(RunStage::Fuse), &[]);
    step(
        &|o| o.tick(&fuse_progress(1, 4)),
        &[PreviewKind::Composite, PreviewKind::Heat],
    );
    step(
        &|o| o.tick(&fuse_progress(4, 4)),
        &[PreviewKind::Composite, PreviewKind::Heat],
    );
    step(&|o| o.stage(RunStage::Seal), &[]);
    step(&|o| o.stage(RunStage::Finished), &[]);
}

#[cfg(feature = "gpu-tests")]
#[test]
fn stage_view_on_the_gpu_path_shows_no_stale_image() {
    let mut controller = controller_with_frames("stage_gpu", 3);
    controller.set_gpu_fusion(true);
    assert!(controller.start_fuse());
    let line = wait_for_backend_line(&controller, Duration::from_secs(120));
    assert!(
        line.starts_with("fusion backend: gpu — "),
        "the run must resolve the GPU path: {line}"
    );
    let seen = watch_pane(&mut controller, Duration::from_secs(300));
    let ranks = image_stages(&seen);
    assert!(
        ranks.windows(2).all(|pair| pair[0] <= pair[1]),
        "an image of an earlier stage showed after a later one: {ranks:?}"
    );
    assert!(
        matches!(
            controller.stage_view(Instant::now()),
            Some(job::StageView::Picture(_))
        ),
        "the GPU run leaves its mosaic"
    );
}

// ---------------------------------------------------------------------
// Edit sessions over a RAW project: an f32 document, three DNG frames.
// ---------------------------------------------------------------------

fn open_session(
    files: &RawFiles,
    composite: &Path,
    sources: &[PathBuf],
) -> Result<job::EditState, job::EditSessionError> {
    open_session_at(files, composite, sources, job::host_budget())
}

fn open_session_at(
    files: &RawFiles,
    composite: &Path,
    sources: &[PathBuf],
    budget: job::HostBudget,
) -> Result<job::EditState, job::EditSessionError> {
    job::open_edit_session(
        Some(&files.zmap),
        composite,
        job::FrameSource::Open {
            frames: sources.to_vec(),
            budget,
            precision: Default::default(),
        },
        Registration::default(),
        16,
        Vec::new(),
        Vec::new(),
        std::collections::HashMap::new(),
    )
}

#[test]
#[ignore = "measurement: median session-open time per stroke count"]
fn session_open_cost() {
    let files = raw_files("job_session_open_cost");
    let median_open = |strokes: usize| {
        let chain: Vec<Op> = (0..strokes)
            .map(|i| raw_stroke_in(BrushMode::Normal, (i % 2) as u16, (17, 10), 14.0))
            .collect();
        let mut times: Vec<Duration> = (0..5)
            .map(|_| {
                let start = Instant::now();
                open_chain(
                    Some(&files.zmap),
                    &files.composite,
                    raw_source(&files),
                    chain.clone(),
                    HashMap::new(),
                );
                start.elapsed()
            })
            .collect();
        times.sort();
        times[2]
    };
    println!("N   0: {:>10.3?}", median_open(0));
    for pair in [[10, 20], [20, 40], [50, 100], [100, 200]] {
        let [small, large] = pair.map(median_open);
        println!(
            "N {:>3} -> {:>3}: {:>10.3?} -> {:>10.3?}, ratio {:.2}",
            pair[0],
            pair[1],
            small,
            large,
            large.as_secs_f64() / small.as_secs_f64()
        );
    }
}

/// `files`' frames, opened fresh.
fn raw_source(files: &RawFiles) -> job::FrameSource {
    job::FrameSource::Open {
        frames: files.sources.clone(),
        budget: job::host_budget(),
        precision: Default::default(),
    }
}

/// A session over `composite` with 16 px resident tiles that replays `chain`.
fn open_chain(
    zmap: Option<&Path>,
    composite: &Path,
    source: job::FrameSource,
    chain: Vec<Op>,
    checkpoints: HashMap<String, job::CheckpointSource>,
) -> job::EditState {
    job::open_edit_session(
        zmap,
        composite,
        source,
        Registration::default(),
        16,
        Vec::new(),
        chain,
        checkpoints,
    )
    .expect("the session opens")
}

/// The reference replay: an empty session, then each op of `chain` rendered
/// over its footprint from the base under every op up to it, a render error
/// ignored and the first op whose footprint check fails ending it.
fn per_op_replay(
    zmap: Option<&Path>,
    composite: &Path,
    source: job::FrameSource,
    chain: &[Op],
    checkpoints: HashMap<String, job::CheckpointSource>,
) -> job::EditState {
    use focusforge_core::retouch::blend;

    let mut session = open_chain(zmap, composite, source, Vec::new(), checkpoints);
    let info = session.info();
    for (at, op) in chain.iter().enumerate() {
        let Ok(footprint) = blend::footprint(op, info) else {
            break;
        };
        if let Some(region) = footprint {
            let _ = session.render_region_now(&job::RegionRender {
                region,
                pre: job::PreImage::Base,
                ops: chain[..=at].to_vec(),
                ends_drag: false,
            });
        }
    }
    session
}

/// Every resident sample's bits over the whole map, a texel no install has
/// covered reading as a NaN no render produces.
fn resident_bits(session: &job::EditState) -> Vec<u32> {
    let whole = whole_of(session);
    let spp = session.sources.frame(0).samples_per_pixel as usize;
    let unfilled = f32::from_bits(0x7fc0_beef);
    let mut out = vec![unfilled; (whole.width * whole.height) as usize * spp];
    session.tiles.overlay_into(whole, &mut out);
    bits(&out)
}

/// Asserts that `opened` and `replayed` hold the same bits in every resident
/// sample and the same covered texels.
fn assert_same_resident(opened: &job::EditState, replayed: &job::EditState, case: &str) {
    let (got, expected) = (resident_bits(opened), resident_bits(replayed));
    let differ = got.iter().zip(&expected).filter(|(a, b)| a != b).count();
    assert_eq!(
        differ,
        0,
        "{case}: {differ} of {} samples differ",
        got.len()
    );
}

#[derive(Clone, Copy, PartialEq)]
enum Failure {
    Always,
    Once,
}

/// A frame reader that counts the pixel area it is asked for and fails the
/// reads of chosen frames, every time or only the first time.
struct CountingReader {
    inner: Arc<dyn FrameReader>,
    area: AtomicUsize,
    failing: Mutex<Vec<(usize, Failure)>>,
}

impl CountingReader {
    fn new(inner: Arc<dyn FrameReader>, failing: &[(usize, Failure)]) -> Arc<Self> {
        Arc::new(Self {
            inner,
            area: AtomicUsize::new(0),
            failing: Mutex::new(failing.to_vec()),
        })
    }

    fn serve(&self, frame: usize, rect: Rect) -> Result<(), AlgorithmError> {
        self.area
            .fetch_add((rect.width * rect.height) as usize, Ordering::Relaxed);
        let mut failing = self.failing.lock().unwrap();
        let Some(at) = failing.iter().position(|(failed, _)| *failed == frame) else {
            return Ok(());
        };
        if failing[at].1 == Failure::Once {
            failing.remove(at);
        }
        Err(AlgorithmError::Failed {
            algorithm: "counting reader".to_string(),
            detail: "injected read failure".to_string(),
        })
    }
}

impl TileReader for CountingReader {
    fn read_plain(&self, frame: usize, rect: Rect, out: &mut [u16]) -> Result<(), AlgorithmError> {
        self.serve(frame, rect)?;
        self.inner
            .read(ReadReq::plain(frame, rect), out.into())
            .map(drop)
    }

    fn sample_format(&self) -> SampleFormat {
        self.inner.sample_format()
    }

    fn read_plain_f32(
        &self,
        frame: usize,
        rect: Rect,
        out: &mut [f32],
    ) -> Result<(), AlgorithmError> {
        self.serve(frame, rect)?;
        self.inner
            .read(ReadReq::plain(frame, rect), out.into())
            .map(drop)
    }

    fn read(&self, req: ReadReq, out: ReadBuf<'_>) -> Result<Option<Vec<bool>>, AlgorithmError> {
        // A stepped read comes back here one whole row at a time.
        if req.step.get() > 1 {
            return derived_read(self, req, out);
        }
        self.serve(req.frame, req.rect)?;
        self.inner.read(req, out)
    }
}

impl FrameReader for CountingReader {
    fn len(&self) -> usize {
        self.inner.len()
    }

    fn dimensions(&self) -> (u32, u32) {
        self.inner.dimensions()
    }

    fn frame(&self, index: usize) -> &FrameDesc {
        self.inner.frame(index)
    }

    fn demosaics(&self) -> bool {
        self.inner.demosaics()
    }
}

/// `files`' frames behind a [`CountingReader`] failing as `failing` says.
fn counted_raw_source(files: &RawFiles, failing: &[(usize, Failure)]) -> Arc<CountingReader> {
    let frames = raw_source(files).into_reader().expect("the frames open");
    CountingReader::new(frames, failing)
}

#[test]
fn session_open_blends_each_stroke_once() {
    use focusforge_core::retouch::blend;

    let files = raw_files("job_session_open_blends_once");
    // Alternating frames, so no two neighbours share one source read.
    let chain: Vec<Op> = (0..40)
        .map(|i| raw_stroke_in(BrushMode::Normal, (i % 2) as u16, (17, 10), 6.0))
        .collect();
    let reader = counted_raw_source(&files, &[]);
    let session = open_chain(
        Some(&files.zmap),
        &files.composite,
        job::FrameSource::Reader(reader.clone()),
        chain.clone(),
        HashMap::new(),
    );
    let info = session.info();
    let grown: usize = chain
        .iter()
        .map(|op| {
            let footprint = blend::footprint(op, info)
                .unwrap()
                .expect("the stroke lies on the map");
            let grown = blend::grow(footprint, blend::read_margin(op, info).unwrap(), info);
            (grown.width * grown.height) as usize
        })
        .sum();
    let read = reader.area.load(Ordering::Relaxed);
    assert!(
        read <= grown,
        "the open read {read} px of source frames, more than the {grown} px \
         of its strokes' grown footprints"
    );
}

/// Chains over every brush mode: strokes apart, partly over each other, all
/// over one spot, and a Normal stroke under Detail strokes stepped so each
/// grows the read extent of the one before. `stroke(i, mode, at, radius)`
/// makes a chain's `i`-th stroke.
fn mode_chains(
    (width, height): (u32, u32),
    stroke: &dyn Fn(usize, BrushMode, (i32, i32), f32) -> Op,
) -> Vec<(&'static str, Vec<Op>)> {
    let modes = [
        BrushMode::Normal,
        BrushMode::Lighten,
        BrushMode::Darken,
        BrushMode::Detail,
    ];
    let (w, h) = (width as i32, height as i32);
    let radius = (width.min(height) as f32 / 6.0).max(2.0);
    let apart = (0..4)
        .map(|i| {
            let at = (
                (i as i32 % 2 * 2 + 1) * w / 4,
                (i as i32 / 2 * 2 + 1) * h / 4,
            );
            stroke(i, modes[i], at, radius)
        })
        .collect();
    let partly = (0..8)
        .map(|i| stroke(i, modes[i % 4], (w / 4 + i as i32 * w / 16, h / 2), radius))
        .collect();
    let full = (0..8)
        .map(|i| stroke(i, modes[i % 4], (w / 2, h / 2), radius))
        .collect();
    let detail = (0..6)
        .map(|i| {
            let mode = if i == 0 {
                BrushMode::Normal
            } else {
                BrushMode::Detail
            };
            stroke(i, mode, (w / 4 + i as i32 * 3, h / 2), radius)
        })
        .collect();
    vec![
        ("apart", apart),
        ("partly overlapping", partly),
        ("fully overlapping", full),
        ("Detail chain", detail),
    ]
}

#[test]
fn session_open_matches_the_per_op_replay() {
    let files = raw_files("job_session_open_matches_raw");
    let raw_stroke = |i: usize, mode, at, radius| raw_stroke_in(mode, (i % 2) as u16, at, radius);
    for (name, chain) in mode_chains((RAW_W, RAW_H), &raw_stroke) {
        let opened = open_chain(
            Some(&files.zmap),
            &files.composite,
            raw_source(&files),
            chain.clone(),
            HashMap::new(),
        );
        let replayed = per_op_replay(
            Some(&files.zmap),
            &files.composite,
            raw_source(&files),
            &chain,
            HashMap::new(),
        );
        assert_same_resident(&opened, &replayed, &format!("float base, {name}"));
    }

    let (c, project, id, scratch) = session_with_a_stroked_source("job_session_open_matches_u16");
    let session = c.edit_session().unwrap();
    let whole = whole_of(session);
    let base = read_u16(&session.base, whole);
    let composite = scratch.with_file_name("base.tif");
    write_u16_image(&composite, whole.width, whole.height, |i| base[i]);
    let renders = AtomicUsize::new(0);
    let checkpoints = || {
        let n = renders.fetch_add(1, Ordering::Relaxed);
        let path = scratch.with_file_name(format!("source-{n}.tif"));
        let source = job::render_checkpoint_source(
            Some(&snapshot_of(&project)),
            &[],
            &id,
            &path,
            None,
            &scratch.with_file_name("developed"),
            &session.base,
        )
        .expect("the saved checkpoint renders");
        HashMap::from([(id.clone(), source)])
    };
    // Every third stroke paints from the saved checkpoint.
    let u16_stroke = |i: usize, mode, (x, y): (i32, i32), radius| Op::BrushStroke {
        source: if i % 3 == 2 {
            StrokeSource::Checkpoint(id.clone())
        } else {
            StrokeSource::Frame((i % 2) as u16)
        },
        path: vec![Point { x, y }, Point { x: x + 3, y: y + 2 }],
        radius,
        softness: 0.3,
        mode,
        opacity: 0.8,
    };
    for (name, chain) in mode_chains((whole.width, whole.height), &u16_stroke) {
        let source = || job::FrameSource::Reader(session.sources.clone());
        let opened = open_chain(None, &composite, source(), chain.clone(), checkpoints());
        let replayed = per_op_replay(None, &composite, source(), &chain, checkpoints());
        assert_same_resident(&opened, &replayed, &format!("16-bit base, {name}"));
    }
}

#[test]
fn session_open_failure_matches_the_per_op_replay() {
    let files = raw_files("job_session_open_failure");
    let at = |source: StrokeSource, x: i32| Op::BrushStroke {
        source,
        path: vec![Point { x, y: 10 }, Point { x: x + 3, y: 12 }],
        radius: 6.0,
        softness: 0.3,
        mode: BrushMode::Normal,
        opacity: 0.8,
    };
    let around = |odd: Op| {
        vec![
            at(StrokeSource::Frame(0), 10),
            at(StrokeSource::Frame(1), 14),
            odd,
            at(StrokeSource::Frame(0), 20),
            at(StrokeSource::Frame(1), 24),
            at(StrokeSource::Frame(0), 30),
        ]
    };
    let gone = StrokeSource::Checkpoint("gone".to_string());
    for (name, chain, failing) in [
        (
            "footprint check fails",
            around(at(StrokeSource::Frame(9), 16)),
            vec![],
        ),
        ("checkpoint source missing", around(at(gone, 16)), vec![]),
        (
            "frame read fails always",
            around(at(StrokeSource::Frame(2), 16)),
            vec![(2, Failure::Always)],
        ),
        (
            "frame read fails once",
            around(at(StrokeSource::Frame(2), 16)),
            vec![(2, Failure::Once)],
        ),
    ] {
        let source = || job::FrameSource::Reader(counted_raw_source(&files, &failing));
        let opened = open_chain(
            Some(&files.zmap),
            &files.composite,
            source(),
            chain.clone(),
            HashMap::new(),
        );
        let replayed = per_op_replay(
            Some(&files.zmap),
            &files.composite,
            source(),
            &chain,
            HashMap::new(),
        );
        assert_same_resident(&opened, &replayed, name);
    }
}

#[test]
fn raw_edit_session_below_the_cap_is_refused_naming_the_cap() {
    let files = raw_files("job_raw_session_cap");
    let frame = common::workspace_root().join("fixtures/panasonic-lx7-rw2/frame.rw2");
    let capped = job::host_budget().capped_to(Some(1 << 20));
    let Err(err) = open_session_at(&files, &files.composite, &[frame], capped) else {
        panic!("a cap below one developed frame refuses the session");
    };
    assert!(
        matches!(err, job::EditSessionError::Frames(_)),
        "the refusal is a frame-set error: {err}"
    );
    assert!(
        err.to_string().contains("memory limit allows"),
        "the refusal names the cap: {err}"
    );
}

fn raw_stroke() -> Op {
    Op::frame_stroke(
        1,
        vec![Point { x: 4, y: 11 }, Point { x: 32, y: 11 }],
        40.0,
        0.5,
    )
}

/// `region` rendered from the base under `ops` into a fresh session's
/// resident tiles, and read back as f32.
fn live_region(session: &mut job::EditState, region: Rect, ops: Vec<Op>) -> Vec<f32> {
    session
        .render_region_now(&job::RegionRender {
            region,
            pre: job::PreImage::Base,
            ops,
            ends_drag: false,
        })
        .expect("the region renders");
    let mut out = vec![0f32; (region.width * region.height * 3) as usize];
    session.tiles.overlay_into(region, &mut out);
    out
}

fn pending_f32(state: &project::PendingState) -> Vec<f32> {
    let image = project::CheckpointImage::prepare_pending(state, None).unwrap();
    let mut out = vec![0f32; (RAW_W * RAW_H * 3) as usize];
    image
        .render_f32(None, RAW_WHOLE, &mut |band, rect| {
            let at = (rect.y * RAW_W * 3) as usize;
            out[at..at + band.len()].copy_from_slice(band);
            Ok(())
        })
        .unwrap();
    out
}

fn bits(samples: &[f32]) -> Vec<u32> {
    samples.iter().map(|s| s.to_bits()).collect()
}

fn cut(plane: &[f32], region: Rect) -> Vec<f32> {
    (region.y..region.y + region.height)
        .flat_map(|y| {
            let at = ((y * RAW_W + region.x) * 3) as usize;
            plane[at..at + region.width as usize * 3].to_vec()
        })
        .collect()
}

#[test]
fn raw_project_live_retouch_matches_saved_and_export() {
    let files = raw_files("raw_live_retouch");
    let whole = RAW_WHOLE;

    // Unretouched: the resident samples are the stored ones, unclipped.
    let mut session = open_session(&files, &files.composite, &files.sources).unwrap();
    let live = live_region(&mut session, whole, Vec::new());
    assert!(live.iter().any(|&s| s > 65_535.0) && live.iter().any(|&s| s < 0.0));
    assert_eq!(bits(&live), bits(&files.stored), "unretouched");
    assert_eq!(
        bits(&live),
        bits(&pending_f32(&raw_pending(&files, Vec::new())))
    );

    // Stroked: the resident samples are the pending state's f32 render.
    let stroked = raw_pending(&files, vec![raw_stroke()]);
    let expected = pending_f32(&stroked);
    assert_ne!(
        bits(&expected),
        bits(&files.stored),
        "the stroke changes it"
    );
    let live = live_region(&mut session, whole, vec![raw_stroke()]);
    assert_eq!(bits(&live), bits(&expected), "stroked, whole image");

    // A region that spans resident tiles renders the same samples.
    let part = Rect::new(5, 3, 20, 11);
    let mut fresh = open_session(&files, &files.composite, &files.sources).unwrap();
    let live_part = live_region(&mut fresh, part, vec![raw_stroke()]);
    assert_eq!(
        bits(&live_part),
        bits(&cut(&expected, part)),
        "stroked, region"
    );

    // The 16-bit TIFF export is the narrowing of the same samples.
    let (got, clipped) = exported_and_narrowed(&stroked, &live, &files.dir);
    assert_eq!(got, clipped, "16-bit export");
}

#[test]
fn export_position_develops_under_the_given_root() {
    let files = raw_files("export_position_develop_root");
    let root = files.dir.join("developed");
    std::fs::write(&root, b"not a directory").unwrap();
    let out = files.dir.join("edited.tif");
    let err = job::export_position(
        job::ExportSource::Pending {
            state: raw_pending(&files, vec![raw_stroke()]),
            project: None,
        },
        &out,
        &job::ExportOptions::default(),
        &job::MetadataOptions::default(),
        &root,
    )
    .expect_err("a file at the develop root fails the export");
    let job::ExportError::Project(project::ProjectError::ExportWriteFailed { source, .. }) = err
    else {
        panic!("expected a failed export write, got {err:?}");
    };
    match *source {
        project::ProjectError::Container { path, message } => {
            assert_eq!(path, files.composite, "the error names the composite");
            assert!(message.contains("scratch"), "{message}");
        }
        other => panic!("expected a container error, got {other:?}"),
    }
    assert!(!out.exists(), "no output is left behind");
}

/// `state` exported whole as a 16-bit TIFF into `dir` and read back, and
/// `live` narrowed through the highlight clip of `state`'s first source.
fn exported_and_narrowed(
    state: &project::PendingState,
    live: &[f32],
    dir: &Path,
) -> (Vec<u16>, Vec<u16>) {
    use focusforge_core::project::export::{ExportOptions, MetadataOptions};

    let out = dir.join("export.tif");
    let metadata = MetadataOptions {
        exif: false,
        icc: false,
        xmp: false,
        iptc: false,
    };
    project::export_pending(
        state,
        None,
        &out,
        &ExportOptions::default(),
        &metadata,
        None,
    )
    .unwrap();
    let exported = focusforge_core::io::TiffStack::open_files(std::slice::from_ref(&out)).unwrap();
    let mut got = vec![0u16; live.len()];
    exported.read_tile_into(0, RAW_WHOLE, &mut got).unwrap();
    let clip =
        focusforge_core::io::raw::highlight_clip(&state.sources[0], state.registration.gains())
            .unwrap()
            .expect("a colour RAW source has a clip");
    let mut clipped = vec![0u16; live.len()];
    clip.narrow_band(live, &mut clipped);
    (got, clipped)
}

fn raw_stroke_in(mode: BrushMode, source_id: u16, (x, y): (i32, i32), radius: f32) -> Op {
    Op::BrushStroke {
        source: StrokeSource::Frame(source_id),
        path: vec![Point { x, y }, Point { x: x + 3, y: y + 2 }],
        radius,
        softness: 0.3,
        mode,
        opacity: 0.8,
    }
}

#[test]
fn raw_detail_region_reads_its_margin_and_installs_only_the_region() {
    // Pass radius 2, margin 6: the region's edge samples blur past the region.
    let earlier = raw_stroke_in(BrushMode::Normal, 2, (16, 10), 9.0);
    let detail = raw_stroke_in(BrushMode::Detail, 1, (18, 10), 6.0);
    let both = vec![earlier.clone(), detail.clone()];
    let region = Rect::new(14, 6, 9, 8);
    let files = raw_files("raw_detail_region");
    let expected = cut(&pending_f32(&raw_pending(&files, both.clone())), region);
    let alone = cut(
        &pending_f32(&raw_pending(&files, vec![detail.clone()])),
        region,
    );
    assert_ne!(bits(&expected), bits(&alone), "the earlier stroke matters");

    for pre in [
        job::PreImage::Base,
        job::PreImage::Current,
        job::PreImage::Snapshot,
    ] {
        let mut session = open_session(&files, &files.composite, &files.sources).unwrap();
        let ops = if matches!(pre, job::PreImage::Base) {
            both.clone()
        } else {
            live_region(&mut session, RAW_WHOLE, vec![earlier.clone()]);
            vec![detail.clone()]
        };
        session.tiles.take_rendered_regions();
        session
            .render_region_now(&job::RegionRender {
                region,
                pre,
                ops,
                ends_drag: false,
            })
            .expect("the region renders");
        assert_eq!(
            session.tiles.take_rendered_regions(),
            vec![region],
            "{pre:?} installs only the region"
        );
        let mut got = vec![f32::NAN; (region.width * region.height * 3) as usize];
        session.tiles.overlay_into(region, &mut got);
        assert_eq!(bits(&got), bits(&expected), "{pre:?}: region samples");
        if matches!(pre, job::PreImage::Base) {
            let mut around = vec![f32::NAN; (RAW_W * RAW_H * 3) as usize];
            session.tiles.overlay_into(RAW_WHOLE, &mut around);
            let filled = around.iter().filter(|s| !s.is_nan()).count();
            assert_eq!(filled, got.len(), "no texel outside the region is filled");
        }
    }
}

/// Queues one live-drag segment over `region` and installs it once settled.
fn live_segment(
    session: &mut job::EditState,
    wake: &job::RegionRenderWake,
    region: Rect,
    stroke: Op,
) {
    session.queue_region_render(
        job::RegionRender {
            region,
            pre: job::PreImage::Snapshot,
            ops: vec![stroke],
            ends_drag: false,
        },
        Default::default(),
        wake,
    );
    settle_session(session, wake);
}

fn settle_session(session: &mut job::EditState, wake: &job::RegionRenderWake) {
    let start = Instant::now();
    while !session.settle_region_renders(wake) {
        assert!(
            start.elapsed() < Duration::from_secs(60),
            "the region renders did not settle"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn no_wake() -> job::RegionRenderWake {
    Arc::new(|| {})
}

/// A cache with no tile, shaped like `open_session`'s.
fn no_tiles() -> focusforge_gui::canvas::ResidentTiles {
    focusforge_gui::canvas::ResidentTiles::new(16, RAW_W, RAW_H, 3)
}

#[test]
fn live_drag_dispatch_copies_only_newly_reached_tiles() {
    let files = raw_files("drag_snapshot_shared");
    let mut session = open_session(&files, &files.composite, &files.sources).unwrap();
    let wake = no_wake();
    let mut touched = Vec::new();
    let mut previous = session.drag_snapshot().clone();
    for n in 1..=100u32 {
        // The 37 x 23 map is six 16 px tiles; the path wanders over all of them.
        let region = Rect::new((n * 5) % 27, (n * 3) % 13, 10, 10);
        let stroke = raw_stroke_in(
            BrushMode::Normal,
            1,
            (region.x as i32 + 3, region.y as i32 + 3),
            4.0,
        );
        live_segment(&mut session, &wake, region, stroke);
        touched.push(region);
        assert!(
            previous.shares_tiles_with(session.drag_snapshot()),
            "segment {n}: a tile the snapshot held was copied"
        );
        previous = session.drag_snapshot().clone();
    }
    assert!(
        !previous.shares_tiles_with(&no_tiles()),
        "the drag's snapshot holds the tiles it reached"
    );

    session.end_drag(&touched, vec![raw_stroke()], 0, false, &wake);
    settle_session(&mut session, &wake);
    assert!(
        session.drag_snapshot().shares_tiles_with(&no_tiles()),
        "the release empties the snapshot"
    );
}

/// Paints `op` as a drag that lands: one live segment over its footprint,
/// then the drag's end once the op is pending.
fn land_stroke(session: &mut job::EditState, wake: &job::RegionRenderWake, op: Op) {
    let region = session
        .append(op.clone())
        .unwrap()
        .expect("the stroke has a footprint");
    live_segment(session, wake, region, op.clone());
    session.end_drag(&[region], vec![op], 0, true, wake);
    settle_session(session, wake);
}

/// Undoes or, with `redo`, redoes the last op and installs its render.
fn step_back_or_forth(session: &mut job::EditState, wake: &job::RegionRenderWake, redo: bool) {
    let region = if redo { session.redo() } else { session.undo() }
        .expect("an op to step over")
        .expect("the op has a footprint");
    session.queue_undo_or_redo(region, redo, wake);
    settle_session(session, wake);
}

#[test]
fn undo_and_redo_over_an_f32_base_restore_the_render_without_reading_sources() {
    let files = raw_files("raw_undo_redo_retained");
    let mut session = open_session(&files, &files.composite, &files.sources).unwrap();
    session.set_retained_budget(u64::MAX);
    let armed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    session.sources = Arc::new(Tripwire {
        inner: Arc::clone(&session.sources),
        armed: Arc::clone(&armed),
    });
    let wake = no_wake();
    // The resident samples where filled, else the stored ones.
    let effective = |session: &job::EditState| {
        let mut samples = files.stored.clone();
        session.tiles.overlay_into(RAW_WHOLE, &mut samples);
        samples
    };
    let shown = |session: &job::EditState, ops: &[Op], case: &str| {
        let expected = pending_f32(&raw_pending(&files, ops.to_vec()));
        assert_eq!(bits(&effective(session)), bits(&expected), "{case}");
    };
    // Overlapping, and the last one blurs past its footprint.
    let strokes = vec![
        raw_stroke_in(BrushMode::Normal, 1, (8, 8), 7.0),
        raw_stroke_in(BrushMode::Darken, 2, (14, 11), 8.0),
        raw_stroke_in(BrushMode::Detail, 0, (18, 10), 6.0),
    ];
    for (n, op) in strokes.iter().enumerate() {
        land_stroke(&mut session, &wake, op.clone());
        shown(&session, &strokes[..=n], &format!("stroke {n}"));
    }
    let held = session.retained_bytes();
    assert!(held > 0, "the strokes keep their pre-drag tiles");

    // From here a source read panics in the worker, and its region stays stale.
    armed.store(true, Ordering::SeqCst);
    for n in (0..strokes.len()).rev() {
        step_back_or_forth(&mut session, &wake, false);
        shown(&session, &strokes[..n], &format!("undo to {n} strokes"));
    }
    for n in 1..=strokes.len() {
        step_back_or_forth(&mut session, &wake, true);
        shown(&session, &strokes[..n], &format!("redo to {n} strokes"));
    }
    armed.store(false, Ordering::SeqCst);
    assert_eq!(session.retained_bytes(), held, "every image is still held");

    let state = raw_pending(&files, strokes.clone());
    let (got, clipped) = exported_and_narrowed(&state, &effective(&session), &files.dir);
    assert_eq!(got, clipped, "the 16-bit export narrows the same samples");

    // Dropped with an undo still queued: once its worker exits, nothing holds
    // a retained image.
    let images = session.retained_images_for_test();
    assert!(
        images
            .iter()
            .all(|slot| slot.upgrade().is_some_and(|s| s.lock().unwrap().is_some())),
        "every op holds its image"
    );
    let region = session.undo().unwrap().unwrap();
    session.queue_undo_or_redo(region, false, &wake);
    let worker = session.region_worker().expect("the worker runs");
    drop(session);
    let start = Instant::now();
    while worker.upgrade().is_some() {
        assert!(
            start.elapsed() < Duration::from_secs(60),
            "the worker did not exit"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        images.iter().all(|slot| slot.strong_count() == 0),
        "dropping the session frees every retained image"
    );
}

/// A frame reader that panics in every read while `armed`, and otherwise
/// serves what `inner` does.
struct Tripwire {
    inner: Arc<dyn FrameReader>,
    armed: Arc<std::sync::atomic::AtomicBool>,
}

impl Tripwire {
    fn trip(&self) {
        assert!(
            !self.armed.load(Ordering::SeqCst),
            "tripwire: a source read"
        );
    }
}

impl TileReader for Tripwire {
    fn read_plain(&self, frame: usize, rect: Rect, out: &mut [u16]) -> Result<(), AlgorithmError> {
        self.trip();
        self.inner
            .read(ReadReq::plain(frame, rect), out.into())
            .map(drop)
    }

    fn sample_format(&self) -> SampleFormat {
        self.inner.sample_format()
    }

    fn read_plain_f32(
        &self,
        frame: usize,
        rect: Rect,
        out: &mut [f32],
    ) -> Result<(), AlgorithmError> {
        self.trip();
        self.inner
            .read(ReadReq::plain(frame, rect), out.into())
            .map(drop)
    }

    fn linear_means(&self, frame: usize) -> Result<Option<[f64; 3]>, AlgorithmError> {
        self.inner.linear_means(frame)
    }

    fn read(&self, req: ReadReq, out: ReadBuf<'_>) -> Result<Option<Vec<bool>>, AlgorithmError> {
        // A stepped read comes back here one whole row at a time.
        if req.step.get() > 1 {
            return derived_read(self, req, out);
        }
        self.trip();
        self.inner.read(req, out)
    }
}

impl FrameReader for Tripwire {
    fn len(&self) -> usize {
        self.inner.len()
    }

    fn dimensions(&self) -> (u32, u32) {
        self.inner.dimensions()
    }

    fn frame(&self, index: usize) -> &FrameDesc {
        self.inner.frame(index)
    }

    fn demosaics(&self) -> bool {
        self.inner.demosaics()
    }
}

#[test]
fn a_panicked_region_worker_keeps_or_clears_the_shared_snapshot() {
    let files = raw_files("panicked_region_worker");
    let mut session = open_session(&files, &files.composite, &files.sources).unwrap();
    let armed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    session.sources = Arc::new(Tripwire {
        inner: Arc::clone(&session.sources),
        armed: Arc::clone(&armed),
    });
    let wake = no_wake();
    let first = Rect::new(0, 0, 10, 10);
    // Tiles (1, 0) and (1, 1): none of the first region's.
    let second = Rect::new(20, 12, 12, 10);
    let stroke_in = |region: Rect| {
        raw_stroke_in(
            BrushMode::Normal,
            1,
            (region.x as i32 + 3, region.y as i32 + 3),
            4.0,
        )
    };
    let view = |tiles: &focusforge_gui::canvas::ResidentTiles, region: Rect| {
        let mut out = vec![f32::NAN; (region.width * region.height * 3) as usize];
        tiles.overlay_into(region, &mut out);
        bits(&out)
    };

    live_segment(&mut session, &wake, first, stroke_in(first));
    let held = session.drag_snapshot().clone();
    assert!(
        !held.shares_tiles_with(&no_tiles()),
        "the drag holds a tile"
    );
    let resident = view(&session.tiles, RAW_WHOLE);

    // A batch that panics on a live segment leaves the snapshot as it was.
    armed.store(true, Ordering::SeqCst);
    live_segment(&mut session, &wake, second, stroke_in(second));
    assert!(
        held.shares_tiles_with(session.drag_snapshot())
            && session.drag_snapshot().shares_tiles_with(&held),
        "the live batch's tiles are not kept"
    );
    assert_eq!(view(&session.tiles, RAW_WHOLE), resident, "live panic");

    // A batch that panics while ending the drag clears it.
    session.end_drag(&[first], vec![stroke_in(first)], 0, false, &wake);
    settle_session(&mut session, &wake);
    assert!(
        session.drag_snapshot().shares_tiles_with(&no_tiles()),
        "the ending batch empties the snapshot"
    );
    assert_eq!(view(&session.tiles, RAW_WHOLE), resident, "ending panic");

    // The next drag renders as it would on a fresh session.
    armed.store(false, Ordering::SeqCst);
    live_segment(&mut session, &wake, second, stroke_in(second));
    let mut fresh = open_session(&files, &files.composite, &files.sources).unwrap();
    live_segment(&mut fresh, &wake, second, stroke_in(second));
    let expected = view(&fresh.tiles, second);
    assert!(
        !expected.contains(&f32::NAN.to_bits()),
        "the fresh session renders the region"
    );
    assert_eq!(view(&session.tiles, second), expected, "the next drag");
}

#[test]
fn raw_staging_composite_mismatch_refused() {
    let files = raw_files("raw_session_mismatch");

    // A float composite over RAW sources opens.
    open_session(&files, &files.composite, &files.sources)
        .expect("a float composite over RAW sources opens");

    // A 16-bit composite over RAW sources is refused, naming the file.
    let narrow = files.dir.join("narrow.tif");
    let mut writer = TiffWriter::create(
        &narrow,
        TiffSpec {
            width: RAW_W,
            height: RAW_H,
            samples_per_pixel: 3,
            description: None,
        },
    )
    .unwrap();
    writer
        .write_tile(RAW_WHOLE, &vec![1_000u16; (RAW_W * RAW_H * 3) as usize])
        .unwrap();
    writer.finish().unwrap();
    let error = open_session(&files, &narrow, &files.sources)
        .err()
        .expect("a 16-bit composite over RAW sources is refused");
    assert!(
        matches!(&error, job::EditSessionError::SampleFormatMismatch { path, .. } if *path == narrow),
        "{error}"
    );
    let text = error.to_string();
    assert!(
        text.contains(narrow.to_str().unwrap())
            && text.contains("holds 16-bit samples")
            && text.contains("read as 32-bit float"),
        "{text}"
    );

    // A float composite over TIFF sources is refused the same way.
    let tiffs: Vec<PathBuf> = (0..3)
        .map(|i| {
            let path = files.dir.join(format!("frame-{i}.tif"));
            let mut writer = TiffWriter::create(
                &path,
                TiffSpec {
                    width: RAW_W,
                    height: RAW_H,
                    samples_per_pixel: 3,
                    description: None,
                },
            )
            .unwrap();
            writer
                .write_tile(RAW_WHOLE, &vec![2_000u16; (RAW_W * RAW_H * 3) as usize])
                .unwrap();
            writer.finish().unwrap();
            path
        })
        .collect();
    let error = open_session(&files, &files.composite, &tiffs)
        .err()
        .expect("a float composite over TIFF sources is refused");
    assert!(
        matches!(&error, job::EditSessionError::SampleFormatMismatch { path, .. } if *path == files.composite),
        "{error}"
    );
    open_session(&files, &narrow, &tiffs).expect("a 16-bit composite over TIFF sources opens");

    // A missing composite fails with the open error naming it.
    let missing = files.dir.join("missing.tif");
    let error = open_session(&files, &missing, &files.sources)
        .err()
        .expect("a missing composite is refused");
    assert!(
        matches!(error, job::EditSessionError::Composite(_))
            && error.to_string().contains(missing.to_str().unwrap()),
        "{error}"
    );
}

#[cfg(feature = "gpu-tests")]
#[test]
fn raw_session_blends_on_the_cpu() {
    use focusforge_gpu::blend::Blender;

    let Some(shared) = focusforge_gpu::device::shared_device_or_skip() else {
        return;
    };
    let files = raw_files("raw_session_cpu_blend");
    let shown = |blender: Option<Blender>| {
        let mut session = open_session(&files, &files.composite, &files.sources).unwrap();
        session.set_blender(blender);
        live_region(&mut session, RAW_WHOLE, vec![raw_stroke()])
    };
    let plain = shown(None);
    let with_device = shown(Some(Blender::new(shared.device(), shared.queue())));
    assert!(
        with_device.iter().any(|&s| s > 65_535.0),
        "samples above white survive"
    );
    assert_eq!(bits(&with_device), bits(&plain));
}

/// A stroke painted from unsaved checkpoint `entry`.
fn held_dab(entry: usize, x: i32) -> job::Op {
    job::Op::BrushStroke {
        source: job::StrokeSource::Checkpoint(format!("held:{entry}")),
        path: vec![Point { x, y: 10 }],
        radius: 0.5,
        softness: 0.0,
        mode: job::BrushMode::Normal,
        opacity: 1.0,
    }
}

/// The checkpoint every op paints from, `None` for a frame stroke.
fn painted_from(ops: &[job::Op]) -> Vec<Option<&str>> {
    ops.iter().map(job::Op::checkpoint_source).collect()
}

/// The panel index of the row with `id`.
fn row_of(controller: &AppController, id: &str) -> usize {
    controller
        .checkpoints_panel()
        .entries
        .iter()
        .position(|entry| entry.id.as_deref() == Some(id))
        .unwrap_or_else(|| panic!("no row for {id}"))
}

#[test]
fn held_source_files_kept() {
    for uses_source in [false, true] {
        let (mut c, path) = two_saved(&format!("held_source_files_{uses_source}"));
        let root = saved_rows(&path)[0].0.clone();
        // Held 0 hangs from the head, held 1 from the root: neither is the
        // other's parent.
        fuse_and_settle(&mut c);
        c.select_checkpoint_row(row_of(&c, &root));
        fuse_and_settle(&mut c);
        assert_eq!(c.held_checkpoints().len(), 2);
        common::enter_editor(&mut c);
        common::paint(
            &mut c,
            if uses_source {
                held_dab(0, 12)
            } else {
                dab(12)
            },
        );
        assert!(c.save_checkpoint(), "the stroke becomes an entry");

        let first = c.held_checkpoints()[0].composite.clone();
        assert!(first.is_file());
        c.request_checkpoint_delete(row_of(&c, "held:0"));
        c.confirm_checkpoint_delete();
        assert_eq!(
            first.is_file(),
            uses_source,
            "a deleted fuse a stroke paints from keeps its files, any other loses them"
        );
    }
}

#[test]
fn held_source_rewritten_after_save() {
    let mut c = painted_tab("held_source_rewritten", 2, 0);
    common::enter_editor(&mut c);
    common::paint(&mut c, held_dab(0, 12));
    let sources = |c: &AppController| {
        painted_from(&c.edit_session().unwrap().stack_ops())
            .into_iter()
            .map(|id| id.map(str::to_string))
            .collect::<Vec<_>>()
    };

    // A failed save changes no reference.
    let held_before = held_paths(&c);
    let blocked = unwritable_target("held_source_rewritten_blocked");
    assert!(!common::save_and_settle(&mut c, |_| Some(blocked.clone())));
    assert_eq!(sources(&c), [Some("held:0".to_string())]);
    assert_eq!(held_paths(&c), held_before);

    // A successful one names the saved id in the chain, in a stroke drawn
    // while it ran and in one undone meanwhile.
    let target = common::tree("held_source_rewritten_target").join("saved.ffp");
    assert!(c.start_save_active_project(|_| Some(target.clone())));
    common::paint(&mut c, held_dab(0, 20));
    common::paint(&mut c, held_dab(0, 28));
    c.edit_session_mut()
        .unwrap()
        .undo()
        .expect("a stroke to undo");
    c.join_save();
    assert_eq!(c.settle_save(), Some(true));

    let root = saved_rows(&target)
        .into_iter()
        .find(|row| row.3)
        .expect("the fuse is saved")
        .0;
    assert_eq!(sources(&c), vec![Some(root.clone()); 2]);
    c.edit_session_mut()
        .unwrap()
        .redo()
        .expect("a stroke to redo");
    assert_eq!(sources(&c), vec![Some(root); 3]);
}

#[test]
fn held_source_not_written_cannot_alias_a_new_entry() {
    let (mut c, path) = two_saved("held_source_gone");
    let root = saved_rows(&path)[0].0.clone();
    fuse_and_settle(&mut c);
    c.select_checkpoint_row(row_of(&c, &root));
    fuse_and_settle(&mut c);
    common::enter_editor(&mut c);
    // An undone stroke is no entry's, so nothing written paints from held 0.
    common::paint(&mut c, held_dab(0, 12));
    c.edit_session_mut()
        .unwrap()
        .undo()
        .expect("a stroke to undo");
    c.request_checkpoint_delete(row_of(&c, "held:0"));
    c.confirm_checkpoint_delete();
    assert!(c.save_active_project(|_| panic!("a saved tab never asks where")));

    // Held 0 is a new entry's name from here on; the undone stroke is not its.
    assert!(c.held_checkpoints().is_empty());
    c.edit_session_mut()
        .unwrap()
        .redo()
        .expect("a stroke to redo");
    let ops = c.edit_session().unwrap().stack_ops();
    assert_eq!(painted_from(&ops), [Some(job::GONE_KEY)]);
}

/// An editor session over a saved head with 16 px resident tiles, the project's
/// path, the id of a saved checkpoint that carries strokes (so its pixels
/// differ from the head's) and a scratch path for its render.
fn session_with_a_stroked_source(name: &str) -> (AppController, PathBuf, String, PathBuf) {
    let (mut c, path) = two_saved(name);
    c.set_resident_tile_size_for_test(16);
    common::enter_editor(&mut c);
    for x in [14, 26, 38] {
        common::paint(
            &mut c,
            job::Op::frame_stroke(
                1,
                vec![Point { x, y: 20 }, Point { x: x + 6, y: 30 }],
                7.0,
                0.2,
            ),
        );
    }
    assert!(c.save_active_project(|_| panic!("a saved tab never asks where")));
    let id = saved_rows(&path)
        .into_iter()
        .find(|row| row.2 > 0)
        .expect("a saved checkpoint carries the strokes")
        .0;
    common::open_session(&mut c);
    let scratch = common::tree(&format!("{name}_source")).join("source.tif");
    (c, path, id, scratch)
}

fn checkpoint_stroke(id: &str, mode: job::BrushMode) -> job::Op {
    job::Op::BrushStroke {
        source: job::StrokeSource::Checkpoint(id.to_string()),
        path: vec![Point { x: 10, y: 24 }, Point { x: 44, y: 30 }],
        radius: 11.0,
        softness: 0.3,
        mode,
        opacity: 0.8,
    }
}

fn read_u16(stack: &focusforge_core::io::TiffStack, rect: Rect) -> Vec<u16> {
    let mut out = vec![0u16; (rect.width * rect.height * 3) as usize];
    stack.read_tile_into(0, rect, &mut out).unwrap();
    out
}

fn whole_of(session: &job::EditState) -> Rect {
    let (width, height) = session.base.dimensions();
    Rect::new(0, 0, width, height)
}

#[test]
fn checkpoint_source_region_equals_the_blend_over_the_source() {
    use focusforge_core::retouch::blend;

    let (mut c, project, id, scratch) = session_with_a_stroked_source("checkpoint_source_region");
    let session = c.edit_session_mut().unwrap();
    let source = job::render_checkpoint_source(
        Some(&snapshot_of(&project)),
        &[],
        &id,
        &scratch,
        None,
        &scratch.with_file_name("developed"),
        &session.base,
    )
    .expect("the saved checkpoint renders");
    let whole = whole_of(session);
    let base = read_u16(&session.base, whole);
    let rendered = focusforge_core::io::TiffStack::open_staged(&scratch).unwrap();
    let source_samples = read_u16(&rendered, whole);
    assert_ne!(
        base, source_samples,
        "the source differs from the edited image"
    );
    session.set_checkpoint_source(id.clone(), source);

    let part = Rect::new(5, 3, 40, 33);
    for (mode, region) in [
        (job::BrushMode::Normal, whole),
        (job::BrushMode::Normal, part),
        (job::BrushMode::Detail, whole),
    ] {
        let op = checkpoint_stroke(&id, mode);
        session
            .render_region_now(&job::RegionRender {
                region,
                pre: job::PreImage::Base,
                ops: vec![op.clone()],
                ends_drag: false,
            })
            .expect("the region renders");
        let mut got = vec![0u16; (region.width * region.height * 3) as usize];
        session.tiles.overlay_into(region, &mut got);

        let mut expected = read_u16(&session.base, region);
        let src = read_u16(&rendered, region);
        blend::apply(&op, session.info(), region, &mut expected, region, &src, 3).unwrap();
        assert_ne!(expected, read_u16(&session.base, region), "{mode:?} paints");
        assert_eq!(got, expected, "{mode:?} over {region:?}");
    }
}

/// A 16-bit three-sample TIFF of `width` x `height` pixels, `sample(i)` the
/// `i`-th sample. The description is fixed: the default one names the version,
/// which would change the file's bytes with every release.
fn write_u16_image(path: &Path, width: u32, height: u32, sample: impl Fn(usize) -> u16) {
    let mut writer = TiffWriter::create(
        path,
        TiffSpec {
            width,
            height,
            samples_per_pixel: 3,
            description: Some("test image".to_string()),
        },
    )
    .unwrap();
    let samples: Vec<u16> = (0..(width * height * 3) as usize).map(sample).collect();
    writer
        .write_tile(Rect::new(0, 0, width, height), &samples)
        .unwrap();
    writer.finish().unwrap();
}

/// A 256 px wide image one row taller than the fewest rows that hold
/// `DEVICE_BLEND_MIN_SAMPLES` samples: its composite, one frame and a Z-Map
/// naming that frame, and that row count.
#[cfg(feature = "gpu-tests")]
fn device_threshold_image(name: &str) -> (PathBuf, PathBuf, PathBuf, u32) {
    const WIDTH: u32 = 256;
    let rows = job::DEVICE_BLEND_MIN_SAMPLES.div_ceil(3 * WIDTH as usize) as u32;
    let height = rows + 1;
    let dir = common::tree(name);
    let (composite, frame, zmap) = (
        dir.join("composite.tif"),
        dir.join("frame.tif"),
        dir.join("zmap.tif"),
    );
    write_u16_image(&composite, WIDTH, height, |i| (i * 7 % 40_000) as u16);
    write_u16_image(&frame, WIDTH, height, |i| (i * 13 % 60_000 + 500) as u16);
    let info = ZMapInfo::new(WIDTH, height, 1).unwrap();
    let mut map = ZMapWriter::create(&zmap, info).unwrap();
    let whole = Rect::new(0, 0, WIDTH, height);
    map.write_tile(whole, &vec![0u16; (WIDTH * height) as usize])
        .unwrap();
    map.finish().unwrap();
    (composite, frame, zmap, rows)
}

/// The samples of `region` rendered from the base with `ops`, on the device
/// when `blender` is given, and the readbacks made rendering it.
#[cfg(feature = "gpu-tests")]
fn render_on(
    (composite, frame, zmap): (&Path, &Path, &Path),
    blender: Option<focusforge_gpu::blend::Blender>,
    region: Rect,
    ops: Vec<Op>,
) -> (Vec<f32>, u64) {
    let mut session = job::open_edit_session(
        Some(zmap),
        composite,
        job::FrameSource::Open {
            frames: vec![frame.to_path_buf()],
            budget: job::host_budget(),
            precision: Default::default(),
        },
        Registration::default(),
        64,
        Vec::new(),
        Vec::new(),
        std::collections::HashMap::new(),
    )
    .unwrap();
    session.set_blender(blender);
    let before = focusforge_gpu::transfer::readback_count();
    let samples = live_region(&mut session, region, ops);
    (samples, focusforge_gpu::transfer::readback_count() - before)
}

/// A Normal stroke from frame 0 along `path`.
#[cfg(feature = "gpu-tests")]
fn frame_stroke_along(path: &[(i32, i32)], radius: f32) -> Op {
    Op::BrushStroke {
        source: job::StrokeSource::Frame(0),
        path: path.iter().map(|&(x, y)| Point { x, y }).collect(),
        radius,
        softness: 0.5,
        mode: job::BrushMode::Normal,
        opacity: 1.0,
    }
}

/// A stroke whose own region holds fewer than `DEVICE_BLEND_MIN_SAMPLES`
/// samples blends on the CPU without a readback, one whose region holds that
/// many on the device with one, and both leave the samples of a session with
/// no device. The stroke covers the image, so the region rendered bounds its
/// own.
#[cfg(feature = "gpu-tests")]
#[test]
fn region_blend_path_follows_size_threshold() {
    use focusforge_gpu::blend::Blender;

    let Some(shared) = focusforge_gpu::device::shared_device_or_skip() else {
        return;
    };
    let (composite, frame, zmap, rows) =
        device_threshold_image("region_blend_path_follows_size_threshold");
    let files = (composite.as_path(), frame.as_path(), zmap.as_path());
    let middle = rows as i32 / 2;
    let op = frame_stroke_along(&[(0, middle), (256, middle)], 140.0);
    let unpainted = {
        let stack = focusforge_core::io::TiffStack::open_staged(&composite).unwrap();
        read_u16(&stack, Rect::new(0, 0, 256, rows))
    };
    for (label, area, reads_back) in [("below", rows - 1, false), ("at", rows, true)] {
        let (plain, _) = render_on(files, None, Rect::new(0, 0, 256, area), vec![op.clone()]);
        let (with_device, readbacks) = render_on(
            files,
            Some(Blender::new(shared.device(), shared.queue())),
            Rect::new(0, 0, 256, area),
            vec![op.clone()],
        );
        assert!(
            plain
                .iter()
                .zip(&unpainted)
                .any(|(painted, base)| *painted != f32::from(*base)),
            "the stroke paints the region {label} the threshold"
        );
        assert_eq!(bits(&with_device), bits(&plain), "{label} the threshold");
        assert_eq!(
            readbacks >= 1,
            reads_back,
            "{label} the threshold: {readbacks} readbacks"
        );
    }
}

/// In one job over a region past `DEVICE_BLEND_MIN_SAMPLES`, only the stroke
/// whose own region reaches it goes to the device; twenty small dabs blend on
/// the CPU, and the samples equal those of a session with no device.
#[cfg(feature = "gpu-tests")]
#[test]
fn device_gate_follows_each_ops_own_region() {
    use focusforge_gpu::blend::Blender;

    let Some(shared) = focusforge_gpu::device::shared_device_or_skip() else {
        return;
    };
    let (composite, frame, zmap, rows) =
        device_threshold_image("device_gate_follows_each_ops_own_region");
    let files = (composite.as_path(), frame.as_path(), zmap.as_path());
    let whole = Rect::new(0, 0, 256, rows + 1);
    let middle = rows as i32 / 2;
    let mut ops = vec![frame_stroke_along(&[(0, middle), (256, middle)], 140.0)];
    ops.extend((0..20).map(|i| frame_stroke_along(&[(12 * i + 8, 10 + 12 * i)], 3.0)));

    let (plain, _) = render_on(files, None, whole, ops.clone());
    let (with_device, readbacks) = render_on(
        files,
        Some(Blender::new(shared.device(), shared.queue())),
        whole,
        ops,
    );
    assert_eq!(readbacks, 1, "only the large stroke reads back");
    assert_eq!(bits(&with_device), bits(&plain), "device and CPU samples");
}

/// A live tick over a region at `DEVICE_BLEND_MIN_SAMPLES` blends on the
/// device and ticks below it on the CPU from the stroke's running distances;
/// after a back-and-forth path, with three device ticks in a row before the
/// CPU tick that folds what they skipped, both leave the samples of a session
/// with no device.
#[cfg(feature = "gpu-tests")]
#[test]
fn live_tick_on_the_device_matches_the_cpu_tick() {
    use focusforge_gpu::blend::Blender;

    let Some(shared) = focusforge_gpu::device::shared_device_or_skip() else {
        return;
    };
    const WIDTH: u32 = 256;
    let rows = job::DEVICE_BLEND_MIN_SAMPLES.div_ceil(3 * WIDTH as usize) as u32;
    let height = rows + 1;
    let dir = common::tree("live_tick_on_the_device");
    let (composite, frame, zmap) = (
        dir.join("composite.tif"),
        dir.join("frame.tif"),
        dir.join("zmap.tif"),
    );
    write_u16_image(&composite, WIDTH, height, |i| (i * 7 % 40_000) as u16);
    write_u16_image(&frame, WIDTH, height, |i| (i * 13 % 60_000 + 500) as u16);
    let info = ZMapInfo::new(WIDTH, height, 1).unwrap();
    let mut map = ZMapWriter::create(&zmap, info).unwrap();
    let whole = Rect::new(0, 0, WIDTH, height);
    map.write_tile(whole, &vec![0u16; (WIDTH * height) as usize])
        .unwrap();
    map.finish().unwrap();
    let big = Rect {
        height: rows,
        ..whole
    };
    let small = Rect::new(0, rows / 2 - 16, 48, 32);

    for mode in [job::BrushMode::Normal, job::BrushMode::Detail] {
        // Scrubs 70 px forth and back along one row, then runs on to new
        // ground. The brush reaches past the image, so the third to fifth
        // ticks, over `big`, blend on the device; the others render a small
        // region on the CPU, and the sixth folds what the device ticks reach.
        // The image is read after the last two.
        let shown = |blender: Option<Blender>| {
            let mut session = job::open_edit_session(
                Some(&zmap),
                &composite,
                job::FrameSource::Open {
                    frames: vec![frame.clone()],
                    budget: job::host_budget(),
                    precision: Default::default(),
                },
                Registration::default(),
                64,
                Vec::new(),
                Vec::new(),
                std::collections::HashMap::new(),
            )
            .unwrap();
            session.set_blender(blender);
            let wake = no_wake();
            session.stroke = Some(focusforge_gui::brush::LiveStroke::new(
                job::StrokeSource::Frame(0),
                140.0,
                0.5,
                mode,
                1.0,
                30.0,
                (rows / 2) as f32,
            ));
            let before = focusforge_gpu::transfer::readback_count();
            let mut images = Vec::new();
            for (leg, dx) in [70.0f32, -70.0, 70.0, 60.0, 60.0, 20.0]
                .into_iter()
                .enumerate()
            {
                let stroke = session.stroke.as_mut().expect("the stroke is live");
                stroke.push(dx, 0.0);
                stroke.take_segment().expect("motion arrived");
                let region = if (2..=4).contains(&leg) { big } else { small };
                session.queue_live_tick(region, Default::default(), &wake);
                settle_session(&mut session, &wake);
                if leg >= 4 {
                    let mut out = vec![0f32; (WIDTH * height * 3) as usize];
                    session.tiles.overlay_into(whole, &mut out);
                    images.push(out);
                }
            }
            (images, focusforge_gpu::transfer::readback_count() - before)
        };
        let (plain, _) = shown(None);
        let (with_device, readbacks) = shown(Some(Blender::new(shared.device(), shared.queue())));
        let unpainted = {
            let stack = focusforge_core::io::TiffStack::open_staged(&composite).unwrap();
            read_u16(&stack, whole)
        };
        for (at, (device, cpu)) in with_device.iter().zip(&plain).enumerate() {
            assert!(
                cpu.iter()
                    .zip(&unpainted)
                    .any(|(painted, base)| *painted != f32::from(*base)),
                "{mode:?}: the stroke paints"
            );
            assert_eq!(
                bits(device),
                bits(cpu),
                "{mode:?}: device and CPU ticks, image {at}"
            );
        }
        assert!(
            readbacks >= 1,
            "{mode:?}: the tick at the threshold used the device"
        );
    }
}

#[cfg(feature = "gpu-tests")]
#[test]
fn checkpoint_source_region_the_device_refuses_blends_on_the_cpu() {
    use focusforge_gpu::blend::{BlendError, Blender};

    let Some(shared) = focusforge_gpu::device::shared_device_or_skip() else {
        return;
    };
    const WIDTH: u32 = 16_400;
    let dir = common::tree("checkpoint_source_past_the_device_range");
    let (composite, frame, held_composite) = (
        dir.join("composite.tif"),
        dir.join("frame.tif"),
        dir.join("held.tif"),
    );
    write_u16_image(&composite, WIDTH, 2, |i| (i * 7 % 40_000) as u16);
    write_u16_image(&frame, WIDTH, 2, |i| (i * 13 % 60_000 + 500) as u16);
    write_u16_image(&held_composite, WIDTH, 2, |i| {
        (i * 29 % 56_000 + 9_000) as u16
    });
    let zmap = dir.join("zmap.tif");
    let info = ZMapInfo::new(WIDTH, 2, 1).unwrap();
    let mut map = ZMapWriter::create(&zmap, info).unwrap();
    let whole = Rect::new(0, 0, WIDTH, 2);
    map.write_tile(whole, &vec![0u16; (WIDTH * 2) as usize])
        .unwrap();
    map.finish().unwrap();
    let held = job::InMemoryCheckpoint {
        kind: job::InMemoryKind::Fused(job::HeldCheckpoint {
            composite: held_composite,
            zmap: zmap.clone(),
            width: WIDTH,
            height: 2,
            sources: vec![frame.clone()],
            algorithm: "laplacian".to_string(),
            params: Default::default(),
            align: None,
            registration: Registration::default(),
            composite_description: "held composite".to_string(),
            metrics: Default::default(),
            created_at: 900,
            raw_precision: Default::default(),
            compressed_composite: None,
        }),
        parent: None,
    };
    let region = Rect::new(16_384, 0, 16, 2);
    let op = job::Op::BrushStroke {
        source: job::StrokeSource::Checkpoint("held:0".to_string()),
        path: vec![Point { x: 16_391, y: 1 }],
        radius: 6.0,
        softness: 0.3,
        mode: job::BrushMode::Normal,
        opacity: 1.0,
    };

    let shown = |blender: Option<Blender>, scratch: &str| {
        let mut session = job::open_edit_session(
            Some(&zmap),
            &composite,
            job::FrameSource::Open {
                frames: vec![frame.clone()],
                budget: job::host_budget(),
                precision: Default::default(),
            },
            Registration::default(),
            16,
            Vec::new(),
            Vec::new(),
            std::collections::HashMap::new(),
        )
        .unwrap();
        let source = job::render_checkpoint_source(
            None,
            std::slice::from_ref(&held),
            "held:0",
            &dir.join(scratch),
            None,
            &dir.join("developed"),
            &session.base,
        )
        .expect("the held fuse renders");
        session.set_checkpoint_source("held:0".to_string(), source);
        session.set_blender(blender);
        live_region(&mut session, region, vec![op.clone()])
    };
    let plain = shown(None, "source_cpu.tif");
    let with_device = shown(
        Some(Blender::new(shared.device(), shared.queue())),
        "source_device.tif",
    );
    let unpainted = {
        let stack = focusforge_core::io::TiffStack::open_staged(&composite).unwrap();
        read_u16(&stack, region)
    };
    assert!(
        plain
            .iter()
            .zip(&unpainted)
            .any(|(painted, base)| *painted != f32::from(*base)),
        "the stroke paints the region"
    );
    assert_eq!(bits(&with_device), bits(&plain));

    let mut out = unpainted.clone();
    let err = Blender::new(shared.device(), shared.queue())
        .apply(&op, info, region, &mut out, region, &unpainted, 3)
        .expect_err("a region at 2^14 or more is the device's to refuse");
    assert!(matches!(err, BlendError::Refused { .. }), "{err}");
}

#[test]
fn checkpoint_source_missing_leaves_the_tiles_unchanged() {
    let (mut c, _, id, _) = session_with_a_stroked_source("checkpoint_source_missing");
    let session = c.edit_session_mut().unwrap();
    assert!(!session.has_checkpoint_source(&id));
    let region = whole_of(session);
    let error = session
        .render_region_now(&job::RegionRender {
            region,
            pre: job::PreImage::Base,
            ops: vec![checkpoint_stroke(&id, job::BrushMode::Normal)],
            ends_drag: false,
        })
        .expect_err("a source nobody rendered cannot be read");
    assert!(
        error.contains(&id),
        "the error names the checkpoint: {error}"
    );
    let mut after = vec![f32::NAN; (region.width * region.height * 3) as usize];
    session.tiles.overlay_into(region, &mut after);
    assert!(after.iter().all(|s| s.is_nan()), "no tile was filled");
}

#[test]
fn checkpoint_source_of_another_size_or_format_is_refused() {
    let (mut c, project, id, scratch) = session_with_a_stroked_source("checkpoint_source_mismatch");
    let session = c.edit_session_mut().unwrap();
    let dir = scratch.parent().unwrap();
    let write = |name: &str, width: u32, float: bool| {
        let path = dir.join(name);
        let spec = TiffSpec {
            width,
            height: 8,
            samples_per_pixel: 3,
            description: None,
        };
        let rect = Rect::new(0, 0, width, 8);
        if float {
            let mut w = TiffWriter::create_as(&path, spec, SampleFormat::F32).unwrap();
            w.write_tile(rect, &vec![0f32; (width * 8 * 3) as usize])
                .unwrap();
            w.finish().unwrap();
        } else {
            let mut w = TiffWriter::create(&path, spec).unwrap();
            w.write_tile(rect, &vec![0u16; (width * 8 * 3) as usize])
                .unwrap();
            w.finish().unwrap();
        }
        focusforge_core::io::TiffStack::open_staged(&path).unwrap()
    };
    let (width, _) = session.base.dimensions();
    for (label, other) in [
        ("size", write("small.tif", 8, false)),
        ("format", write("float.tif", width, true)),
    ] {
        let _ = std::fs::remove_file(&scratch);
        let Err(error) = job::render_checkpoint_source(
            Some(&snapshot_of(&project)),
            &[],
            &id,
            &scratch,
            None,
            &scratch.with_file_name("developed"),
            &other,
        ) else {
            panic!("a {label} mismatch is refused");
        };
        assert!(
            matches!(&error, job::CheckpointSourceError::Mismatch { key, .. } if *key == id),
            "{label}: {error}"
        );
        assert!(
            !scratch.exists(),
            "{label}: the refused render leaves no file"
        );
    }
}

/// The parsed state of the project at `path`, as a worker job receives it.
fn snapshot_of(path: &Path) -> project::ProjectSnapshot {
    Project::open(path).unwrap().snapshot()
}

/// A held fuse over one synthetic 32x24 frame in `dir`, then `ops` op
/// entries chained on it, every entry stamped `created_at`.
fn held_chain(dir: &Path, ops: usize, created_at: i64) -> Vec<job::InMemoryCheckpoint> {
    const W: u32 = 32;
    const H: u32 = 24;
    std::fs::create_dir_all(dir).unwrap();
    let composite = dir.join("composite.tif");
    let frame = dir.join("frame.tif");
    write_u16_image(&composite, W, H, |i| (i * 7 % 40_000) as u16);
    write_u16_image(&frame, W, H, |i| (i * 13 % 60_000 + 500) as u16);
    let zmap = dir.join("zmap.tif");
    let mut map = ZMapWriter::create(&zmap, ZMapInfo::new(W, H, 1).unwrap()).unwrap();
    let whole = Rect::new(0, 0, W, H);
    map.write_tile(whole, &vec![0u16; (W * H) as usize])
        .unwrap();
    map.finish().unwrap();
    let mut entries = vec![job::InMemoryCheckpoint {
        kind: job::InMemoryKind::Fused(job::HeldCheckpoint {
            composite,
            zmap,
            width: W,
            height: H,
            sources: vec![frame],
            algorithm: "laplacian".to_string(),
            params: Default::default(),
            align: None,
            registration: Registration::default(),
            composite_description: "held composite".to_string(),
            metrics: Default::default(),
            created_at,
            raw_precision: Default::default(),
            compressed_composite: None,
        }),
        parent: None,
    }];
    for n in 0..ops {
        let x = 4 + 6 * n as i32;
        entries.push(job::InMemoryCheckpoint {
            kind: job::InMemoryKind::Ops {
                ops: vec![job::Op::frame_stroke(
                    0,
                    vec![Point { x, y: 6 }, Point { x: x + 4, y: 18 }],
                    4.0,
                    0.5,
                )],
                created_at,
            },
            parent: Some(job::ParentRef::Entry(n)),
        });
    }
    entries
}

fn saved_ids(path: &Path) -> Vec<String> {
    let mut ids: Vec<String> = Project::open(path)
        .unwrap()
        .history()
        .all()
        .into_iter()
        .map(|c| c.id.clone())
        .collect();
    ids.sort();
    ids
}

/// A hash of the project file at `path`: every entry in index order, by name
/// and bytes, with what differs between two saves of the same inputs blanked
/// in its JSON entries -- the producer's version and each source's
/// modification time and file id.
fn saved_digest(path: &Path) -> u64 {
    let index = focusforge_core::project::container::Index::read(path).unwrap();
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mut fold = |bytes: &[u8]| {
        for byte in bytes {
            hash = (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3);
        }
    };
    for (name, _, _) in index.entries() {
        fold(name.as_bytes());
        let bytes = index.read_entry(path, name).unwrap();
        if name.ends_with(".json") {
            fold(&blank_stamps(&bytes));
        } else {
            fold(&bytes);
        }
    }
    hash
}

/// `json` without the value of each `"modified_ns"`, `"file_id"` and
/// `"producer"` key.
fn blank_stamps(json: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(json.len());
    let mut at = 0;
    while at < json.len() {
        let Some(key) = [&b"\"modified_ns\":"[..], b"\"file_id\":", b"\"producer\":"]
            .into_iter()
            .find(|key| json[at..].starts_with(key))
        else {
            out.push(json[at]);
            at += 1;
            continue;
        };
        out.extend_from_slice(key);
        at += key.len();
        let mut depth = 0;
        while depth > 0 || !matches!(json[at], b',' | b'}') {
            match json[at] {
                b'[' => depth += 1,
                b']' => depth -= 1,
                _ => {}
            }
            at += 1;
        }
    }
    out
}

#[test]
fn save_opens_the_project_once() {
    let dir = common::tree("save_opens_the_project_once");
    // `digest` is the [`saved_digest`] these inputs must produce.
    let check = |label: &str,
                 target: &Path,
                 entries: &[job::InMemoryCheckpoint],
                 onto: bool,
                 digest: u64| {
        let reference = target.with_extension("reference.ffp");
        if onto {
            std::fs::copy(target, &reference).unwrap();
        }
        project::seal_in_memory(&reference, entries, &[], None, onto).unwrap();
        let before = project::structural_opens();
        let (saved, ids) = job::save_in_memory(target, entries, &[], None, onto).unwrap();
        assert_eq!(
            project::structural_opens() - before,
            1,
            "{label}: one open per save"
        );
        assert_eq!(saved.path(), target, "{label}");
        let fresh = Project::open(target).unwrap();
        assert_eq!(saved.manifest(), fresh.manifest(), "{label}");
        let mut held: Vec<String> = saved.history().all().iter().map(|c| c.id.clone()).collect();
        held.sort();
        assert_eq!(held, saved_ids(target), "{label}");
        assert_eq!(
            std::fs::read(target).unwrap(),
            std::fs::read(&reference).unwrap(),
            "{label}: the saved bytes are unchanged"
        );
        assert_eq!(saved_digest(target), digest, "{label}: the pinned save");
        (saved, ids)
    };

    // Each project sits beside its frame, so the recorded source path is
    // the same on every platform.
    let root = dir.join("root");
    check(
        "root only",
        &root.join("root.ffp"),
        &held_chain(&root, 0, 900),
        false,
        0xaa57_f295_2f7c_77e1,
    );
    let ops = dir.join("ops");
    let path = ops.join("ops.ffp");
    let (_, ids) = check(
        "new file",
        &path,
        &held_chain(&ops, 3, 900),
        false,
        0x7889_46be_5049_63d4,
    );
    assert_eq!(ids.len(), 4);
    let more = held_chain(&dir.join("more"), 1, 901).split_off(1);
    let onto = vec![job::InMemoryCheckpoint {
        parent: Some(job::ParentRef::Saved(ids[3].clone())),
        ..more.into_iter().next().unwrap()
    }];
    check("onto existing", &path, &onto, true, 0x0fc7_29a3_e052_c486);
}

/// A save of a project whose frames were located in another folder keeps
/// that folder: the saved row's frames still resolve there, so the editor
/// stays available.
#[test]
fn save_opens_the_project_once_keeping_the_located_folder() {
    let name = "save_keeps_the_located_folder";
    let (_, path) = two_saved(name);
    let located = common::tree(&format!("{name}_located"));
    let saved = Project::open(&path).unwrap();
    for source in &saved.manifest().sources {
        let frame = saved.source_path(source);
        std::fs::rename(&frame, located.join(frame.file_name().unwrap())).unwrap();
    }
    let mut c = AppController::new();
    c.set_scratch_root_for_test(common::tree(&format!("{name}_reopened")));
    common::open_and_settle(&mut c, &[path]);
    let tab = c.tab_id_at(0).unwrap();
    common::locate_and_settle(
        &mut c,
        focusforge_gui::entry::LocateTarget::Tab(tab),
        located,
    );
    assert!(c.editor_enabled(), "the located frames are the saved row's");
    common::enter_editor(&mut c);
    common::paint(
        &mut c,
        job::Op::frame_stroke(
            1,
            vec![Point { x: 14, y: 20 }, Point { x: 20, y: 30 }],
            7.0,
            0.2,
        ),
    );
    assert!(common::save_and_settle(&mut c, |_| panic!(
        "a saved tab never asks where"
    )));
    assert!(
        c.editor_enabled(),
        "after the save the saved row's frames still resolve into the located folder"
    );
}

#[test]
fn worker_jobs_reuse_the_held_project() {
    let dir = common::tree("worker_jobs_reuse_the_held_project");
    let path = dir.join("jobs.ffp");
    let (held, ids) = job::save_in_memory(
        &path,
        &held_chain(&dir.join("in"), 3, 900),
        &[],
        None,
        false,
    )
    .unwrap();
    let snapshot = held.snapshot();
    let fresh_render = |id: &str, out: &Path| {
        let mut project = Project::open(&path).unwrap();
        project::render_checkpoint(&mut project, id, out, None, None).unwrap();
        std::fs::read(out).unwrap()
    };
    let opens = project::structural_opens;

    let before = opens();
    let (composite, _) =
        job::render_checkpoint_planes(&snapshot, &dir.join("planes"), &ids[3], None).unwrap();
    assert_eq!(opens() - before, 0, "saved row render parses nothing");
    assert_eq!(
        std::fs::read(&composite).unwrap(),
        fresh_render(&ids[3], &dir.join("fresh-planes.tif"))
    );

    let unsaved = vec![job::InMemoryCheckpoint {
        parent: Some(job::ParentRef::Saved(ids[3].clone())),
        ..held_chain(&dir.join("unsaved"), 1, 901).swap_remove(1)
    }];
    let before = opens();
    let (row, _) = job::render_held_checkpoint_planes(
        Some(&snapshot),
        &unsaved,
        0,
        &dir.join("held-row.tif"),
        None,
        &dir.join("developed"),
    )
    .unwrap();
    assert_eq!(opens() - before, 0, "held row render parses nothing");
    let reference = dir.join("fresh-held-row.tif");
    let mut fresh = Project::open(&path).unwrap();
    project::render_unsaved_checkpoint(&unsaved, 0, Some(&mut fresh), &reference, None, None)
        .unwrap();
    assert_eq!(
        std::fs::read(&row).unwrap(),
        std::fs::read(&reference).unwrap()
    );

    let wanted = vec![
        (ids[1].clone(), dir.join("source-1.tif")),
        (ids[2].clone(), dir.join("source-2.tif")),
    ];
    let before = opens();
    let sources = job::render_checkpoint_sources(
        &composite,
        Some(&snapshot),
        &[],
        wanted.clone(),
        None,
        &dir.join("developed"),
    );
    assert_eq!(opens() - before, 0, "K = 2 brush sources parse nothing");
    assert_eq!(sources.len(), 2);
    for (id, out) in &wanted {
        assert_eq!(
            std::fs::read(out).unwrap(),
            fresh_render(id, &dir.join(format!("fresh-{id}.tif")))
        );
    }

    let exported = dir.join("export.tif");
    let before = opens();
    job::export_position(
        job::ExportSource::Saved {
            project: snapshot.clone(),
            id: ids[3].clone(),
        },
        &exported,
        &job::ExportOptions::default(),
        &job::MetadataOptions::default(),
        &dir.join("developed"),
    )
    .unwrap();
    assert_eq!(opens() - before, 0, "saved export parses nothing");
    let reference = dir.join("fresh-export.tif");
    project::export_checkpoint(
        &mut Project::open(&path).unwrap(),
        &ids[3],
        &reference,
        &job::ExportOptions::default(),
        &job::MetadataOptions::default(),
        None,
    )
    .unwrap();
    assert_eq!(
        std::fs::read(&exported).unwrap(),
        std::fs::read(&reference).unwrap()
    );

    // Pending strokes, one painting from a saved checkpoint.
    let pending = project::PendingState {
        composite: composite.clone(),
        ops: vec![Op::BrushStroke {
            source: StrokeSource::Checkpoint(ids[1].clone()),
            path: vec![Point { x: 6, y: 4 }, Point { x: 24, y: 20 }],
            radius: 6.0,
            softness: 0.3,
            mode: BrushMode::Normal,
            opacity: 0.8,
        }],
        sources: vec![dir.join("in/frame.tif")],
        registration: Registration::default(),
        reference: 0,
        description: "pending".to_string(),
        held: Vec::new(),
        raw_precision: Default::default(),
    };
    let export_pending = |out: &Path| {
        job::export_position(
            job::ExportSource::Pending {
                state: pending.clone(),
                project: Some(snapshot.clone()),
            },
            out,
            &job::ExportOptions::default(),
            &job::MetadataOptions::default(),
            &dir.join("developed"),
        )
        .unwrap();
        std::fs::read(out).unwrap()
    };
    let before = opens();
    let pending_export = export_pending(&dir.join("pending.tif"));
    assert_eq!(opens() - before, 0, "pending export parses nothing");
    let reference = dir.join("fresh-pending.tif");
    project::export_pending(
        &pending,
        Some(&mut Project::open(&path).unwrap()),
        &reference,
        &job::ExportOptions::default(),
        &job::MetadataOptions::default(),
        None,
    )
    .unwrap();
    assert_eq!(pending_export, std::fs::read(&reference).unwrap());

    let preview = focusforge_gui::source_previews::PreviewSource::Checkpoint {
        project: Some(focusforge_gui::source_previews::PreviewProject(
            snapshot.clone(),
        )),
        key: ids[3].clone(),
        stamp: 0,
        held: Default::default(),
        planes: Default::default(),
    };
    let render_preview = || {
        focusforge_gui::source_previews::render_source(
            &preview,
            job::host_budget(),
            &std::sync::atomic::AtomicBool::new(false),
        )
        .unwrap()
    };
    let before = opens();
    let pixels = render_preview();
    assert_eq!(opens() - before, 0, "checkpoint preview parses nothing");

    // None of these jobs reads the head Z-Map: with its blob corrupted in
    // place (same length, index unchanged) a fresh open refuses the file,
    // and each job still gives the output it gave before.
    let original = std::fs::read(&path).unwrap();
    let zmap = format!("blobs/{}.zst", held.checkpoint().zmap_blob);
    let (offset, len) = focusforge_core::project::container::Index::read(&path)
        .unwrap()
        .get(&zmap)
        .unwrap();
    let mut corrupted = original.clone();
    // A zstd skippable frame, which decodes to no bytes.
    let blob = &mut corrupted[offset as usize..(offset + len) as usize];
    blob.fill(0);
    blob[..4].copy_from_slice(&0x184D_2A50u32.to_le_bytes());
    blob[4..8].copy_from_slice(&(len as u32 - 8).to_le_bytes());
    std::fs::write(&path, &corrupted).unwrap();
    let refused = Project::open(&path)
        .err()
        .expect("a fresh open hashes the head Z-Map");
    assert!(
        matches!(&refused, project::ProjectError::Io { source, .. } if source.kind() == std::io::ErrorKind::UnexpectedEof),
        "{refused:?}"
    );
    let before = opens();
    let again: Vec<(String, PathBuf)> = wanted
        .iter()
        .map(|(id, out)| (id.clone(), out.with_extension("again.tif")))
        .collect();
    let sources = job::render_checkpoint_sources(
        &composite,
        Some(&snapshot),
        &[],
        again.clone(),
        None,
        &dir.join("developed"),
    );
    assert_eq!(sources.len(), 2, "brush sources read no head Z-Map");
    for ((_, first), (_, out)) in wanted.iter().zip(&again) {
        assert_eq!(std::fs::read(out).unwrap(), std::fs::read(first).unwrap());
    }
    let out = dir.join("export-again.tif");
    job::export_position(
        job::ExportSource::Saved {
            project: snapshot.clone(),
            id: ids[3].clone(),
        },
        &out,
        &job::ExportOptions::default(),
        &job::MetadataOptions::default(),
        &dir.join("developed"),
    )
    .expect("the saved export reads no head Z-Map");
    assert_eq!(
        std::fs::read(&out).unwrap(),
        std::fs::read(&exported).unwrap()
    );
    assert_eq!(
        export_pending(&dir.join("pending-again.tif")),
        pending_export
    );
    assert_eq!(render_preview(), pixels, "the preview reads no head Z-Map");
    assert_eq!(
        opens() - before,
        0,
        "the corrupted file is still the held state"
    );
    std::fs::write(&path, &original).unwrap();

    // A relocated project's jobs read the frames from the located folder.
    let located = dir.join("located");
    std::fs::create_dir_all(&located).unwrap();
    std::fs::rename(dir.join("in/frame.tif"), located.join("frame.tif")).unwrap();
    let mut held = held;
    held.relocate_sources(located.clone());
    let (composite, _) =
        job::render_checkpoint_planes(&held.snapshot(), &dir.join("located-planes"), &ids[3], None)
            .expect("the located frames are read");
    let reference = dir.join("fresh-located.tif");
    let mut fresh = Project::open(&path).unwrap();
    fresh.relocate_sources(located);
    project::render_checkpoint(&mut fresh, &ids[3], &reference, None, None).unwrap();
    assert_eq!(
        std::fs::read(&composite).unwrap(),
        std::fs::read(&reference).unwrap()
    );
}

/// The result worker's preview of `source` at `edge`, waiting for its outcome.
fn result_preview(
    edge: u32,
    source: focusforge_gui::source_previews::PreviewSource,
) -> focusforge_gui::source_previews::PreviewPixels {
    use focusforge_gui::source_previews::{PreviewRequest, PreviewWorker};
    let worker = PreviewWorker::for_results(edge);
    worker.set_visible(
        vec![PreviewRequest { tab_id: 1, source }],
        job::host_budget(),
    );
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if let Some(outcome) = worker.drain().pop() {
            return (*outcome.result.expect("the preview renders")).clone();
        }
        assert!(Instant::now() < deadline, "the preview never arrived");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// `image` rendered whole, reduced to `edge` the way a preview is, and
/// tonemapped for display.
fn reduced_render(
    image: &project::CheckpointImage,
    project: Option<&mut Project>,
    edge: u32,
) -> (u32, u32, Vec<u8>) {
    let spp = image.samples_per_pixel;
    assert_eq!(spp, 3, "the fixtures are three-sample");
    let scale = (f64::from(edge) / f64::from(image.width.max(image.height))).min(1.0);
    let target = |side: u32| (f64::from(side) * scale).round().max(1.0) as u32;
    let (width, height) = (target(image.width), target(image.height));
    let mut whole = vec![0u16; (image.width * image.height * spp) as usize];
    image
        .render(project, image.full(), &mut |band, rect| {
            for row in 0..rect.height {
                let at = (((rect.y + row) * image.width + rect.x) * spp) as usize;
                let from = (row * rect.width * spp) as usize;
                let len = (rect.width * spp) as usize;
                whole[at..at + len].copy_from_slice(&band[from..from + len]);
            }
            Ok(())
        })
        .unwrap();
    let mut reducer = focusforge_core::display::Downsampler::new_full_source(
        image.width,
        image.height,
        spp,
        width,
        height,
    );
    reducer.add_band(&whole, image.full());
    let samples = reducer.finish();
    let mut rgba = vec![0u8; (width * height * 4) as usize];
    focusforge_core::display::tonemap_cpu(&samples, width, height, 3, 0, &mut rgba);
    (width, height, rgba)
}

#[test]
fn render_ahead_preview_is_a_reduction_of_the_render() {
    use focusforge_gui::source_previews::{HeldSnapshot, PreviewProject, PreviewSource};
    let dir = common::tree("render_ahead_preview_is_a_reduction_of_the_render");
    let path = dir.join("previews.ffp");
    let chain = held_chain(&dir.join("in"), 1, 900);
    let (saved, ids) = job::save_in_memory(&path, &chain, &[], None, false).unwrap();
    let snapshot = saved.snapshot();
    let source = |project: Option<&project::ProjectSnapshot>,
                  key: &str,
                  held: &[job::InMemoryCheckpoint]| {
        PreviewSource::Checkpoint {
            project: project.map(|snapshot| PreviewProject(snapshot.clone())),
            key: key.to_string(),
            stamp: 0,
            held: HeldSnapshot(held.to_vec().into()),
            planes: Default::default(),
        }
    };
    let files = raw_files("render_ahead_preview_is_a_reduction_of_the_render_f32");
    let float_chain = vec![job::InMemoryCheckpoint {
        kind: job::InMemoryKind::Fused(job::HeldCheckpoint {
            composite: files.composite.clone(),
            zmap: files.zmap.clone(),
            width: RAW_W,
            height: RAW_H,
            sources: files.sources.clone(),
            algorithm: "laplacian".to_string(),
            params: Default::default(),
            align: None,
            registration: Registration::default(),
            composite_description: "held composite".to_string(),
            metrics: Default::default(),
            created_at: 900,
            raw_precision: Default::default(),
            compressed_composite: None,
        }),
        parent: None,
    }];
    let mut opened = Project::open(&path).unwrap();
    let saved_fused = project::CheckpointImage::prepare(&opened, &ids[0]).unwrap();
    let saved_retouched = project::CheckpointImage::prepare(&opened, &ids[1]).unwrap();
    let unsaved = project::CheckpointImage::prepare_unsaved(&chain, 1, None).unwrap();
    let float = project::CheckpointImage::prepare_unsaved(&float_chain, 0, None).unwrap();
    assert_eq!(float.sample_format, SampleFormat::F32);
    let cases = [
        (
            "saved fused",
            source(Some(&snapshot), &ids[0], &[]),
            [
                reduced_render(&saved_fused, Some(&mut opened), 24),
                reduced_render(&saved_fused, Some(&mut opened), 4096),
            ],
        ),
        (
            "saved retouched",
            source(Some(&snapshot), &ids[1], &[]),
            [
                reduced_render(&saved_retouched, Some(&mut opened), 24),
                reduced_render(&saved_retouched, Some(&mut opened), 4096),
            ],
        ),
        (
            "unsaved retouched",
            source(None, "held:1", &chain),
            [
                reduced_render(&unsaved, None, 24),
                reduced_render(&unsaved, None, 4096),
            ],
        ),
        (
            "32-bit float",
            source(None, "held:0", &float_chain),
            [
                reduced_render(&float, None, 12),
                reduced_render(&float, None, 4096),
            ],
        ),
    ];
    for (label, source, [below, above]) in cases {
        let low = if label == "32-bit float" { 12 } else { 24 };
        for (edge, (width, height, rgba)) in [(low, below), (4096, above)] {
            let preview = result_preview(edge, source.clone());
            assert_eq!(
                (preview.width, preview.height),
                (width, height),
                "{label} at edge {edge}"
            );
            assert!(
                preview.rgba == rgba,
                "{label} at edge {edge}: the pixels differ from the reduced render"
            );
        }
    }
    let (width, height, _) = reduced_render(&saved_fused, Some(&mut opened), 4096);
    assert_eq!((width, height), (32, 24), "an edge above the size keeps it");
}

#[test]
fn held_project_reuse_detects_a_changed_file() {
    let dir = common::tree("held_project_reuse_detects_a_changed_file");
    let path = dir.join("a.ffp");
    let other = dir.join("b.ffp");
    job::save_in_memory(&path, &held_chain(&dir.join("a"), 1, 900), &[], None, false).unwrap();
    job::save_in_memory(
        &other,
        &held_chain(&dir.join("b"), 1, 901),
        &[],
        None,
        false,
    )
    .unwrap();
    let render = |snapshot: &project::ProjectSnapshot, id: &str, label: &str| {
        let before = project::structural_opens();
        let (composite, _) =
            job::render_checkpoint_planes(snapshot, &dir.join(label), id, None).unwrap();
        assert_eq!(
            project::structural_opens() - before,
            1,
            "{label}: the changed file is opened in full"
        );
        let reference = dir.join(format!("{label}-fresh.tif"));
        let mut fresh = Project::open(&path).unwrap();
        project::render_checkpoint(&mut fresh, id, &reference, None, None).unwrap();
        assert_eq!(
            std::fs::read(&composite).unwrap(),
            std::fs::read(&reference).unwrap(),
            "{label}"
        );
    };

    // A snapshot starts with nothing verified.
    let held = Project::open(&path).unwrap();
    assert!(!held.verified_blobs().is_empty());
    let reopened = held.snapshot().open().unwrap();
    assert!(reopened.verified_blobs().is_empty());
    assert_eq!(reopened.plane_reads(&held.checkpoint().zmap_blob), 0);

    // Another process appends a checkpoint.
    let snapshot = held.snapshot();
    let appended = project::append_ops(
        &path,
        vec![job::Op::frame_stroke(
            0,
            vec![Point { x: 20, y: 4 }, Point { x: 26, y: 20 }],
            4.0,
            0.5,
        )],
        None,
    )
    .unwrap()
    .checkpoint;
    render(&snapshot, &appended, "appended");

    // The file is replaced by another project of the same length.
    std::fs::remove_file(&path).unwrap();
    job::save_in_memory(&path, &held_chain(&dir.join("a"), 1, 900), &[], None, false).unwrap();
    let snapshot = snapshot_of(&path);
    let replaced = std::fs::read(&other).unwrap();
    assert_eq!(
        std::fs::metadata(&path).unwrap().len(),
        replaced.len() as u64
    );
    assert_ne!(std::fs::read(&path).unwrap(), replaced);
    std::fs::write(&path, &replaced).unwrap();
    let head = Project::open(&other).unwrap().checkpoint().id.clone();
    render(&snapshot, &head, "replaced");

    // The file is truncated.
    let snapshot = snapshot_of(&path);
    let bytes = std::fs::read(&path).unwrap();
    std::fs::write(&path, &bytes[..100]).unwrap();
    let out = dir.join("truncated.tif");
    let refused = job::export_position(
        job::ExportSource::Saved {
            project: snapshot,
            id: head,
        },
        &out,
        &job::ExportOptions::default(),
        &job::MetadataOptions::default(),
        &dir.join("developed"),
    )
    .unwrap_err();
    let project::ProjectError::Truncated { .. } = Project::open(&path).err().unwrap() else {
        panic!("a fresh open refuses the truncated file as truncated");
    };
    assert_eq!(
        refused.to_string(),
        Project::open(&path).err().unwrap().to_string()
    );
    assert!(!out.exists() && !project::partial_path(&out).exists());
}

// ---------------------------------------------------------------------
// The poll timer's job view is built only when the run state, its
// progress, the fuse control or the toolbar preview changed.
// ---------------------------------------------------------------------

/// Calls [`AppController::job_view_if_changed`] until two successive reads
/// of the progress 200 ms apart agree, returning the last view it built.
fn job_view_once_still(controller: &mut AppController) -> focusforge_gui::JobView {
    let mut built = controller.job_view_if_changed();
    loop {
        std::thread::sleep(Duration::from_millis(200));
        match controller.job_view_if_changed() {
            Some(view) => built = Some(view),
            None => return built.expect("a changed state builds one view"),
        }
    }
}

#[test]
fn job_view_is_rebuilt_only_on_change() {
    let mut controller = common::tiled_controller("job_view_on_change", 2);
    open_mantis64_tab(&mut controller, "job_view_on_change_b", 2);
    controller.select_project(0);
    controller.hold_fuse_after_for_test(Some(1));
    assert!(controller.start_fuse());
    let start = Instant::now();
    let first_unit = loop {
        let view = controller.job_view();
        if view.stage_word == Text::new(TextKey::PhaseFusing) && view.fraction > 0.0 {
            break view;
        }
        assert!(
            start.elapsed() < Duration::from_secs(60),
            "no fused unit: {view:?}"
        );
        std::thread::sleep(Duration::from_millis(5));
    };
    assert_eq!(english(&first_unit.step_text), "25%");
    controller.pause_or_resume();
    assert_eq!(controller.job_view().state, job::RunState::Paused);
    let held = job_view_once_still(&mut controller);
    assert_eq!(held, controller.job_view(), "held at pause");
    for _ in 0..3 {
        assert_eq!(controller.job_view_if_changed(), None, "nothing changed");
    }

    controller.pause_or_resume();
    let resumed = controller.job_view_if_changed();
    assert_eq!(
        resumed.map(|view| view.state),
        Some(job::RunState::Running),
        "resuming changes the run state"
    );
    controller.hold_fuse_after_for_test(Some(2));
    let start = Instant::now();
    let advanced = loop {
        if let Some(view) = controller.job_view_if_changed()
            && view.state == job::RunState::Running
            && view.stage_word == Text::new(TextKey::PhaseFusing)
            && view.fraction > held.fraction
        {
            break view;
        }
        assert!(
            start.elapsed() < Duration::from_secs(60),
            "no view with more progress: {:?}",
            controller.job_view()
        );
        std::thread::sleep(Duration::from_millis(5));
    };
    assert_eq!(english(&advanced.step_text), "50%");
    assert_eq!(advanced, controller.job_view(), "progress inside the run");
    assert_eq!(controller.job_view_if_changed(), None, "held again");
    controller.hold_fuse_after_for_test(None);
    common::wait_for_settle(&mut controller, Duration::from_secs(120))
        .expect("the resumed run completes");
    assert_eq!(
        controller.job_view_if_changed(),
        Some(controller.job_view()),
        "a finished run"
    );
    assert_eq!(controller.job_view_if_changed(), None);

    controller.select_project(1);
    let other = controller.job_view_if_changed();
    assert_eq!(other, Some(controller.job_view()), "a tab switch");
    assert_eq!(controller.job_view_if_changed(), None);
    controller.select_project(0);
    assert_eq!(
        controller.job_view_if_changed(),
        Some(controller.job_view()),
        "back on the first tab"
    );
    assert_eq!(controller.job_view_if_changed(), None);

    controller.set_toolbar_preview("failed");
    assert_eq!(
        controller.job_view_if_changed(),
        Some(controller.job_view()),
        "a toolbar preview"
    );
    assert_eq!(controller.job_view_if_changed(), None);
    controller.cancel_fuse();
    common::settle_all(&mut controller);

    let mut failing = AppController::new();
    failing.set_scratch_root_for_test(common::tree("job_view_on_change_failing_scratch"));
    common::open_unreadable_frames(&mut failing, "job_view_on_change_failing");
    assert_eq!(failing.job_view_if_changed(), Some(failing.job_view()));
    assert_eq!(failing.job_view_if_changed(), None);
    assert!(failing.start_fuse());
    common::settle_all(&mut failing);
    let failed = failing.job_view_if_changed();
    assert!(
        matches!(&failed, Some(view) if matches!(view.state, job::RunState::Failed(_))),
        "a failure: {failed:?}"
    );
    assert_eq!(failed, Some(failing.job_view()));
    assert_eq!(failing.job_view_if_changed(), None);
}

/// A failed save's record: the save headline, and the file name and the cause
/// as values of one sentence, the cause unchanged.
fn assert_failed_save(notification: &Notification, target: &Path) {
    let name = target.file_name().unwrap().to_string_lossy();
    assert_eq!(notification.title, Text::new(TextKey::SaveFailed));
    assert_eq!(notification.message.key, TextKey::CouldNotSave);
    let [file, cause] = notification.message.values.as_slice() else {
        panic!("a file and a cause: {:?}", notification.message);
    };
    assert_eq!(file.as_str(), name);
    assert!(cause.contains(&target.display().to_string()), "{cause}");
    assert_eq!(
        focusforge_gui::texts::english(&notification.message),
        format!("Couldn't save {name}: {cause}")
    );
    assert_eq!(notification.detail, None);
}
