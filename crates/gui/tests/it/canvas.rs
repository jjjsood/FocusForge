// SPDX-License-Identifier: GPL-3.0-only

//! The canvas: the display path's no-readback and no-CPU-tonemap
//! invariants (source scans), the display format's refuse-by-name
//! contract, the texture-reuse rule, and both panes' chrome geometry.

use crate::common;
use focusforge_gui::Shell;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use common::{RAW_H, RAW_W, RAW_WHOLE, open_fixture_tab, write_float_composite};
use focusforge_core::io::TiffHeader;
use focusforge_gui::AppWindow;
use focusforge_gui::canvas::{
    CanvasFeed, DISPLAY_FORMAT, FrameSource, RepaintGate, TextureSpec, draw_rect_fits,
    needs_realloc, truncate_pane_label, truncate_tail, validate_display_format,
};
use focusforge_gui::job;
use focusforge_gui::texts::{Text, TextKey};
use focusforge_gui::viewport::PaneRect;
use focusforge_gui::{AppController, OpenOutcome};
use i_slint_backend_testing::ElementQuery;
use slint::ComponentHandle;

#[test]
fn display_path_has_no_readback() {
    let forbidden = [
        "map_async",
        "copy_texture_to_buffer",
        "download_buffer",
        "download_f32",
        "MAP_READ",
    ];
    for path in common::find_rust_files(&common::src_dir()) {
        let contents = fs::read_to_string(&path).unwrap();
        let stripped = common::strip_line_comments(&contents);
        for needle in forbidden {
            assert!(
                !stripped.contains(needle),
                "{}: contains {needle:?} -- the display path must perform no CPU round-trip",
                path.display()
            );
        }
    }
}

#[test]
fn no_cpu_tonemap_in_the_gui_crate() {
    // These files reduce a stored composite or original source on a worker,
    // outside the interactive display path this scan protects.
    const EXEMPT: &[&str] = &["overlay.rs", "source_previews.rs"];
    let forbidden = ["tonemap_cpu", "reduce16to8"];
    for path in common::find_rust_files(&common::src_dir()) {
        if path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|name| EXEMPT.contains(&name))
        {
            continue;
        }
        let contents = fs::read_to_string(&path).unwrap();
        let stripped = common::strip_line_comments(&contents);
        for needle in forbidden {
            assert!(
                !stripped.contains(needle),
                "{}: contains {needle:?} -- the composite's samples must never be \
                 converted to 8 bit in crates/gui",
                path.display()
            );
        }
    }
}

/// The "one viewport over two panes" invariant, enforced by name in
/// `canvas::check_pane_dimensions`, a pure function.
#[test]
fn check_pane_dimensions_refuses_a_composite_zmap_mismatch_by_name() {
    use focusforge_gui::canvas::{CanvasError, check_pane_dimensions};

    match check_pane_dimensions((8, 8), (4, 4)) {
        Err(CanvasError::PaneDimensionsDiffer { composite, zmap }) => {
            assert_eq!(composite, (8, 8));
            assert_eq!(zmap, (4, 4));
        }
        other => panic!("expected PaneDimensionsDiffer, got {other:?}"),
    }
    assert!(check_pane_dimensions((8, 8), (8, 8)).is_ok());
}

#[test]
fn display_format_is_rgba8unorm() {
    assert_eq!(DISPLAY_FORMAT, "Rgba8Unorm");
    assert!(validate_display_format(DISPLAY_FORMAT).is_ok());
    assert!(
        validate_display_format("Rgba8UnormSrgb").is_err(),
        "any other format name must be refused by name here"
    );
    assert!(validate_display_format("Bgra8Unorm").is_err());
}

#[test]
fn texture_is_reused_across_frames() {
    let a = TextureSpec {
        width: 512,
        height: 512,
    };
    let same = TextureSpec {
        width: 512,
        height: 512,
    };
    let wider = TextureSpec {
        width: 600,
        height: 512,
    };
    let taller = TextureSpec {
        width: 512,
        height: 600,
    };

    assert!(
        !needs_realloc(Some(a), same),
        "an identical size must not trigger a re-allocation"
    );
    assert!(
        needs_realloc(Some(a), wider),
        "a wider wanted size must trigger a re-allocation"
    );
    assert!(
        needs_realloc(Some(a), taller),
        "a taller wanted size must trigger a re-allocation"
    );
    assert!(
        needs_realloc(None, a),
        "no current texture must trigger a (first) allocation"
    );
}

#[test]
fn repaint_gate_collapses_requests_until_taken() {
    let gate = RepaintGate::default();
    assert!(gate.request(), "the first request schedules a repaint");
    for _ in 0..100 {
        assert!(!gate.request(), "later requests ride the scheduled one");
    }
    assert!(gate.take(), "the scheduled repaint finds a pending request");
    assert!(!gate.take(), "taking twice finds nothing pending");
    assert!(gate.request(), "the gate re-arms after a take");
}

#[test]
fn undo_and_redo_refresh_window_without_another_pointer_event() {
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::{Arc, Mutex};

    common::init_window_backend();
    let app = AppWindow::new().unwrap();
    let controller = Arc::new(Mutex::new(AppController::new()));
    let canvas = Rc::new(RefCell::new(focusforge_gui::bridge::Canvas::default()));
    let _installed = focusforge_gui::bridge::install(
        &app,
        controller.clone(),
        canvas,
        Rc::new(RefCell::new(None)),
    );
    let expected = controller.lock().unwrap().zoom_readout();

    for action in [
        Box::new(|| app.global::<Shell>().invoke_undo_requested()) as Box<dyn Fn()>,
        Box::new(|| app.global::<Shell>().invoke_redo_requested()),
        Box::new(|| app.invoke_canvas_key_pressed("z".into(), true, false, false)),
        Box::new(|| app.invoke_canvas_key_pressed("z".into(), true, true, false)),
    ] {
        app.global::<Shell>().set_zoom_readout("stale".into());
        action();
        assert_eq!(app.global::<Shell>().get_zoom_readout(), expected);
    }
}

/// A rect far larger than a small composite: an 8192x5464 viewport rect
/// against a 501x508 composite is refused, an exact-fit and an interior
/// rect are not.
#[test]
fn a_read_past_the_composite_draws_nothing_instead_of_panicking() {
    assert!(
        !draw_rect_fits((501, 508), (0, 0, 8192, 5464)),
        "a rect far larger than the frame must be refused"
    );
    assert!(
        draw_rect_fits((501, 508), (0, 0, 501, 508)),
        "a rect exactly matching the frame must be accepted"
    );
    assert!(
        draw_rect_fits((501, 508), (10, 10, 100, 100)),
        "a rect strictly inside the frame must be accepted"
    );
    assert!(
        !draw_rect_fits((501, 508), (450, 0, 100, 508)),
        "a rect whose x + width overflows the frame's width must be refused"
    );
    assert!(
        !draw_rect_fits((501, 508), (0, 450, 501, 100)),
        "a rect whose y + height overflows the frame's height must be refused"
    );
    assert!(
        !draw_rect_fits((501, 508), (0, 0, 0, 508)),
        "a zero-width rect must be refused"
    );
}

#[test]
fn renderer_refuses_invalid_visible_draw_before_guarding() {
    use focusforge_gui::gpu_canvas::CanvasRenderer;
    use focusforge_gui::viewport::PaneDraw;
    use std::num::NonZeroU32;

    let Some(shared) = focusforge_gpu::device::shared_device_or_skip() else {
        return;
    };
    let (composite, zmap) = golden_plane_files();
    let mut renderer = CanvasRenderer::new();
    renderer.attach_device(shared.device().clone(), shared.queue().clone());
    renderer.set_planes(&composite, Some(&zmap)).unwrap();
    let draw = PaneDraw {
        src: (0, 0, 16, 16),
        dst: (0.0, 0.0, 16.0, 16.0),
        crop: (0.0, 0.0, 16.0, 16.0),
        pixelated: true,
        step: NonZeroU32::MIN,
    };

    for src in [(0, 0, 0, 16), (0, 0, 16, 0), (600, 0, 10, 10)] {
        assert!(
            renderer
                .request_planes(&PaneDraw { src, ..draw }, None, None)
                .is_none(),
            "invalid visible draw {src:?} must be refused before guard expansion"
        );
    }
}

#[test]
fn cached_redraw_refuses_invalid_visible_draw_without_losing_coverage() {
    use focusforge_gui::canvas::Pane;
    use focusforge_gui::gpu_canvas::CanvasRenderer;
    use focusforge_gui::viewport::PaneDraw;
    use std::num::NonZeroU32;

    let Some(shared) = focusforge_gpu::device::shared_device_or_skip() else {
        return;
    };
    let (composite, zmap) = golden_plane_files();
    let frame = common::fixture_frame("mantis-64", 0);
    let mut renderer = CanvasRenderer::new();
    renderer.attach_device(shared.device().clone(), shared.queue().clone());
    renderer.set_planes(&composite, Some(&zmap)).unwrap();
    renderer
        .set_frame(&frame, None, job::host_budget())
        .expect("fixture frame opens");
    let plane = PaneDraw {
        src: (128, 128, 16, 16),
        dst: (0.0, 0.0, 16.0, 16.0),
        crop: (0.0, 0.0, 16.0, 16.0),
        pixelated: true,
        step: NonZeroU32::MIN,
    };
    let frame = PaneDraw {
        src: (8, 8, 16, 16),
        ..plane
    };
    renderer
        .redraw_planes(&plane, None, None)
        .expect("valid plane coverage publishes");
    renderer
        .redraw_frame(&frame)
        .expect("valid frame coverage publishes");
    let plane_placement = renderer
        .placement(Pane::Composite, &plane)
        .expect("plane coverage is present")
        .1;
    let frame_placement = renderer
        .placement(Pane::Frame, &frame)
        .expect("frame coverage is present")
        .1;

    for src in [(128, 128, 0, 16), (512, 128, 1, 1)] {
        assert!(
            renderer
                .redraw_planes(&PaneDraw { src, ..plane }, None, None)
                .is_none(),
            "invalid plane draw {src:?} must never use cached coverage"
        );
    }
    for src in [(8, 8, 0, 16), (64, 8, 1, 1)] {
        assert!(
            renderer.redraw_frame(&PaneDraw { src, ..frame }).is_none(),
            "invalid frame draw {src:?} must never use cached coverage"
        );
    }
    assert_eq!(
        renderer.placement(Pane::Composite, &plane).unwrap().1,
        plane_placement,
        "invalid plane redraw leaves valid coverage intact"
    );
    assert_eq!(
        renderer.placement(Pane::Frame, &frame).unwrap().1,
        frame_placement,
        "invalid frame redraw leaves valid coverage intact"
    );
}

#[test]
fn pending_pan_keeps_retained_coverage_inside_current_crop_until_latest_publish() {
    use focusforge_gui::canvas::Pane;
    use focusforge_gui::gpu_canvas::CanvasRenderer;
    use focusforge_gui::viewport::PaneDraw;
    use std::num::NonZeroU32;

    let Some(shared) = focusforge_gpu::device::shared_device_or_skip() else {
        return;
    };
    let (composite, zmap) = golden_plane_files();
    let mut renderer = CanvasRenderer::new();
    renderer.attach_device(shared.device().clone(), shared.queue().clone());
    renderer.set_planes(&composite, Some(&zmap)).unwrap();
    let first = PaneDraw {
        src: (128, 128, 128, 128),
        dst: (0.0, 0.0, 128.0, 128.0),
        crop: (0.0, 0.0, 128.0, 128.0),
        pixelated: true,
        step: NonZeroU32::MIN,
    };
    renderer
        .redraw_planes(&first, None, None)
        .expect("the initial coverage publishes");

    // This leaves 20 source pixels inside the retained texture and asks the
    // preparer for the rest. Keep that job unpublished to model its worker
    // read being in flight while Slint renders the last texture.
    let current = PaneDraw {
        src: (300, 128, 128, 128),
        ..first
    };
    let pending = renderer
        .request_planes(&current, None, None)
        .expect("a pan beyond retained coverage requires a latest job");
    let (_, retained) = renderer
        .placement(Pane::Composite, &current)
        .expect("the previous texture remains available while the job is pending");
    let crop = current.crop;
    assert!(
        retained.0 < crop.0 && retained.0 + retained.2 > crop.0,
        "old coverage overlaps only the left edge of the current crop"
    );
    assert!(
        retained.0 + retained.2 < crop.0 + crop.2,
        "without the current-crop clip, old pixels would leave a stale edge and black surplus"
    );

    let (x, y, width, height) = pending.draw.src;
    let rects = pending.patch.as_ref().map_or_else(
        || vec![focusforge_core::tile::Rect::new(x, y, width, height)],
        |patch| patch.rects.clone(),
    );
    let spp = pending.reader.samples_per_pixel() as usize;
    let step = pending.draw.step;
    let mut samples = Vec::new();
    for rect in rects {
        let at = samples.len();
        samples.resize(
            at + rect.width.div_ceil(step.get()) as usize
                * rect.height.div_ceil(step.get()) as usize
                * spp,
            0,
        );
        pending
            .reader
            .read_step_into(rect, step, &mut samples[at..])
            .expect("the latest job reads");
    }
    renderer
        .publish_edited(&pending, &mut samples.to_vec(), &[], &[], None)
        .expect("the latest job publishes");
    let (_, latest) = renderer
        .placement(Pane::Composite, &current)
        .expect("the latest coverage replaces retained coverage");
    assert_eq!(latest, current.place(pending.draw.src));
    assert!(
        latest.0 <= crop.0
            && latest.1 <= crop.1
            && latest.0 + latest.2 >= crop.0 + crop.2
            && latest.1 + latest.3 >= crop.1 + crop.3,
        "the current crop clips the guarded latest texture to the exact visible draw"
    );
}

// ---------------------------------------------------------------------
// The renderer cell follows the active tab: routing tests over two real
// projects of different sizes (`fixtures/mantis-64`, `fixtures/mantis-512`),
// driven through `AppController` with no window and no GPU, asserting on
// `canvas_feed`'s answer.
// ---------------------------------------------------------------------

/// A controller with two sealed tabs open -- tab 0 from `fixtures/mantis-64`
/// (64x64), tab 1 from `fixtures/mantis-512` (512x512), the size mismatch
/// a background run must survive. Tab 1 is active on return, the same
/// order a person opening a small project and then a large one would reach.
fn two_sealed_tabs(name: &str) -> AppController {
    let mut controller = AppController::new();
    controller.set_scratch_root_for_test(common::tree(&format!("{name}_scratch")));
    open_fixture_tab(&mut controller, name, "mantis-64", 3);
    assert!(controller.start_fuse());
    common::wait_for_settle(&mut controller, Duration::from_secs(60))
        .expect("the small fixture must fuse");
    open_fixture_tab(&mut controller, name, "mantis-512", 2);
    assert!(controller.start_fuse());
    common::wait_for_settle(&mut controller, Duration::from_secs(120))
        .expect("the large fixture must fuse");
    controller
}

/// Calls `canvas_feed(loaded)`, panicking with the actual answer unless it
/// is `Load`, and returns the composite path it carries -- what most of
/// these tests use to confirm which tab's own planes just got loaded.
/// A saved row answers `Clear` or `Keep` until its render settles, so the
/// feed is repeated after each settle for up to a minute.
fn load_path(controller: &mut AppController, loaded: Option<usize>) -> PathBuf {
    let start = Instant::now();
    loop {
        match controller.canvas_feed(loaded) {
            CanvasFeed::Load { composite, .. } => return composite,
            other if start.elapsed() > Duration::from_secs(60) => {
                panic!("expected CanvasFeed::Load, got {other:?}")
            }
            _ => {
                controller.settle_checkpoint_render();
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }
}

/// Fuses `background_set`'s own (first-opened) tab while `foreground_set`'s
/// tab is active, asserting the active tab's already-loaded planes survive
/// the background run's completion unchanged (asserted separately by
/// `a_read_past_the_composite_draws_nothing_instead_of_panicking`).
fn background_run_leaves_canvas_alone(name: &str, background_set: &str, foreground_set: &str) {
    let mut controller = AppController::new();
    controller.set_scratch_root_for_test(common::tree(&format!("{name}_scratch")));
    open_fixture_tab(&mut controller, name, background_set, 2);
    assert!(controller.start_fuse());
    common::wait_for_settle(&mut controller, Duration::from_secs(60))
        .expect("the background tab's first fuse must complete");
    open_fixture_tab(&mut controller, name, foreground_set, 2);
    assert!(controller.start_fuse());
    common::wait_for_settle(&mut controller, Duration::from_secs(120))
        .expect("the foreground tab's first fuse must complete");
    assert_eq!(controller.active_project(), Some(1));

    // A real repaint would already have loaded the active (foreground)
    // tab's own planes by this point.
    assert!(matches!(
        controller.canvas_feed(None),
        CanvasFeed::Load { tab: 1, .. }
    ));

    // Re-fuse the background tab while the foreground tab stays active.
    controller.select_project(0);
    assert!(controller.start_fuse());
    controller.select_project(1);
    assert_eq!(
        controller.active_project(),
        Some(1),
        "switching tabs mid-run must not disturb which tab the run belongs to"
    );
    common::wait_for_settle(&mut controller, Duration::from_secs(60))
        .expect("the background tab's run must still settle while another tab is active");

    assert!(
        matches!(controller.canvas_feed(Some(1)), CanvasFeed::Keep),
        "a run completing on a background tab must leave the active tab's canvas alone"
    );
}

#[test]
fn a_background_run_completing_does_not_reload_the_active_tabs_canvas() {
    background_run_leaves_canvas_alone("bg_small_under_large", "mantis-64", "mantis-512");
    background_run_leaves_canvas_alone("bg_large_under_small", "mantis-512", "mantis-64");
}

#[test]
fn a_foreground_run_completing_still_feeds_the_canvas() {
    let mut controller = AppController::new();
    controller.set_scratch_root_for_test(common::tree("fg_scratch"));
    open_fixture_tab(&mut controller, "fg", "mantis-64", 3);
    assert!(controller.start_fuse());
    common::wait_for_settle(&mut controller, Duration::from_secs(60))
        .expect("the first fuse must complete");

    // The canvas already holds the (only, active) tab's planes.
    assert!(matches!(
        controller.canvas_feed(None),
        CanvasFeed::Load { tab: 0, .. }
    ));
    assert!(matches!(controller.canvas_feed(Some(0)), CanvasFeed::Keep));

    // A second run on the same, still-active tab: the owner already
    // matches, but the planes on disk changed underneath it -- the case
    // `Keep` alone cannot distinguish from the first run.
    assert!(
        controller.start_fuse(),
        "pressing Fuse stack again on an Opened tab must run the pipeline again"
    );
    common::wait_for_settle(&mut controller, Duration::from_secs(60))
        .expect("the second fuse must complete");
    assert!(matches!(
        controller.canvas_feed(Some(0)),
        CanvasFeed::Load { tab: 0, .. }
    ));
}

#[test]
fn a_tab_switch_feeds_the_active_tabs_planes() {
    let mut controller = two_sealed_tabs("switch");
    let large = load_path(&mut controller, None);

    controller.select_project(0);
    let small = load_path(&mut controller, Some(1));
    assert_ne!(
        small, large,
        "switching tabs must load the newly active tab's own planes"
    );

    controller.select_project(1);
    let large_again = load_path(&mut controller, Some(0));
    assert_eq!(
        large_again, large,
        "switching back must load the same tab's own planes again"
    );
}

#[test]
fn switching_to_an_unfused_tab_shows_no_stale_planes() {
    let mut controller = AppController::new();
    controller.set_scratch_root_for_test(common::tree("unfused_scratch"));
    open_fixture_tab(&mut controller, "unfused", "mantis-64", 3);
    assert!(controller.start_fuse());
    common::wait_for_settle(&mut controller, Duration::from_secs(60))
        .expect("the fuse must complete");
    // The canvas now holds tab 0's planes.
    let _ = load_path(&mut controller, None);

    // A second tab, opened but never fused -- nothing sealed to show yet.
    open_fixture_tab(&mut controller, "unfused", "mantis-512", 2);
    assert_eq!(controller.active_project(), Some(1));
    assert!(matches!(controller.canvas_feed(Some(0)), CanvasFeed::Clear));
}

#[test]
fn closing_the_active_tab_feeds_the_neighbour() {
    // The active tab itself closes; the tab that slides into its own raw
    // index is a different project, so the coincidence of the index
    // matching must not read as "nothing changed".
    let mut controller = AppController::new();
    controller.set_scratch_root_for_test(common::tree("close_active_scratch"));
    open_fixture_tab(&mut controller, "close_active", "mantis-64", 3);
    assert!(controller.start_fuse());
    common::wait_for_settle(&mut controller, Duration::from_secs(60)).expect("tab 0 must fuse");
    open_fixture_tab(&mut controller, "close_active", "mantis-512", 2);
    assert!(controller.start_fuse());
    common::wait_for_settle(&mut controller, Duration::from_secs(120)).expect("tab 1 must fuse");
    open_fixture_tab(&mut controller, "close_active", "mantis-64", 3);
    assert!(controller.start_fuse());
    common::wait_for_settle(&mut controller, Duration::from_secs(60)).expect("tab 2 must fuse");

    controller.select_project(1);
    let middle = load_path(&mut controller, None);
    controller.close_project(1);
    assert_eq!(
        controller.active_project(),
        Some(1),
        "closing the middle of three tabs re-selects the tab that slides into its place"
    );
    match controller.canvas_feed(Some(1)) {
        CanvasFeed::Load { tab, composite, .. } => {
            assert_eq!(tab, 1);
            assert_ne!(
                composite, middle,
                "the tab that slides into the closed one's raw index must load its own \
                 planes, not the just-closed tab's stale ones"
            );
        }
        other => {
            panic!("expected a reload after the close renumbered the active tab, got {other:?}")
        }
    }

    // Tab 2 is active and loaded; closing tab 0 (not the active tab)
    // renumbers tab 2 down to index 1 -- the same raw index a stale,
    // unrelated load could have left behind.
    let mut controller = AppController::new();
    controller.set_scratch_root_for_test(common::tree("close_bg_scratch"));
    open_fixture_tab(&mut controller, "close_bg", "mantis-64", 3);
    assert!(controller.start_fuse());
    common::wait_for_settle(&mut controller, Duration::from_secs(60)).expect("tab 0 must fuse");
    open_fixture_tab(&mut controller, "close_bg", "mantis-64", 3);
    assert!(controller.start_fuse());
    common::wait_for_settle(&mut controller, Duration::from_secs(60)).expect("tab 1 must fuse");
    open_fixture_tab(&mut controller, "close_bg", "mantis-512", 2);
    assert!(controller.start_fuse());
    common::wait_for_settle(&mut controller, Duration::from_secs(120)).expect("tab 2 must fuse");

    let tab2 = load_path(&mut controller, None);
    controller.close_project(0);
    assert_eq!(
        controller.active_project(),
        Some(1),
        "closing tab 0 while tab 2 is active renumbers it down to index 1"
    );
    // Simulates a canvas that still holds tab 1's own (stale) planes from
    // an earlier switch never reconciled again before this close --
    // exactly the raw index the renumbered active tab now also carries.
    match controller.canvas_feed(Some(1)) {
        CanvasFeed::Load { tab, composite, .. } => {
            assert_eq!(tab, 1);
            assert_eq!(
                composite, tab2,
                "the renumbered tab must load the project that was actually active before \
                 the close, not whatever the coincidentally matching raw index last held"
            );
        }
        other => panic!("expected a reload, got {other:?}"),
    }
}

/// `composite_ready` follows the *active* tab's own checkpoint count: false
/// with no tab active, false right after opening (no run yet), true once
/// that tab's own fuse settles, false while a second, never-fused tab is
/// active even though the first tab is fused, true again on returning to
/// the fused tab.
#[test]
fn composite_ready_follows_the_active_tabs_own_fuse() {
    let mut controller = AppController::new();
    assert!(
        !controller.composite_ready(),
        "no active tab has no composite to show"
    );

    controller.set_scratch_root_for_test(common::tree("composite_ready_scratch"));
    open_fixture_tab(&mut controller, "composite_ready", "mantis-64", 2);
    assert!(
        !controller.composite_ready(),
        "a freshly opened tab has no composite until its first fuse"
    );

    assert!(controller.start_fuse());
    common::wait_for_settle(&mut controller, Duration::from_secs(60))
        .expect("the first fuse must complete");
    assert!(
        controller.composite_ready(),
        "the active tab's own settled fuse must flip it true"
    );
    assert!(matches!(
        controller.canvas_feed(None),
        CanvasFeed::Load { tab: 0, .. }
    ));

    open_fixture_tab(&mut controller, "composite_ready", "mantis-512", 2);
    assert!(
        !controller.composite_ready(),
        "a second, never-fused tab being active must read false, even though tab 0 is fused"
    );

    controller.select_project(0);
    assert!(
        controller.composite_ready(),
        "returning to the fused tab must read true again"
    );

    controller.select_plus();
    assert!(
        !controller.composite_ready(),
        "\"+\" selected must read false, even though tab 0 is fused"
    );

    controller.select_project(0);
    assert!(
        controller.composite_ready(),
        "leaving \"+\" for the fused tab must read true again"
    );
}

#[test]
fn opening_a_saved_project_feeds_its_own_planes() {
    let mut controller = AppController::new();
    controller.set_scratch_root_for_test(common::tree("saved_scratch"));
    let root = open_fixture_tab(&mut controller, "saved", "mantis-64", 3);
    assert!(controller.start_fuse());
    common::wait_for_settle(&mut controller, Duration::from_secs(60))
        .expect("the fuse must complete");
    let title = controller.project_tabs()[0].title.clone();
    let ffp = root.join(format!("{title}.ffp"));
    assert!(controller.save_active_project(|proposed| Some(proposed.to_path_buf())));
    assert!(ffp.is_file());

    open_fixture_tab(&mut controller, "saved", "mantis-512", 2);
    assert!(controller.start_fuse());
    common::wait_for_settle(&mut controller, Duration::from_secs(120))
        .expect("the second fuse must complete");
    assert!(matches!(
        controller.canvas_feed(None),
        CanvasFeed::Load { tab: 1, .. }
    ));

    // Reopening the saved `.ffp` mid-session lands a third tab and must
    // load its own planes, not the tab it displaced.
    assert!(matches!(
        common::open_and_settle(&mut controller, &[ffp]),
        OpenOutcome::Opened(_)
    ));
    assert_eq!(controller.active_project(), Some(2));
    let composite = load_path(&mut controller, Some(1));
    assert!(composite.is_file());
    assert!(matches!(
        controller.canvas_feed(Some(1)),
        CanvasFeed::Load { tab: 2, .. }
    ));
}

/// A fused and saved `.ffp` of `set`'s first `count` frames, written by a
/// throwaway controller whose scratch root nobody else reads.
fn sealed_project(name: &str, set: &str, count: usize) -> PathBuf {
    let mut controller = AppController::new();
    controller.set_scratch_root_for_test(common::tree(&format!("{name}_{set}_writer")));
    open_fixture_tab(&mut controller, name, set, count);
    assert!(controller.start_fuse());
    common::wait_for_settle(&mut controller, Duration::from_secs(120))
        .expect("the fixture must fuse");
    let mut target = None;
    assert!(common::save_and_settle(&mut controller, |proposed| {
        target = Some(proposed.to_path_buf());
        target.clone()
    }));
    target.expect("a never-saved tab asks where to save")
}

fn head_of(ffp: &Path) -> String {
    focusforge_core::project::Project::open(ffp)
        .unwrap()
        .checkpoint()
        .id
        .clone()
}

/// A controller over its own scratch root, with `ffps` opened in order.
fn controller_over(scratch: &Path, ffps: &[&Path]) -> AppController {
    let mut controller = AppController::new();
    controller.set_scratch_root_for_test(scratch.to_path_buf());
    for ffp in ffps {
        assert!(matches!(
            common::open_and_settle(&mut controller, &[ffp.to_path_buf()]),
            OpenOutcome::Opened(_)
        ));
    }
    controller
}

#[test]
fn an_opened_project_feeds_its_planes_once_the_render_settles() {
    let ffp = sealed_project("render_settles", "mantis-64", 3);
    let scratch = common::tree("render_settles_scratch");
    let mut controller = controller_over(&scratch, &[&ffp]);

    assert!(matches!(controller.canvas_feed(None), CanvasFeed::Clear));
    assert!(controller.take_render_started());
    assert!(controller.materialize_active_tab_planes().is_none());
    common::settle_render(&mut controller);
    let dir = job::checkpoint_plane_dir(&scratch, &ffp, &head_of(&ffp));
    match controller.canvas_feed(None) {
        CanvasFeed::Load {
            composite, zmap, ..
        } => {
            let zmap = zmap.expect("a readable Z-Map feeds the canvas");
            assert!(composite.starts_with(&dir) && zmap.starts_with(&dir));
            assert!(composite.is_file() && zmap.is_file());
        }
        other => panic!("the settled render must load, got {other:?}"),
    }

    let mut second = controller_over(&scratch, &[&ffp]);
    assert!(matches!(
        second.canvas_feed(None),
        CanvasFeed::Load { tab: 0, .. }
    ));
    assert!(
        !second.take_render_started(),
        "a fresh cache needs no render"
    );
}

#[test]
fn a_saved_rows_planes_never_feed_a_tab_switched_to_meanwhile() {
    let small = sealed_project("switched_meanwhile", "mantis-64", 3);
    let large = sealed_project("switched_meanwhile", "mantis-512", 2);
    let scratch = common::tree("switched_meanwhile_scratch");
    let mut controller = controller_over(&scratch, &[&small, &large]);

    controller.select_project(0);
    assert!(matches!(controller.canvas_feed(None), CanvasFeed::Clear));
    assert!(controller.take_render_started());
    controller.select_project(1);
    assert!(matches!(controller.canvas_feed(Some(0)), CanvasFeed::Clear));
    assert!(!controller.take_render_started(), "the one slot is busy");

    common::settle_render(&mut controller);
    assert!(matches!(controller.canvas_feed(Some(0)), CanvasFeed::Clear));
    assert!(controller.take_render_started());
    common::settle_render(&mut controller);
    match controller.canvas_feed(Some(0)) {
        CanvasFeed::Load { tab, composite, .. } => {
            assert_eq!(tab, 1);
            let dir = job::checkpoint_plane_dir(&scratch, &large, &head_of(&large));
            assert!(composite.starts_with(dir));
        }
        other => panic!("the active tab's own render must load, got {other:?}"),
    }
}

#[test]
fn a_refused_saved_row_is_not_rendered_again() {
    let ffp = sealed_project("refused_row", "mantis-64", 3);
    let scratch = common::tree("refused_row_scratch");
    let blocked = job::checkpoint_plane_dir(&scratch, &ffp, &head_of(&ffp));
    fs::create_dir_all(blocked.parent().unwrap()).unwrap();
    fs::write(&blocked, b"not a directory").unwrap();
    let mut controller = controller_over(&scratch, &[&ffp]);

    assert!(matches!(controller.canvas_feed(None), CanvasFeed::Clear));
    assert!(controller.take_render_started());
    common::settle_render(&mut controller);
    assert!(matches!(controller.canvas_feed(None), CanvasFeed::Clear));
    assert!(!controller.composite_message_lines().is_empty());
    assert!(matches!(controller.canvas_feed(None), CanvasFeed::Clear));
    assert!(!controller.take_render_started(), "a refusal is final");

    let row = controller
        .checkpoints_panel()
        .entries
        .iter()
        .position(|entry| entry.id.is_some())
        .expect("the project lists its checkpoint");
    controller.select_checkpoint_row(row);
    assert!(matches!(controller.canvas_feed(None), CanvasFeed::Clear));
    assert!(controller.take_render_started(), "re-selecting tries again");
    common::settle_render(&mut controller);
}

/// Both panes draw at the sealed composite's own extent once a tab holds
/// one, not the raw source frames': fuses a `mantis-64` tab (64x64
/// frames), whose alignment crop makes the composite smaller, and asserts
/// `frame_draw` and `plane_draw` return the identical source rect, bounded
/// by the composite's own dimensions.
#[test]
fn right_pane_uses_composite_extent() {
    let mut controller = AppController::new();
    controller.set_scratch_root_for_test(common::tree("right_pane_extent_scratch"));
    open_fixture_tab(&mut controller, "right_pane_extent", "mantis-64", 3);
    assert!(controller.start_fuse());
    common::wait_for_settle(&mut controller, Duration::from_secs(120))
        .expect("the fuse must complete");

    let composite_path = load_path(&mut controller, None);
    let composite_header =
        TiffHeader::open(&composite_path).expect("the sealed composite must have a real header");
    assert!(
        composite_header.width < 64 || composite_header.height < 64,
        "the alignment crop must make the composite smaller than the 64x64 frames, got {}x{}",
        composite_header.width,
        composite_header.height
    );

    controller.set_pane_geometry(
        PaneRect {
            x: 0.0,
            y: 0.0,
            width: 600.0,
            height: 600.0,
            scale_factor: 1.0,
        },
        PaneRect {
            x: 600.0,
            y: 0.0,
            width: 600.0,
            height: 600.0,
            scale_factor: 1.0,
        },
    );
    controller.fit();

    let frame = controller
        .frame_draw()
        .expect("a fused tab still has a frame pane to draw");
    let plane = controller
        .plane_draw()
        .expect("a fused tab has a sealed plane to draw");

    assert!(
        plane.src.2 <= composite_header.width && plane.src.3 <= composite_header.height,
        "the right pane's source rect {:?} must stay within the sealed composite's own extent \
         {}x{}",
        plane.src,
        composite_header.width,
        composite_header.height
    );
    assert_eq!(
        plane.src, frame.src,
        "both panes must draw the same source rect once the tab holds a composite"
    );
}

/// A frame whose compression neither the mmap reader nor the decoded reader
/// supports ([`open_frame_set`] opens LZW, Deflate and Adobe-Deflate; JPEG
/// is refused by both) shows the decoded reader's own refusal text, and
/// dropping into it still drops whatever was open before -- the
/// drop-before-open rule holds even on a failed open.
#[test]
fn unsupported_compression_frame_shows_reader_refusal() {
    let dir = common::tree("unsupported_compression_frame_refusal");
    let good = common::fixture_frame("mantis-64", 0);
    let jpeg_tagged = dir.join("jpeg-tagged.tif");
    write_compressed_copy(&good, &jpeg_tagged, 7);

    let mut frame = FrameSource::default();
    frame
        .set(&good, None, job::host_budget())
        .expect("the uncompressed fixture frame must open");
    assert!(frame.path().is_some());

    let err = frame
        .set(&jpeg_tagged, None, job::host_budget())
        .expect_err("an unsupported compression must be refused");
    assert!(
        err.to_string()
            .contains("Compression=7 is not supported by the decoded TIFF reader"),
        "the decoded reader's own refusal text must reach the surface, got: {err}"
    );
    assert!(
        frame.path().is_none(),
        "a failed open must still drop whatever was open before it"
    );
}

/// Copies `source` (a little-endian, classic-TIFF fixture frame) to `dest`,
/// patching its `Compression` tag (259) to `compression` in place.
fn write_compressed_copy(source: &Path, dest: &Path, compression: u16) {
    let mut bytes = fs::read(source).expect("read fixture frame");
    assert_eq!(
        &bytes[0..2],
        b"II",
        "fixture frame must be little-endian for this byte-level patch"
    );
    let ifd_offset = u32::from_le_bytes(bytes[4..8].try_into().unwrap()) as usize;
    let n_entries =
        u16::from_le_bytes(bytes[ifd_offset..ifd_offset + 2].try_into().unwrap()) as usize;
    let mut patched = false;
    for i in 0..n_entries {
        let entry_off = ifd_offset + 2 + i * 12;
        let tag = u16::from_le_bytes(bytes[entry_off..entry_off + 2].try_into().unwrap());
        if tag == 259 {
            bytes[entry_off + 8..entry_off + 10].copy_from_slice(&compression.to_le_bytes());
            patched = true;
            break;
        }
    }
    assert!(
        patched,
        "Compression tag (259) not found in {}",
        source.display()
    );
    fs::write(dest, bytes).expect("write compressed copy");
}

/// The drop-before-open rule with no GPU and no window: stepping over every
/// frame of a fixture set leaves exactly one handle open (the last one), and
/// a failed `set` leaves none open at all.
#[test]
fn frame_source_holds_one_frame() {
    let count = fs::read_dir(common::fixture_frame("mantis-64", 0).parent().unwrap())
        .expect("the fixture frames directory lists")
        .count();
    let mut frame = FrameSource::default();
    for i in 0..count {
        frame
            .set(
                &common::fixture_frame("mantis-64", i),
                None,
                job::host_budget(),
            )
            .expect("a fixture frame must open");
    }
    assert_eq!(
        frame.path().unwrap().file_name().unwrap().to_str().unwrap(),
        format!("{:02}.tif", count - 1),
        "only the last-opened frame's handle must remain"
    );
    assert!(frame.dimensions().is_some());
    assert_eq!(frame.stack_len(), Some(1), "a TIFF frame is one handle");
    assert_eq!(frame.resident_frames(), None, "a TIFF handle has no cache");

    let missing = PathBuf::from("/does/not/exist.tif");
    assert!(frame.set(&missing, None, job::host_budget()).is_err());
    assert!(
        frame.path().is_none(),
        "a failed set must leave no handle open at all"
    );
    assert!(frame.dimensions().is_none());
    assert_eq!(frame.stack_len(), None);

    jpeg_list_holds_one_stack_handle();
}

/// Bytes one 64 x 48 RGB frame keeps in the decoded cache.
const JPEG_FRAME_BYTES: u64 = 64 * 48 * 3 * 2;

/// A `width` x `height` RGB gradient JPEG whose pixels depend on `seed`, so
/// no two frames of a set read alike.
fn write_gradient_jpeg(dir: &Path, name: &str, seed: u32, (width, height): (u16, u16)) -> PathBuf {
    let data: Vec<u8> = (0..usize::from(width) * usize::from(height) * 3)
        .map(|i| {
            let pixel = (i / 3) as u32;
            let (x, y) = (pixel % u32::from(width), pixel / u32::from(width));
            ((x * 3 + y * 5 + (i % 3) as u32 * 40 + seed * 29) % 251) as u8
        })
        .collect();
    let mut bytes = Vec::new();
    jpeg_encoder::Encoder::new(&mut bytes, 90)
        .encode(&data, width, height, jpeg_encoder::ColorType::Rgb)
        .expect("frame encodes");
    let path = dir.join(name);
    fs::write(&path, bytes).expect("frame file");
    path
}

/// `count` gradient JPEGs of 64 x 48 under a fresh directory named `name`.
fn gradient_jpeg_set(name: &str, count: u32) -> Vec<PathBuf> {
    let dir = common::tree(name);
    (0..count)
        .map(|i| write_gradient_jpeg(&dir, &format!("{i:02}.jpg"), i, (64, 48)))
        .collect()
}

/// Stepping over a JPEG list keeps one stack handle, with as many frames as
/// the list, and its decoded frames stay within the cache's byte bound; a list
/// holding a JPEG of another size falls back to the single frame's handle.
fn jpeg_list_holds_one_stack_handle() {
    let list = gradient_jpeg_set("frame_source_holds_one_jpeg_stack", 7);
    // A decoded cache share of two frames and a little more.
    let bound = 2 * JPEG_FRAME_BYTES + JPEG_FRAME_BYTES / 2;
    let budget = focusforge_core::tile::HostBudget::explicit(bound * 4);
    let mut frame = FrameSource::default();
    frame.set_stack(&list);
    for path in &list {
        frame.set(path, None, budget).expect("a listed frame opens");
        let (width, height) = frame.dimensions().expect("a frame is open");
        let mut out = vec![0u16; width as usize * height as usize * 3];
        let whole = Rect::new(0, 0, width, height);
        frame
            .read_into(whole, NonZeroU32::new(1).unwrap(), &mut out)
            .expect("a listed frame reads");
        assert_eq!(frame.stack_len(), Some(list.len()), "one stack handle");
        let resident = frame.resident_frames().expect("a JPEG stack has a cache");
        assert!(
            resident.len() as u64 * JPEG_FRAME_BYTES <= bound,
            "{resident:?} exceed the cache's bound of {bound} bytes"
        );
    }

    let odd = write_gradient_jpeg(list[0].parent().unwrap(), "odd.jpg", 9, (32, 32));
    let mut mixed = list.clone();
    mixed[5] = odd;
    let mut frame = FrameSource::default();
    frame.set_stack(&mixed);
    frame.set(&mixed[3], None, budget).expect("a frame opens");
    assert_eq!(frame.stack_len(), Some(1), "a mixed list is one handle");
    assert_eq!(frame.resident_frames(), None, "and has no shared cache");
}

/// Reads the resident set size (bytes) from `/proc/self/statm`'s second
/// field (pages), Linux-only -- this is the reference-stack step-through's
/// own bound, exercised nowhere else.
#[cfg(target_os = "linux")]
fn resident_bytes() -> usize {
    let statm = fs::read_to_string("/proc/self/statm").expect("/proc/self/statm must read");
    let pages: usize = statm
        .split_whitespace()
        .nth(1)
        .expect("statm must have a resident field")
        .parse()
        .expect("resident field must be a number");
    pages * 4096
}

/// Steps `FrameSource` over all 61 frames of the reference stack, reading
/// one bounded rect from each into a reused buffer, asserting resident
/// memory stays flat rather than growing with the frame count -- the
/// evidence that exactly one mmap is ever open at a time.
#[test]
#[ignore = "reads the reference stack, minutes"]
fn frame_steps_keep_one_handle() {
    #[cfg(not(target_os = "linux"))]
    {
        eprintln!("resident-memory measurement needs /proc/self/statm; skipping");
    }
    #[cfg(target_os = "linux")]
    {
        let Some(stack_dir) = common::reference_stack_dir() else {
            return;
        };
        let paths: Vec<PathBuf> = focusforge_core::io::frame_paths(&stack_dir)
            .expect("frame_paths must enumerate the directory")
            .into_iter()
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.contains("IMG_"))
            })
            .collect();
        assert_eq!(
            paths.len(),
            61,
            "IMG_-filtered list must exclude Mantis_Stacked.tif"
        );

        let mut frame = FrameSource::default();
        let rect = focusforge_core::tile::Rect::new(0, 0, 512, 512);
        let mut buf = vec![0u16; 512 * 512 * 3];

        let mut baseline = 0usize;
        let mut peak = 0usize;
        for (i, path) in paths.iter().enumerate() {
            frame
                .set(path, None, job::host_budget())
                .expect("a reference-stack frame must open");
            frame
                .read_into(rect, std::num::NonZeroU32::MIN, &mut buf)
                .expect("the visible rect must read");
            let rss = resident_bytes();
            peak = peak.max(rss);
            if i == 0 {
                baseline = rss;
            }
        }
        let growth = peak.saturating_sub(baseline);
        eprintln!(
            "resident after frame 0: {baseline} bytes, peak across 61 frames: {peak} bytes, \
             growth {growth} bytes"
        );
        assert!(
            growth < 300 * 1024 * 1024,
            "resident memory must stay flat while stepping through every frame: grew \
             {growth} bytes ({} MB)",
            growth / (1024 * 1024)
        );
        assert_eq!(
            frame.path(),
            Some(paths.last().unwrap().as_path()),
            "only the last frame's handle must remain open"
        );
    }
}

/// The fit-zoom redraw cost on one full-size reference frame in a 566 x 377
/// pane: the decimated read's sample count, and the wall-clock of the step-1
/// and stepped reads at fit and of the 100 % read, plus the renderer's own
/// `redraw_frame` when a GPU is present.
#[test]
#[ignore = "reads the reference stack, minutes"]
fn fit_zoom_redraw_reads_a_pane_sized_image() {
    use std::num::NonZeroU32;
    use std::time::Instant;

    use focusforge_gui::viewport::{ImageSize, fit};

    let Some(stack_dir) = common::reference_stack_dir() else {
        return;
    };
    let first = focusforge_core::io::frame_paths(&stack_dir)
        .expect("frame_paths must enumerate the directory")
        .into_iter()
        .find(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.contains("IMG_"))
        })
        .expect("the reference stack holds source frames");
    let mut frame = FrameSource::default();
    frame
        .set(&first, None, job::host_budget())
        .expect("a reference frame must open");
    let (w, h) = frame.dimensions().unwrap();
    let spp = frame.samples_per_pixel().unwrap() as usize;
    let img = ImageSize {
        width: w,
        height: h,
    };
    let pane = PaneRect {
        x: 0.0,
        y: 0.0,
        width: 566.0,
        height: 377.0,
        scale_factor: 1.0,
    };

    let mut vp = fit(img, pane);
    let at_fit = vp.draw(img, pane).expect("fit draws");
    let rect_of = |d: &focusforge_gui::viewport::PaneDraw| {
        focusforge_core::tile::Rect::new(d.src.0, d.src.1, d.src.2, d.src.3)
    };
    let (ew, eh) = at_fit.extent();
    let stepped_samples = ew as usize * eh as usize * spp;
    let full_samples = at_fit.src.2 as usize * at_fit.src.3 as usize * spp;
    assert!(
        stepped_samples < 1_000_000,
        "fit reads {stepped_samples} samples"
    );

    let time_read = |rect, step: NonZeroU32, len: usize| {
        let mut buf = vec![0u16; len];
        let start = Instant::now();
        frame.read_into(rect, step, &mut buf).expect("read");
        start.elapsed()
    };
    // Warm the page cache once so both fit timings read from memory.
    time_read(rect_of(&at_fit), NonZeroU32::MIN, full_samples);
    let step1 = time_read(rect_of(&at_fit), NonZeroU32::MIN, full_samples);
    let stepped = time_read(rect_of(&at_fit), at_fit.step, stepped_samples);

    while vp.scale() < 1.0 - 1e-9 {
        vp.zoom_steps_in(1, (283.0, 188.5), img, pane, pane);
    }
    let at_100 = vp.draw(img, pane).unwrap();
    let len_100 = at_100.src.2 as usize * at_100.src.3 as usize * spp;
    let one_to_one = time_read(rect_of(&at_100), at_100.step, len_100);
    eprintln!(
        "{w}x{h} in 566x377: fit step {} reads {stepped_samples} samples ({ew}x{eh}) in \
         {stepped:?}; step 1 reads {full_samples} in {step1:?}; 100 % reads {len_100} in \
         {one_to_one:?}",
        at_fit.step
    );

    let Some(shared) = focusforge_gpu::device::shared_device_or_skip() else {
        return;
    };
    let mut renderer = focusforge_gui::gpu_canvas::CanvasRenderer::new();
    renderer.attach_device(shared.device().clone(), shared.queue().clone());
    renderer
        .set_frame(&first, None, job::host_budget())
        .expect("the renderer opens the frame");
    for (label, draw) in [("fit", at_fit), ("100 %", at_100)] {
        let start = Instant::now();
        let drawn = renderer.redraw_frame(&draw);
        eprintln!(
            "redraw_frame at {label}: {:?} (CPU side, submit included), drawn: {}",
            start.elapsed(),
            drawn.is_some()
        );
    }
}

/// One 60 Hz frame.
const FRAME_BUDGET: Duration = Duration::from_micros(16_700);
const PREVIEW_WARMUP_UPDATES: usize = 10;
const PREVIEW_TIMED_UPDATES: usize = 120;
const PREVIEW_SOURCE_STEPS: usize = 20;

/// What one brush preview update cost and did.
struct PreviewUpdate {
    /// The layer's size in texels, `None` when no layer came back.
    layer: Option<(u32, u32)>,
    /// The preview call and the image bind.
    call: Duration,
    /// `call` plus the wait for the submitted GPU work.
    total: Duration,
    submits: u64,
    buffers: u64,
    uploaded: u64,
}

/// A renderer holding both published panes and their backdrops, and the
/// window the preview image is bound into.
struct PreviewRig<'a> {
    renderer: focusforge_gui::gpu_canvas::CanvasRenderer,
    app: &'a AppWindow,
    device: slint::wgpu_30::wgpu::Device,
}

impl PreviewRig<'_> {
    /// One update as the UI thread runs it: the preview layer, then its bind
    /// into the composite pane, then (timed apart) the wait for the GPU.
    fn update(
        &mut self,
        spec: &focusforge_gui::brush::BrushPreviewSpec,
        draw: &focusforge_gui::viewport::PaneDraw,
    ) -> PreviewUpdate {
        use focusforge_core::timing::timing_snapshot;

        let before = timing_snapshot().expect("trace accounting is enabled");
        let start = Instant::now();
        let layer = self.renderer.brush_preview_layer(spec, draw);
        let size = layer.as_ref().map(|(image, _)| image.size());
        focusforge_gui::bridge::show_brush_preview(self.app, None, None, layer);
        let call = start.elapsed();
        self.device
            .poll(slint::wgpu_30::wgpu::PollType::wait_indefinitely())
            .expect("the device finishes the preview's work");
        let total = start.elapsed();
        let after = timing_snapshot().expect("trace accounting is enabled");
        PreviewUpdate {
            layer: size.map(|s| (s.width, s.height)),
            call,
            total,
            submits: after.cpu_submissions - before.cpu_submissions,
            buffers: after.buffer_creations - before.buffer_creations,
            uploaded: after.upload_bytes - before.upload_bytes,
        }
    }

    /// Reads and publishes `job`; `false` when there was no job to run.
    fn publish(&mut self, job: Option<focusforge_gui::canvas::PaneJob>) -> bool {
        let Some(job) = job else {
            return false;
        };
        let (width, height) = job.draw.extent();
        let mut samples =
            vec![0u16; width as usize * height as usize * job.reader.samples_per_pixel() as usize];
        let (x, y, w, h) = job.draw.src;
        let rect = focusforge_core::tile::Rect::new(x, y, w, h);
        job.reader
            .read_step_into(rect, job.draw.step, &mut samples)
            .expect("the source reads");
        self.renderer
            .publish_edited(&job, &mut samples.to_vec(), &[], &[], None)
            .expect("a fresh job publishes");
        true
    }
}

/// Median, 95th percentile and worst of `times`, in milliseconds.
fn preview_spread(times: &mut [Duration]) -> (f64, f64, f64) {
    times.sort();
    let ms = |d: Duration| d.as_secs_f64() * 1e3;
    let p95 = (times.len() * 95).div_ceil(100) - 1;
    (
        ms(times[times.len() / 2]),
        ms(times[p95]),
        ms(times[times.len() - 1]),
    )
}

/// The source frame and result image a preview case runs over.
struct PreviewImage {
    label: &'static str,
    plane: PathBuf,
    sources: [PathBuf; 2],
    /// Stands in for a checkpoint's render, which the renderer opens as a
    /// frame.
    checkpoint: Option<PathBuf>,
}

/// The brush preview update cost: one update (the preview layer, its bind,
/// the GPU wait) for the largest on-screen brush in each mode, and a source
/// change followed by the preview, per image, pane and zoom.
#[test]
#[ignore = "reads the 16 GB reference stack"]
fn brush_preview_update_cost() {
    use focusforge_core::project::BrushMode;
    use focusforge_core::retouch::preview::brush_preview_bounds;
    use focusforge_core::timing::enable_trace_accounting;
    use focusforge_gui::brush::preview_spec;
    use focusforge_gui::gpu_canvas::{CanvasRenderer, PreviewTier};
    use focusforge_gui::viewport::{ImageSize, backdrop_draw, fit};

    const LAVAPIPE_ICD: &str = "/usr/share/vulkan/icd.d/lvp_icd.json";
    let software = std::env::var_os("VK_DRIVER_FILES").is_some();
    if software && !Path::new(LAVAPIPE_ICD).exists() {
        println!("SKIP: lavapipe ICD missing");
        return;
    }
    enable_trace_accounting();
    let Some(shared) = focusforge_gpu::device::shared_device_or_skip() else {
        return;
    };
    let adapter = shared.info().name.clone();
    println!("{}", focusforge_gpu::device::adapter_report(shared.info()));
    let llvmpipe = adapter.to_lowercase().contains("llvmpipe");
    if software {
        assert!(llvmpipe, "the software run selects llvmpipe, got {adapter}");
    } else if llvmpipe {
        println!("SKIP: no hardware adapter");
        return;
    }
    if cfg!(debug_assertions) {
        println!("SKIP: timing bound needs --release");
    }

    // The composite pane of a maximised 1080p window.
    common::init_window_backend();
    let app = AppWindow::new().unwrap();
    app.window().set_size(slint::PhysicalSize::new(1920, 1080));
    app.global::<Shell>().set_project_loaded(true);
    app.global::<Shell>().set_mode("editor".into());
    slint::platform::update_timers_and_animations();
    let big = ElementQuery::from_root(&app)
        .match_id("FFCanvas::pane-right")
        .find_first()
        .expect("the composite pane exists")
        .size();
    let pane = |width: f32, height: f32| PaneRect {
        x: 0.0,
        y: 0.0,
        width,
        height,
        scale_factor: 1.0,
    };
    let panes = [
        ("566x377", pane(566.0, 377.0)),
        ("1080p", pane(big.width, big.height)),
    ];

    let mut images = vec![PreviewImage {
        label: "mantis-512",
        plane: golden_plane_files().0,
        sources: [
            common::fixture_frame("mantis-512", 0),
            common::fixture_frame("mantis-512", 1),
        ],
        checkpoint: Some(common::workspace_root().join("fixtures/mantis-512/reference.tif")),
    }];
    match common::reference_stack_dir() {
        Some(stack_dir) => {
            let mut frames = focusforge_core::io::frame_paths(&stack_dir)
                .expect("frame_paths must enumerate the directory")
                .into_iter()
                .filter(|p| {
                    p.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.contains("IMG_"))
                });
            let mut next = || {
                frames
                    .next()
                    .expect("the reference stack holds three frames")
            };
            images.push(PreviewImage {
                label: "reference-frame",
                plane: next(),
                sources: [next(), next()],
                checkpoint: None,
            });
        }
        None => println!("SKIP: FOCUSFORGE_REFERENCE_STACK is not set"),
    }

    let mut misses: Vec<String> = Vec::new();
    for image in &images {
        let header = TiffHeader::open(&image.plane).expect("the result image has a header");
        let size = ImageSize {
            width: header.width,
            height: header.height,
        };
        // The size ceiling: the shorter side.
        let radius = size.width.min(size.height) as f32 / 2.0;
        for (pane_label, pane) in panes {
            for full_disc in [false, true] {
                let zoom = if full_disc { "disc covers pane" } else { "fit" };
                let case = format!("{} {pane_label} {zoom}", image.label);
                let mut view = fit(size, pane);
                if full_disc {
                    let half_diagonal = f64::from(pane.width).hypot(f64::from(pane.height)) / 2.0;
                    let anchor = (pane.width / 2.0, pane.height / 2.0);
                    let mut zoomed = 0;
                    while f64::from(radius) * view.scale() < half_diagonal {
                        assert!(zoomed < 64, "{case}: no zoom step covers the pane");
                        view.zoom_steps_in(1, anchor, size, pane, pane);
                        zoomed += 1;
                    }
                }
                let draw = view.draw(size, pane).expect("the view draws");
                let backdrop = backdrop_draw(size, pane).expect("the pane has a backdrop");

                let mut renderer = CanvasRenderer::new();
                renderer.attach_device(shared.device().clone(), shared.queue().clone());
                renderer
                    .set_planes(&image.plane, None)
                    .expect("the result image opens");
                renderer
                    .set_frame(&image.sources[0], None, job::host_budget())
                    .expect("the source frame opens");
                let mut rig = PreviewRig {
                    renderer,
                    app: &app,
                    device: shared.device().clone(),
                };
                assert!(rig.renderer.redraw_planes(&draw, None, None).is_some());
                assert!(rig.renderer.redraw_frame(&draw).is_some());
                let job = rig.renderer.request_plane_backdrop(&backdrop, None, None);
                rig.publish(job);
                let job = rig.renderer.request_frame_backdrop(&backdrop);
                rig.publish(job);

                let (x, y, w, h) = draw.src;
                let centre = (
                    f64::from(x) + f64::from(w) / 2.0,
                    f64::from(y) + f64::from(h) / 2.0,
                );
                let step = f64::from(draw.step.get());
                let expected_tier = if full_disc {
                    PreviewTier::Backdrop
                } else {
                    PreviewTier::Exact
                };

                for mode in [
                    BrushMode::Normal,
                    BrushMode::Lighten,
                    BrushMode::Darken,
                    BrushMode::Detail,
                ] {
                    let label = format!("{case} {mode:?}");
                    // The centre alternates by one display step, so the memo
                    // never answers.
                    let spec = |i: usize| {
                        let dx = if i.is_multiple_of(2) { step } else { -step };
                        preview_spec((centre.0 + dx, centre.1), radius, 0.5, mode, 1.0)
                    };
                    let grids = rig
                        .renderer
                        .brush_preview_grids(&spec(0))
                        .unwrap_or_else(|| panic!("{label}: the panes answer the brush"));
                    assert_eq!(grids.tier, expected_tier, "{label}: the answering tier");
                    let (tier, grid_step) = (grids.tier, grids.result.step);
                    let bounds =
                        brush_preview_bounds((size.width, size.height), &spec(0), grid_step)
                            .expect("the brush has a footprint");

                    let (mut calls, mut totals) = (Vec::new(), Vec::new());
                    let (mut layer, mut submits, mut buffers, mut uploaded) = ((0, 0), 0, 0, 0);
                    for i in 0..PREVIEW_WARMUP_UPDATES + PREVIEW_TIMED_UPDATES {
                        let update = rig.update(&spec(i), &draw);
                        assert!(
                            update.layer.is_some(),
                            "{label}: update {i} returns a layer"
                        );
                        assert!(
                            update.submits >= 1,
                            "{label}: update {i} submits GPU work (the memo missed)"
                        );
                        if i >= PREVIEW_WARMUP_UPDATES {
                            calls.push(update.call);
                            totals.push(update.total);
                            layer = update.layer.expect("checked above");
                            submits = update.submits;
                            buffers = update.buffers;
                            uploaded = update.uploaded;
                        }
                    }
                    let call = preview_spread(&mut calls);
                    let total = preview_spread(&mut totals);
                    println!(
                        "{} | {adapter} | {case} | {mode:?} | scale {:.3} | tier {tier:?} step {} \
                         bounds {}x{} | layer {}x{} = {} texels | per update: {submits} submits, \
                         {buffers} buffers, {uploaded} bytes uploaded | call ms median {:.2} p95 \
                         {:.2} worst {:.2} | total ms median {:.2} p95 {:.2} worst {:.2}",
                        image.label,
                        view.scale(),
                        grid_step,
                        bounds.width,
                        bounds.height,
                        layer.0,
                        layer.1,
                        layer.0 * layer.1,
                        call.0,
                        call.1,
                        call.2,
                        total.0,
                        total.1,
                        total.2,
                    );
                    if total.1 > FRAME_BUDGET.as_secs_f64() * 1e3 {
                        misses.push(format!("{label}: p95 {:.2} ms", total.1));
                    }
                }

                // A source change in Detail mode: the app's order is the
                // change, the update after it, the exact frame publish, the
                // update, then the frame backdrop when it is the tier that
                // answers.
                let mut pairs = vec![("frame->frame", &image.sources[1])];
                if let Some(checkpoint) = &image.checkpoint {
                    pairs.push(("frame->checkpoint", checkpoint));
                }
                let detail = preview_spec(centre, radius, 0.5, BrushMode::Detail, 1.0);
                for (kind, other) in pairs {
                    let label = format!("{case} source change {kind}");
                    let (mut to_publish, mut calls, mut totals) =
                        (Vec::new(), Vec::new(), Vec::new());
                    let mut gaps = 0;
                    // The memo holds the detail brush's layer before the first change.
                    assert!(rig.update(&detail, &draw).layer.is_some(), "{label}: seed");
                    for i in 0..PREVIEW_SOURCE_STEPS {
                        let next = if i.is_multiple_of(2) {
                            other
                        } else {
                            &image.sources[0]
                        };
                        let start = Instant::now();
                        rig.renderer
                            .set_frame(next, None, job::host_budget())
                            .expect("the next source opens");
                        gaps += usize::from(rig.update(&detail, &draw).layer.is_none());
                        let job = rig.renderer.request_frame(&draw);
                        assert!(rig.publish(job), "{label}: the exact frame job runs");
                        if expected_tier == PreviewTier::Backdrop {
                            gaps += usize::from(rig.update(&detail, &draw).layer.is_none());
                            let job = rig.renderer.request_frame_backdrop(&backdrop);
                            assert!(rig.publish(job), "{label}: the backdrop job runs");
                        }
                        to_publish.push(start.elapsed());
                        let update = rig.update(&detail, &draw);
                        assert!(
                            update.layer.is_some(),
                            "{label}: step {i} shows the new source"
                        );
                        assert!(
                            update.submits >= 1,
                            "{label}: step {i} builds a fresh layer"
                        );
                        calls.push(update.call);
                        totals.push(update.total);
                    }
                    let published = preview_spread(&mut to_publish);
                    let call = preview_spread(&mut calls);
                    let total = preview_spread(&mut totals);
                    println!(
                        "{} | {adapter} | {label} | change to publish ms median {:.2} p95 {:.2} worst \
                         {:.2} | publish to preview call ms median {:.2} p95 {:.2} worst {:.2} | \
                         publish to preview total ms median {:.2} p95 {:.2} worst {:.2} | in-between \
                         updates with no layer: {gaps} of {}",
                        image.label,
                        published.0,
                        published.1,
                        published.2,
                        call.0,
                        call.1,
                        call.2,
                        total.0,
                        total.1,
                        total.2,
                        PREVIEW_SOURCE_STEPS
                            * (1 + usize::from(expected_tier == PreviewTier::Backdrop)),
                    );
                    assert_eq!(
                        gaps, 0,
                        "{label}: updates between the publishes keep the previous layer"
                    );
                    if total.1 > FRAME_BUDGET.as_secs_f64() * 1e3 {
                        misses.push(format!("{label}: publish to preview p95 {:.2} ms", total.1));
                    }
                }
            }
        }
    }
    if !cfg!(debug_assertions) {
        assert!(
            misses.is_empty(),
            "p95 over the {FRAME_BUDGET:?} frame: {misses:#?}"
        );
    }
}

const GEOMETRY_EPS: f32 = 0.5;

/// The label pill is 24 high at +10/+10 from the pane's top-left and hugs its
/// text (11 px padding at each end), capped at `pane-label-max-width` with
/// the text eliding; the undock control is 26 x 26 at +9/+9 from the pane's
/// top-right.
#[test]
fn pane_chrome_geometry() {
    common::init_window_backend();
    let app = AppWindow::new().unwrap();
    app.window().set_size(slint::PhysicalSize::new(1440, 900));
    // The label and undock control are hidden until a project is open --
    // see `pane_chrome_hidden_without_a_project` for the default (`false`) case.
    app.global::<Shell>().set_project_loaded(true);

    let chrome = |app: &AppWindow, pane: &str| {
        let pane_handle = ElementQuery::from_root(app)
            .match_id(format!("FFCanvas::{pane}"))
            .find_first()
            .unwrap_or_else(|| panic!("no element matched id \"FFCanvas::{pane}\""));
        let pane_pos = pane_handle.absolute_position();
        let pane_width = pane_handle.size().width;

        let label = ElementQuery::from_root(app)
            .match_id("FFPane::pane-label")
            .find_all()
            .into_iter()
            .find(|el| {
                let p = el.absolute_position();
                (p.x - (pane_pos.x + 10.0)).abs() < GEOMETRY_EPS
                    && (p.y - (pane_pos.y + 10.0)).abs() < GEOMETRY_EPS
            })
            .unwrap_or_else(|| panic!("{pane}: no pane-label found at +10/+10"));
        let undock = ElementQuery::from_root(app)
            .match_id("FFPane::pane-undock")
            .find_all()
            .into_iter()
            .find(|el| {
                let p = el.absolute_position();
                (p.x - (pane_pos.x + pane_width - 9.0 - 26.0)).abs() < GEOMETRY_EPS
                    && (p.y - (pane_pos.y + 9.0)).abs() < GEOMETRY_EPS
            })
            .unwrap_or_else(|| panic!("{pane}: no pane-undock found at +9/+9 from the right"));
        let text = label
            .query_descendants()
            .match_id("FFPaneLabel::label-text")
            .find_first()
            .expect("the label's text");
        let text_inset = text.absolute_position().x - label.absolute_position().x;
        (label.size(), undock.size(), (text_inset, text.size().width))
    };

    // A short label: 24 high, its text starting 11 px in with 11 px left over
    // on the other side, and a longer text makes a wider pill.
    let shell = app.global::<Shell>();
    let widths: Vec<(f32, f32)> = ["01.tif", "01-longer-name.tif"]
        .iter()
        .map(|text| {
            shell.set_frame_label((*text).into());
            shell.set_composite_label((*text).into());
            let (left, left_undock, left_text) = chrome(&app, "pane-left");
            let (right, right_undock, right_text) = chrome(&app, "pane-right");
            for (label, (inset, text_width)) in [(&left, left_text), (&right, right_text)] {
                assert_eq!(inset, 11.0, "{text}: left padding");
                assert_eq!(
                    label.width - inset - text_width,
                    11.0,
                    "{text}: right padding"
                );
            }
            for undock in [left_undock, right_undock] {
                assert!(
                    (undock.width - 26.0).abs() < GEOMETRY_EPS
                        && (undock.height - 26.0).abs() < GEOMETRY_EPS,
                    "undock size {undock:?}, expected 26x26"
                );
            }
            assert!(
                (left.height - 24.0).abs() < GEOMETRY_EPS
                    && (right.height - 24.0).abs() < GEOMETRY_EPS,
                "label heights {left:?} {right:?}, expected 24"
            );
            (left.width, right.width)
        })
        .collect();
    assert!(
        widths[0].0 < widths[1].0,
        "the pill hugs its text: {widths:?}"
    );
    assert_eq!(
        widths[0].0, widths[0].1,
        "both panes size the same text alike"
    );

    // A label past `pane-label-max-width` stops there; the text elides.
    let long: slint::SharedString = "a".repeat(80).into();
    shell.set_frame_label(long.clone());
    shell.set_composite_label(long);
    for pane in ["pane-left", "pane-right"] {
        let (label, ..) = chrome(&app, pane);
        assert_eq!(label.width, 300.0, "{pane}: a long label stops at 300 px");
    }
}

/// Before a project is open there is nothing for a pane label to name or
/// for an undock control to undock, so both are hidden rather than drawn
/// over an empty pane.
/// `project-loaded` defaults to `false`, matching every window that has not
/// yet run `bridge::repaint`.
#[test]
fn pane_chrome_hidden_without_a_project() {
    common::init_window_backend();
    let app = AppWindow::new().unwrap();
    app.window().set_size(slint::PhysicalSize::new(1440, 900));

    for id in ["FFPane::pane-label", "FFPane::pane-undock"] {
        assert!(
            ElementQuery::from_root(&app)
                .match_id(id)
                .find_all()
                .is_empty(),
            "{id}: must be hidden while no project is open"
        );
    }
}

#[test]
fn current_crop_bounds_each_main_pane() {
    common::init_window_backend();
    let app = AppWindow::new().unwrap();
    app.window().set_size(slint::PhysicalSize::new(1440, 900));
    app.global::<Shell>().set_frame_crop_x(21.0);
    app.global::<Shell>().set_frame_crop_y(34.0);
    app.global::<Shell>().set_frame_crop_w(300.0);
    app.global::<Shell>().set_frame_crop_h(200.0);
    app.global::<Shell>().set_crop_x(15.0);
    app.global::<Shell>().set_crop_y(27.0);
    app.global::<Shell>().set_crop_w(280.0);
    app.global::<Shell>().set_crop_h(180.0);

    let pane = |id: &str| {
        ElementQuery::from_root(&app)
            .match_id(format!("FFCanvas::{id}"))
            .find_first()
            .unwrap_or_else(|| panic!("missing {id}"))
    };
    let crops = ElementQuery::from_root(&app)
        .match_id("FFPane::image-crop")
        .find_all();
    let assert_crop = |pane_id: &str, local: (f32, f32), size: (f32, f32)| {
        let pane = pane(pane_id);
        let pane_pos = pane.absolute_position();
        let crop = crops
            .iter()
            .find(|crop| {
                let pos = crop.absolute_position();
                (pos.x - (pane_pos.x + local.0)).abs() < GEOMETRY_EPS
                    && (pos.y - (pane_pos.y + local.1)).abs() < GEOMETRY_EPS
            })
            .unwrap_or_else(|| panic!("{pane_id}: missing current crop"));
        let got = crop.size();
        assert!(
            (got.width - size.0).abs() < GEOMETRY_EPS && (got.height - size.1).abs() < GEOMETRY_EPS,
            "{pane_id}: crop {got:?}, expected {size:?}"
        );
    };
    assert_crop("pane-left", (21.0, 34.0), (300.0, 200.0));
    assert_crop("pane-right", (15.0, 27.0), (280.0, 180.0));
}

/// The not-yet-fused placeholder is on screen exactly while a project is
/// loaded and the active tab has no composite yet, 220 px wide and centred
/// on `pane-right`'s own rect without covering its label, at both the base
/// and the minimum window size -- and a mid-run set of bottom-bar
/// properties changes neither its visibility nor its rect, since it reads
/// no run state at all.
#[test]
fn pane_placeholder_shows_only_until_the_first_fuse() {
    common::init_window_backend();
    let app = AppWindow::new().unwrap();

    for (label, width, height) in [("base", 1440, 900), ("minimum", 1200, 760)] {
        app.window()
            .set_size(slint::PhysicalSize::new(width, height));
        app.global::<Shell>().set_project_loaded(true);
        app.global::<Shell>().set_composite_ready(false);

        let pane = ElementQuery::from_root(&app)
            .match_id("FFCanvas::pane-right")
            .find_first()
            .unwrap_or_else(|| panic!("{label}: no element matched id \"FFCanvas::pane-right\""));
        let pane_pos = pane.absolute_position();
        let pane_size = pane.size();

        let placeholder = ElementQuery::from_root(&app)
            .match_id("FFCanvas::pane-placeholder")
            .find_first()
            .unwrap_or_else(|| {
                panic!("{label}: placeholder must show while the active tab has no composite")
            });
        let p_pos = placeholder.absolute_position();
        let p_size = placeholder.size();
        assert!(
            (p_size.width - 220.0).abs() < GEOMETRY_EPS,
            "{label}: placeholder width {}, expected 220",
            p_size.width
        );
        assert!(
            (p_pos.x - (pane_pos.x + (pane_size.width - p_size.width) / 2.0)).abs() < GEOMETRY_EPS
                && (p_pos.y - (pane_pos.y + (pane_size.height - p_size.height) / 2.0)).abs()
                    < GEOMETRY_EPS,
            "{label}: placeholder must be centred on pane-right's rect, got {p_pos:?} over pane \
             {pane_pos:?} {pane_size:?}"
        );

        // The label at pane-right's own +10/+10 must still be found,
        // and the placeholder must not overlap it.
        let label_el = ElementQuery::from_root(&app)
            .match_id("FFPane::pane-label")
            .find_all()
            .into_iter()
            .find(|el| {
                let p = el.absolute_position();
                (p.x - (pane_pos.x + 10.0)).abs() < GEOMETRY_EPS
                    && (p.y - (pane_pos.y + 10.0)).abs() < GEOMETRY_EPS
            })
            .unwrap_or_else(|| panic!("{label}: no pane-label found at pane-right's +10/+10"));
        let l_pos = label_el.absolute_position();
        let l_size = label_el.size();
        let disjoint = p_pos.x >= l_pos.x + l_size.width
            || l_pos.x >= p_pos.x + p_size.width
            || p_pos.y >= l_pos.y + l_size.height
            || l_pos.y >= p_pos.y + p_size.height;
        assert!(
            disjoint,
            "{label}: placeholder {p_pos:?} {p_size:?} must not overlap the pane label \
             {l_pos:?} {l_size:?}"
        );

        // A mid-run bottom-bar state must not move or hide the placeholder
        // -- it reads no run property.
        app.global::<Shell>().set_stage_word("Aligning".into());
        app.global::<Shell>().set_step_text("42 of 61".into());
        app.global::<Shell>().set_bar_fraction(0.62);
        app.global::<Shell>().set_bar_tone("running".into());
        let placeholder_after = ElementQuery::from_root(&app)
            .match_id("FFCanvas::pane-placeholder")
            .find_first()
            .unwrap_or_else(|| panic!("{label}: placeholder must still show mid-run"));
        assert_eq!(
            placeholder_after.absolute_position(),
            p_pos,
            "{label}: a mid-run bottom-bar state must not move the placeholder"
        );
        assert_eq!(
            placeholder_after.size(),
            p_size,
            "{label}: a mid-run bottom-bar state must not resize the placeholder"
        );
        app.global::<Shell>().set_stage_word("".into());
        app.global::<Shell>().set_step_text("".into());
        app.global::<Shell>().set_bar_fraction(0.0);
        app.global::<Shell>().set_bar_tone("".into());

        app.global::<Shell>().set_composite_ready(true);
        assert!(
            ElementQuery::from_root(&app)
                .match_id("FFCanvas::pane-placeholder")
                .find_all()
                .is_empty(),
            "{label}: placeholder must be gone once the active tab has a composite"
        );

        app.global::<Shell>().set_project_loaded(false);
        assert!(
            ElementQuery::from_root(&app)
                .match_id("FFCanvas::pane-placeholder")
                .find_all()
                .is_empty(),
            "{label}: placeholder must stay hidden with no project loaded"
        );
    }
}

/// In Editor mode, hovering either pane shows both `FFBrushCursor`s at the
/// expected centre -- the one under the pointer at the raw hover point, the
/// other at the projected pane-local point -- neither shows over the gutter or
/// outside Editor mode, and each cursor's clip container matches its own
/// pane's rect exactly.
#[test]
fn both_brush_cursors_follow_either_pane() {
    common::init_window_backend();
    let app = AppWindow::new().unwrap();
    app.window().set_size(slint::PhysicalSize::new(1440, 900));
    app.global::<Shell>().set_project_loaded(true);
    app.global::<Shell>().set_mode("editor".into());
    app.global::<Shell>().set_cursor_extent(20.0);
    app.global::<Shell>().set_cursor_visible(true);

    let rect = |id: &str| {
        let handle = ElementQuery::from_root(&app)
            .match_id(format!("FFCanvas::{id}"))
            .find_first()
            .unwrap_or_else(|| panic!("no element matched id \"FFCanvas::{id}\""));
        (handle.absolute_position(), handle.size())
    };
    let (left_pos, left_size) = rect("pane-left");
    let (right_pos, _right_size) = rect("pane-right");
    app.global::<Shell>().set_cursor_frame_x(40.0);
    app.global::<Shell>()
        .set_cursor_frame_y(left_size.height / 2.0);
    app.global::<Shell>().set_cursor_composite_x(40.0);
    app.global::<Shell>()
        .set_cursor_composite_y(left_size.height / 2.0);

    // Each clip container matches its own pane's rect exactly.
    for (clip_id, pane_id) in [
        ("brush-cursor-left-clip", "pane-left"),
        ("brush-cursor-right-clip", "pane-right"),
    ] {
        let (clip_pos, clip_size) = rect(clip_id);
        let (pane_pos, pane_size) = rect(pane_id);
        assert!(
            (clip_pos.x - pane_pos.x).abs() < GEOMETRY_EPS
                && (clip_pos.y - pane_pos.y).abs() < GEOMETRY_EPS,
            "{clip_id}: position {clip_pos:?}, expected {pane_pos:?}"
        );
        assert!(
            (clip_size.width - pane_size.width).abs() < GEOMETRY_EPS
                && (clip_size.height - pane_size.height).abs() < GEOMETRY_EPS,
            "{clip_id}: size {clip_size:?}, expected {pane_size:?}"
        );
    }

    let find_cursor = |id: &str| {
        ElementQuery::from_root(&app)
            .match_id(format!("FFCanvas::{id}"))
            .find_first()
    };
    let center = |handle: &i_slint_backend_testing::ElementHandle| {
        let p = handle.absolute_position();
        let s = handle.size();
        (p.x + s.width / 2.0, p.y + s.height / 2.0)
    };
    let move_to = |point: slint::LogicalPosition| {
        app.window()
            .dispatch_event(slint::platform::WindowEvent::PointerMoved { position: point });
    };

    // Hovering the left pane: the home cursor sits at the raw pointer, the
    // mirrored one on the right pane at the same local point.
    let left_point =
        slint::LogicalPosition::new(left_pos.x + 40.0, left_pos.y + left_size.height / 2.0);
    move_to(left_point);
    assert!(app.get_canvas_pane_hovered());
    let home = find_cursor("brush-cursor-left").expect("shows while hovering its own pane");
    let mirrored = find_cursor("brush-cursor-right").expect("mirrors onto the other pane");
    let (hx, hy) = center(&home);
    assert!(
        (hx - left_point.x).abs() < GEOMETRY_EPS && (hy - left_point.y).abs() < GEOMETRY_EPS,
        "left cursor at the raw pointer, got ({hx}, {hy})"
    );
    let (mx, my) = center(&mirrored);
    assert!(
        (mx - (right_pos.x + 40.0)).abs() < GEOMETRY_EPS
            && (my - left_point.y).abs() < GEOMETRY_EPS,
        "right cursor at the projected point, got ({mx}, {my})"
    );

    // Hovering the right pane: the roles (and the sign of the shift) flip.
    let right_point =
        slint::LogicalPosition::new(right_pos.x + 40.0, left_pos.y + left_size.height / 2.0);
    move_to(right_point);
    assert!(app.get_canvas_pane_hovered());
    let home = find_cursor("brush-cursor-right").expect("shows while hovering its own pane");
    let mirrored = find_cursor("brush-cursor-left").expect("mirrors onto the other pane");
    let (hx, hy) = center(&home);
    assert!(
        (hx - right_point.x).abs() < GEOMETRY_EPS && (hy - right_point.y).abs() < GEOMETRY_EPS,
        "right cursor at the raw pointer, got ({hx}, {hy})"
    );
    let (mx, my) = center(&mirrored);
    assert!(
        (mx - (left_pos.x + 40.0)).abs() < GEOMETRY_EPS
            && (my - right_point.y).abs() < GEOMETRY_EPS,
        "left cursor at the projected point, got ({mx}, {my})"
    );

    // The bridge hides both cursors when the pointer leaves either pane.
    let gutter_point = slint::LogicalPosition::new(
        (left_pos.x + left_size.width + right_pos.x) / 2.0,
        left_pos.y + left_size.height / 2.0,
    );
    move_to(gutter_point);
    assert!(!app.get_canvas_pane_hovered());
    app.global::<Shell>().set_cursor_visible(false);
    assert!(
        find_cursor("brush-cursor-left").is_none() && find_cursor("brush-cursor-right").is_none(),
        "both cursors hidden over the gutter"
    );

    // Outside Editor mode, neither shows even while hovering a pane.
    app.global::<Shell>().set_mode("stacking".into());
    move_to(left_point);
    assert!(
        find_cursor("brush-cursor-left").is_none() && find_cursor("brush-cursor-right").is_none(),
        "both cursors hidden outside Editor mode"
    );
}

#[test]
fn pane_label_short_enough_passes_through_unchanged() {
    assert_eq!(truncate_pane_label("Composite"), "Composite");
}

#[test]
fn pane_label_too_long_keeps_its_tail() {
    let name = "20260829-IMG_9800.tif";
    let truncated = truncate_pane_label(name);
    assert!(
        truncated.chars().count() < name.chars().count(),
        "{truncated:?} must be shorter than the untruncated {name:?}"
    );
    assert!(
        truncated.ends_with("9800.tif"),
        "{truncated:?} must keep the distinguishing tail of {name:?}"
    );
    assert!(
        !truncated.contains("20260829-IMG_9"),
        "{truncated:?} must not still carry the shared, non-distinguishing prefix"
    );
    assert_eq!(
        truncated.matches('\u{2026}').count(),
        1,
        "{truncated:?} must mark the truncation with exactly one ellipsis"
    );
    assert!(
        truncated.starts_with('\u{2026}'),
        "{truncated:?} must lead with the ellipsis, since the head is what was dropped"
    );
}

#[test]
fn truncate_tail_keeps_names_within_the_budget() {
    for budget in [1, 5, 16] {
        for len in [budget - 1, budget] {
            let name = "x".repeat(len);
            assert_eq!(
                truncate_tail(&name, budget),
                name,
                "{len} chars, budget {budget}"
            );
        }
    }
}

#[test]
fn truncate_tail_keeps_the_last_chars_of_a_longer_name() {
    let name = "0123456789abcdefghijklmnopqrstuvwxyz";
    for budget in [1, 5, 16] {
        let cut = truncate_tail(name, budget);
        assert_eq!(cut.chars().count(), budget, "budget {budget}: {cut:?}");
        let kept = cut
            .strip_prefix('\u{2026}')
            .expect("leads with the ellipsis");
        assert!(name.ends_with(kept), "budget {budget}: {cut:?} vs {name:?}");
    }
    assert_eq!(truncate_tail(name, 1), "\u{2026}");
    assert_eq!(truncate_tail(name, 5), "\u{2026}wxyz");
}

#[test]
fn truncate_tail_cuts_multi_byte_names_on_char_boundaries() {
    // 2-, 3- and 4-byte chars: a byte-slicing cut panics or miscounts.
    let name = "\u{c4}\u{2026}\u{1f4f7}".repeat(3);
    assert_eq!(truncate_tail(&name, 4), "\u{2026}\u{c4}\u{2026}\u{1f4f7}");
    assert_eq!(truncate_tail(&name, 2), "\u{2026}\u{1f4f7}");
    assert_eq!(truncate_tail(&name, 9), name);
}

// ---------------------------------------------------------------------
// Display resource reuse and content-coverage skipping through
// `CanvasRenderer`, with a real GPU device.
// ---------------------------------------------------------------------

/// The one composite/Z-Map golden pair under `fixtures/mantis-512/golden`.
fn golden_plane_files() -> (PathBuf, PathBuf) {
    let dir = common::workspace_root().join("fixtures/mantis-512/golden");
    let mut composite = None;
    let mut zmap = None;
    for entry in fs::read_dir(&dir).expect("golden directory opens") {
        let path = entry.expect("golden directory entry reads").path();
        if path.extension().and_then(|e| e.to_str()) != Some("tif") {
            continue;
        }
        if focusforge_core::zmap::ZMapReader::open(&path).is_ok() {
            assert!(zmap.replace(path).is_none(), "one Z-Map golden is required");
        } else {
            assert!(
                composite.replace(path).is_none(),
                "one composite golden is required"
            );
        }
    }
    (
        composite.expect("composite golden exists"),
        zmap.expect("Z-Map golden exists"),
    )
}

/// Copies of the golden planes under `name`'s own tree: planes at other
/// paths, with the golden bytes.
fn copied_planes(name: &str) -> (PathBuf, PathBuf) {
    let (composite, zmap) = golden_plane_files();
    let dir = common::tree(name);
    let copy = |from: &Path| {
        let to = dir.join(from.file_name().expect("a plane file has a name"));
        fs::copy(from, &to).expect("the plane copies");
        to
    };
    (copy(&composite), copy(&zmap))
}

/// A warmup draw, then redraws covering every reuse/skip rule: an identical
/// draw, a `dst`-only shift, a pan, a zoom, a plane switch to Z-Map and
/// back, and a `set_planes`/`set_frame` on the unchanged draw -- asserting
/// each step's own counter deltas, exactly one plane's bytes wherever a
/// step reads. The golden draw's `src` has an odd width, decimated by a
/// `step` of 2.
#[test]
fn display_resources_are_reused_and_unchanged_content_is_not_reread() {
    use focusforge_core::timing::{enable_trace_accounting, timing_snapshot};
    use focusforge_gui::gpu_canvas::CanvasRenderer;
    use focusforge_gui::viewport::{ImageSize, PaneDraw};
    use std::num::NonZeroU32;

    // Timing accounting is process-global, so this runs alone in a child.
    const CHILD: &str = "FOCUSFORGE_GUI_CANVAS_DISPLAY_REUSE_ACCOUNTING_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let status = std::process::Command::new(
            std::env::current_exe().expect("the test binary has a path"),
        )
        .args([
            "--exact",
            "canvas::display_resources_are_reused_and_unchanged_content_is_not_reread",
            "--test-threads=1",
        ])
        .env(CHILD, "1")
        .status()
        .expect("the isolated accounting test starts");
        assert!(
            status.success(),
            "the isolated accounting test passes: {status}"
        );
        return;
    }

    enable_trace_accounting();
    let Some(shared) = focusforge_gpu::device::shared_device_or_skip() else {
        return;
    };

    let (composite_path, zmap_path) = golden_plane_files();
    let frame_path = common::fixture_frame("mantis-64", 0);

    let mut renderer = CanvasRenderer::new();
    renderer.attach_device(shared.device().clone(), shared.queue().clone());
    renderer
        .set_planes(&composite_path, Some(&zmap_path))
        .expect("golden planes open");
    renderer
        .set_frame(&frame_path, None, job::host_budget())
        .expect("fixture frame opens");

    let golden = PaneDraw {
        src: (3, 5, 37, 23),
        dst: (0.0, 0.0, 37.0, 23.0),
        crop: (0.0, 0.0, 37.0, 23.0),
        pixelated: false,
        step: NonZeroU32::new(2).unwrap(),
    };
    assert!(
        golden.src.2 % 2 == 1,
        "the golden draw must carry an odd width"
    );

    let samples_per_pixel = |path: &Path| {
        let stack = focusforge_core::io::TiffStack::open_files(&[path.to_path_buf()])
            .expect("fixture TIFF opens");
        u64::from(stack.header(0).samples_per_pixel)
    };
    let image_size = |path: &Path| {
        let stack = focusforge_core::io::TiffStack::open_files(&[path.to_path_buf()])
            .expect("fixture TIFF opens");
        let header = stack.header(0);
        ImageSize {
            width: header.width,
            height: header.height,
        }
    };
    let composite_spp = samples_per_pixel(&composite_path);
    let frame_spp = samples_per_pixel(&frame_path);
    let plane_image = image_size(&composite_path);
    let frame_image = image_size(&frame_path);

    let counters = || {
        let s = timing_snapshot().expect("trace accounting is enabled");
        (
            s.pipeline_creations,
            s.allocation_operations,
            s.sample_bytes,
            s.converted_bytes,
            s.upload_bytes,
        )
    };
    type Counters = (u64, u64, u64, u64, u64);
    let assert_steady = |before: Counters, after: Counters, label: &str| {
        assert_eq!(
            after.0 - before.0,
            0,
            "{label}: pipeline_creations must not grow"
        );
        assert_eq!(
            after.1 - before.1,
            0,
            "{label}: allocation_operations must not grow"
        );
        assert_eq!(after.2 - before.2, 0, "{label}: sample_bytes must not grow");
    };
    let assert_nothing_read = |before: Counters, after: Counters, label: &str| {
        assert_eq!(
            after.3 - before.3,
            0,
            "{label}: converted_bytes must not grow"
        );
        assert_eq!(after.4 - before.4, 0, "{label}: upload_bytes must not grow");
    };
    // Exactly one plane's `draw.extent()` read as `u16` samples and uploaded
    // packed two per `u32` word, the odd tail padded to a whole word.
    let assert_one_plane =
        |before: Counters, after: Counters, draw: &PaneDraw, spp: u64, label: &str| {
            let (width, height) = draw.extent();
            let samples = u64::from(width) * u64::from(height) * spp;
            assert_eq!(
                after.0 - before.0,
                0,
                "{label}: pipeline_creations must not grow"
            );
            assert_eq!(
                after.3 - before.3,
                samples * 2,
                "{label}: converted_bytes must be exactly one plane's samples"
            );
            assert_eq!(
                after.4 - before.4,
                samples.div_ceil(2) * 4,
                "{label}: upload_bytes must be exactly one plane's packed words"
            );
        };

    // Warmup: builds the retained pipeline/buffers/scratch and both panes'
    // own coverage.
    assert!(renderer.redraw_planes(&golden, None, None).is_some());
    assert!(renderer.redraw_frame(&golden).is_some());

    // 1. An identical draw: no read, no upload, no allocation.
    let before = counters();
    assert!(renderer.redraw_planes(&golden, None, None).is_some());
    assert!(renderer.redraw_frame(&golden).is_some());
    let after = counters();
    assert_steady(before, after, "identical draw");
    assert_nothing_read(before, after, "identical draw");

    // 2. A dst-only shift: same src/step, different placement -- still no
    // read/upload, whatever dst/pixelated now are.
    let shifted = PaneDraw {
        dst: (10.0, 4.0, 37.0, 23.0),
        pixelated: true,
        ..golden
    };
    let before = counters();
    assert!(renderer.redraw_planes(&shifted, None, None).is_some());
    assert!(renderer.redraw_frame(&shifted).is_some());
    let after = counters();
    assert_steady(before, after, "dst-only shift");
    assert_nothing_read(before, after, "dst-only shift");

    // 3. A small pan remains inside the retained guard, so it changes
    // placement without reading or uploading either pane.
    let panned = PaneDraw {
        src: (4, 6, 37, 23),
        dst: golden.dst,
        ..golden
    };
    let before = counters();
    assert!(renderer.redraw_planes(&panned, None, None).is_some());
    let after = counters();
    assert_steady(before, after, "guarded plane pan");
    assert_nothing_read(before, after, "guarded plane pan");

    let before = counters();
    assert!(renderer.redraw_frame(&panned).is_some());
    let after = counters();
    assert_steady(before, after, "guarded frame pan");
    assert_nothing_read(before, after, "guarded frame pan");

    // 4. A zoom to a different step: reads and uploads again.
    let zoomed = PaneDraw {
        step: NonZeroU32::new(1).unwrap(),
        ..panned
    };
    let before = counters();
    assert!(renderer.redraw_planes(&zoomed, None, None).is_some());
    let after = counters();
    assert_one_plane(
        before,
        after,
        &zoomed
            .guarded(plane_image, u32::MAX)
            .expect("an unbounded test texture fits"),
        composite_spp,
        "zoom",
    );

    // 5. `set_planes` with other planes on the unchanged draw invalidates the
    // composite pane's coverage; the next draw re-reads exactly it.
    let (other_composite, other_zmap) = copied_planes("display_resources_other_planes");
    renderer
        .set_planes(&other_composite, Some(&other_zmap))
        .expect("other planes open");
    let before = counters();
    renderer
        .redraw_planes(&zoomed, None, None)
        .expect("composite plane draws again");
    let after = counters();
    assert_one_plane(
        before,
        after,
        &zoomed
            .guarded(plane_image, u32::MAX)
            .expect("an unbounded test texture fits"),
        composite_spp,
        "post set_planes",
    );

    // 6. `set_frame` on the frame's unchanged draw invalidates its coverage;
    // the next frame draw re-reads exactly the frame.
    renderer
        .set_frame(&frame_path, None, job::host_budget())
        .expect("fixture frame re-opens");
    let before = counters();
    assert!(renderer.redraw_frame(&panned).is_some());
    let after = counters();
    assert_one_plane(
        before,
        after,
        &panned
            .guarded(frame_image, u32::MAX)
            .expect("an unbounded test texture fits"),
        frame_spp,
        "post set_frame",
    );
}

#[test]
fn pane_label_at_the_budget_passes_through_unchanged() {
    let at_budget = "829-IMG_9800.tif";
    assert_eq!(
        at_budget.chars().count(),
        16,
        "fixture must sit at the budget"
    );
    assert_eq!(truncate_pane_label(at_budget), at_budget);

    let one_over = "0829-IMG_9800.tif";
    assert_eq!(truncate_pane_label(one_over), "\u{2026}29-IMG_9800.tif");
}

// ---------------------------------------------------------------------
// The off-thread preparer: one active read, one newest pending request,
// one completed slot; and the freshness floor that refuses stale results.
// ---------------------------------------------------------------------

mod preparing {
    use std::num::NonZeroU32;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc::{Receiver, Sender, channel};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use focusforge_core::tile::Rect;
    use focusforge_gui::canvas::{Pane, PaneJob, PaneReadError, PaneReader, Prepared, Preparer};
    use focusforge_gui::viewport::PaneDraw;

    pub const WAIT: Duration = Duration::from_secs(10);

    /// One read the fake served: when it began and, once released, ended.
    pub struct Served {
        pub rect: Rect,
        pub started: Instant,
        pub ended: Option<Instant>,
    }

    /// A reader that logs every read and blocks each one until the test
    /// sends a token.
    pub struct FakeReader {
        spp: u32,
        pub log: Mutex<Vec<Served>>,
        gate: Mutex<Receiver<()>>,
    }

    impl FakeReader {
        pub fn new(spp: u32) -> (Arc<Self>, Sender<()>) {
            let (release, gate) = channel();
            let reader = Arc::new(Self {
                spp,
                log: Mutex::new(Vec::new()),
                gate: Mutex::new(gate),
            });
            (reader, release)
        }

        pub fn reads(&self) -> usize {
            self.log.lock().unwrap().len()
        }

        pub fn finished(&self) -> usize {
            self.log
                .lock()
                .unwrap()
                .iter()
                .filter(|served| served.ended.is_some())
                .count()
        }
    }

    impl PaneReader for FakeReader {
        fn samples_per_pixel(&self) -> u32 {
            self.spp
        }

        fn read_step_into(
            &self,
            rect: Rect,
            _step: NonZeroU32,
            out: &mut [u16],
        ) -> Result<(), PaneReadError> {
            self.log.lock().unwrap().push(Served {
                rect,
                started: Instant::now(),
                ended: None,
            });
            self.gate
                .lock()
                .unwrap()
                .recv()
                .expect("the test keeps the release sender alive");
            out.fill(rect.width as u16);
            self.log.lock().unwrap().last_mut().unwrap().ended = Some(Instant::now());
            Ok(())
        }
    }

    /// A one-job request whose source width is `width` and whose stamp is
    /// `stamp`, so a completion says which submit it came from.
    pub fn job(reader: &Arc<FakeReader>, width: u32, stamp: u64) -> PaneJob {
        job_in(Pane::Frame, reader, width, stamp)
    }

    /// [`job`] for `pane`.
    pub fn job_in(pane: Pane, reader: &Arc<FakeReader>, width: u32, stamp: u64) -> PaneJob {
        PaneJob {
            pane,
            draw: PaneDraw {
                src: (0, 0, width, 8),
                dst: (0.0, 0.0, width as f32, 8.0),
                crop: (0.0, 0.0, width as f32, 8.0),
                pixelated: false,
                step: NonZeroU32::MIN,
            },
            stamp,
            reader: reader.clone(),
            indices: None,
            state: Default::default(),
            backdrop: false,
            patch: None,
        }
    }

    pub fn wait_for(what: &str, mut ready: impl FnMut() -> bool) {
        let deadline = Instant::now() + WAIT;
        while !ready() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// Polls `take` until a completion carrying `stamp` shows up; older
    /// completions taken on the way go back to the pool.
    pub fn take_stamp(preparer: &Preparer, stamp: u64) -> Vec<Prepared> {
        let mut found = None;
        wait_for("a completion", || {
            let Some(done) = preparer.take() else {
                return false;
            };
            if done.iter().any(|p| p.job.stamp == stamp) {
                found = Some(done);
                true
            } else {
                preparer.recycle(done);
                false
            }
        });
        found.unwrap()
    }

    pub fn counter() -> (Arc<AtomicUsize>, impl Fn() + Send + Sync + 'static) {
        let count = Arc::new(AtomicUsize::new(0));
        let wake = {
            let count = count.clone();
            move || {
                count.fetch_add(1, Ordering::SeqCst);
            }
        };
        (count, wake)
    }
}

// ---------------------------------------------------------------------
// The edited view: resident rendered tiles over the sealed planes.
// ---------------------------------------------------------------------

use std::num::NonZeroU32;

use focusforge_core::io::{Rect, TiffSpec, TiffStack, TiffWriter};
use focusforge_gui::canvas::{ResidentTiles, overlay_edited};

const MAP: u32 = 64;
const WHOLE_MAP: Rect = Rect::new(0, 0, MAP, MAP);
const FRAMES: usize = 3;

fn mantis64_stack() -> TiffStack {
    let paths: Vec<PathBuf> = (0..FRAMES)
        .map(|i| common::fixture_frame("mantis-64", i))
        .collect();
    TiffStack::open_files(&paths).expect("the mantis-64 frames open")
}

/// Every frame's whole plane, for per-pixel reference lookups.
fn frame_planes(stack: &TiffStack) -> Vec<Vec<u16>> {
    (0..FRAMES)
        .map(|frame| {
            let mut plane = vec![0u16; (MAP * MAP * 3) as usize];
            stack.read_tile_into(frame, WHOLE_MAP, &mut plane).unwrap();
            plane
        })
        .collect()
}

/// `region`'s rows of the whole-map `plane`, three samples a pixel.
fn region_samples(plane: &[u16], region: Rect) -> Vec<u16> {
    let mut out = Vec::new();
    for y in region.y..region.y + region.height {
        let start = ((y * MAP + region.x) * 3) as usize;
        out.extend_from_slice(&plane[start..start + region.width as usize * 3]);
    }
    out
}

fn contains(r: Rect, x: u32, y: u32) -> bool {
    x >= r.x && x < r.x + r.width && y >= r.y && y < r.y + r.height
}

#[test]
fn resident_tiles_allocate_only_the_tiles_a_region_meets() {
    let stack = mantis64_stack();
    let planes = frame_planes(&stack);
    // A 13 px grid: the region below spans tiles (0..=1, 1..=2).
    let mut tiles = ResidentTiles::new(13, MAP, MAP, 3);
    let region = Rect::new(10, 20, 10, 10);
    let generation = tiles.generation();
    tiles.install(region, &region_samples(&planes[1], region));
    assert_eq!(tiles.generation(), generation + 1, "one bump per call");
    assert_eq!(tiles.take_rendered_regions(), vec![region]);
    assert!(tiles.take_rendered_regions().is_empty(), "the log drains");

    // The overlay shows each texel's resident pixel wherever one was
    // installed: the region's, and the sealed sentinel everywhere else,
    // including the rest of the four tiles the region met.
    const SENTINEL: u16 = 7777;
    let mut samples = vec![SENTINEL; (MAP * MAP * 3) as usize];
    overlay_edited(&mut samples, WHOLE_MAP, NonZeroU32::MIN, 3, &tiles, None);
    for y in 0..MAP {
        for x in 0..MAP {
            let i = ((y * MAP + x) * 3) as usize;
            let expected: &[u16] = if contains(region, x, y) {
                &planes[1][i..i + 3]
            } else {
                &[SENTINEL; 3]
            };
            assert_eq!(&samples[i..i + 3], expected, "({x}, {y})");
        }
    }
}

/// `region`'s samples, three a pixel, each distinct from its neighbours and
/// from another `seed`'s.
fn ramp(region: Rect, seed: u16) -> Vec<u16> {
    (0..region.width * region.height * 3)
        .map(|i| (i as u16).wrapping_mul(7).wrapping_add(seed))
        .collect()
}

/// The cache's filled texels over the whole map as `f32`, `-1.0` where none is.
fn filled_view(tiles: &ResidentTiles) -> Vec<u32> {
    let mut out = vec![-1f32; (MAP * MAP * 3) as usize];
    tiles.overlay_into(WHOLE_MAP, &mut out);
    out.iter().map(|s| s.to_bits()).collect()
}

#[test]
fn resident_tiles_share_storage_on_clone_subset_and_capture() {
    // A 13 px grid over a 64 px map: the last tile column and row are 12 px.
    let mut tiles = ResidentTiles::new(13, MAP, MAP, 3);
    tiles.install(WHOLE_MAP, &ramp(WHOLE_MAP, 1));

    let copy = tiles.clone();
    assert!(copy.shares_tiles_with(&tiles) && tiles.shares_tiles_with(&copy));

    // Tiles (3..=4, 3..=4): the right and bottom ones are partial.
    let edge = Rect::new(50, 50, 14, 14);
    let part = tiles.subset(&[edge]);
    assert!(
        part.shares_tiles_with(&tiles),
        "subset tiles are the source's"
    );
    assert!(
        !tiles.shares_tiles_with(&part),
        "the subset holds only the tiles the region meets"
    );
    assert_eq!(filled_view(&part), {
        let mut expected = vec![(-1f32).to_bits(); (MAP * MAP * 3) as usize];
        let all = filled_view(&tiles);
        for tile in tiles.tile_rects(&[edge]) {
            for y in tile.y..tile.y + tile.height {
                let at = ((y * MAP + tile.x) * 3) as usize;
                let len = (tile.width * 3) as usize;
                expected[at..at + len].copy_from_slice(&all[at..at + len]);
            }
        }
        expected
    });

    let mut snapshot = ResidentTiles::new(13, MAP, MAP, 3);
    snapshot.capture(&tiles, edge);
    assert!(
        snapshot.shares_tiles_with(&tiles),
        "captured tiles are the source's"
    );

    // Keys the source lacks come back as tiles with no filled texel.
    let mut sparse = ResidentTiles::new(13, MAP, MAP, 3);
    let corner = Rect::new(0, 0, 8, 8);
    sparse.install(corner, &ramp(corner, 2));
    let mut held = ResidentTiles::new(13, MAP, MAP, 3);
    held.capture(&sparse, corner);
    assert!(held.shares_tiles_with(&sparse));
    let mut lacking = ResidentTiles::new(13, MAP, MAP, 3);
    lacking.capture(&sparse, WHOLE_MAP);
    assert_eq!(
        filled_view(&lacking),
        filled_view(&sparse),
        "only the source's own texels are filled"
    );
    assert!(!lacking.shares_tiles_with(&sparse));
}

#[test]
fn restore_swaps_back_samples_and_filled_masks() {
    // A 13 px grid over a 64 px map: the last tile column and row are 12 px.
    let mut live = ResidentTiles::new(13, MAP, MAP, 3);
    let part = Rect::new(5, 5, 30, 30);
    live.install(part, &ramp(part, 1));
    // Tiles (0..=4, 0..=4): some covered fully, some partly across a tile
    // edge, and keys (3..=4) the live cache lacks.
    let region = Rect::new(10, 10, 50, 50);
    let mut image = ResidentTiles::new(13, MAP, MAP, 3);
    image.capture(&live, region);
    let before = filled_view(&live);
    live.install(WHOLE_MAP, &ramp(WHOLE_MAP, 2));
    let after = filled_view(&live);
    live.take_rendered_regions();
    let generation = live.generation();

    let replaced = live.restore(&image, region);
    assert_eq!(live.generation(), generation + 1, "one bump per restore");
    assert_eq!(live.take_rendered_regions(), vec![region]);
    assert!(
        image.shares_tiles_with(&live),
        "the restored tiles are the image's own"
    );
    let held = live.tile_rects(&[region]);
    let expected: Vec<u32> = (0..(MAP * MAP * 3) as usize)
        .map(|i| {
            let (x, y) = ((i / 3) as u32 % MAP, (i / 3) as u32 / MAP);
            let from = if held.iter().any(|&t| contains(t, x, y)) {
                &before
            } else {
                &after
            };
            from[i]
        })
        .collect();
    assert_eq!(
        filled_view(&live),
        expected,
        "the image's tiles hold their samples and masks as captured"
    );

    live.restore(&replaced, region);
    assert_eq!(
        filled_view(&live),
        after,
        "the replaced tiles restore the state before"
    );

    // Every held tile counts at full size, shared or not: 25 tiles of
    // 13 x 13 texels, three f32 samples and one mask byte each.
    assert_eq!(image.retained_bytes(), 25 * (13 * 13 * 3 * 4 + 13 * 13));
}

#[test]
fn install_into_a_shared_tile_copies_it_first() {
    let mut base = ResidentTiles::new(13, MAP, MAP, 3);
    // Partly filling tiles (0..=3, 0..=3) leaves a mask a wider install changes.
    let wide = Rect::new(5, 5, 40, 40);
    base.install(wide, &ramp(wide, 1));
    let before = filled_view(&base);

    let cases = [
        ("a whole tile", Rect::new(13, 13, 13, 13)),
        ("part of a tile", Rect::new(15, 15, 4, 4)),
        ("across a tile edge", Rect::new(10, 10, 6, 6)),
    ];
    for (name, region) in cases {
        let mut editor = base.clone();
        let samples = ramp(region, 9);
        editor.install(region, &samples);

        assert_eq!(
            filled_view(&base),
            before,
            "{name}: the other holder is intact"
        );
        let mut shown = vec![-1f32; (region.width * region.height * 3) as usize];
        editor.overlay_into(region, &mut shown);
        let expected: Vec<f32> = samples.iter().map(|&s| f32::from(s)).collect();
        assert_eq!(
            shown, expected,
            "{name}: the installing holder has the samples"
        );

        let met = editor.tile_rects(&[region]);
        for tile in editor.tile_rects(&[WHOLE_MAP]) {
            let still_shared = editor.subset(&[tile]).shares_tiles_with(&base);
            assert_eq!(still_shared, !met.contains(&tile), "{name}: tile {tile:?}");
        }
    }
}

#[test]
fn a_pending_region_never_shows_unfilled_tile_samples() {
    let stack = mantis64_stack();
    let planes = frame_planes(&stack);
    // A 13 px grid: `first` spans tiles (0..=1, 1..=2); `pending` reaches
    // untouched texels of tiles (1, 1) and (1, 2) and the fresh tiles (2, 1)
    // and (2, 2).
    let mut tiles = ResidentTiles::new(13, MAP, MAP, 3);
    let first = Rect::new(10, 20, 10, 10);
    let pending = Rect::new(18, 24, 14, 10);
    tiles.install(first, &region_samples(&planes[1], first));

    const SENTINEL: u16 = 7777;
    let shown = |step: u32, tiles: &ResidentTiles| {
        let step = NonZeroU32::new(step).unwrap();
        let out_w = MAP.div_ceil(step.get());
        let texels = (out_w * out_w) as usize;
        let mut samples = vec![SENTINEL; texels * 3];
        overlay_edited(&mut samples, WHOLE_MAP, step, 3, tiles, None);
        (step.get(), out_w, samples)
    };
    let check = |step: u32, tiles: &ResidentTiles, expected: &dyn Fn(u32, u32) -> Vec<u16>| {
        let (step, out_w, samples) = shown(step, tiles);
        for ty in 0..out_w {
            for tx in 0..out_w {
                let (x, y) = (tx * step, ty * step);
                let t = ((ty * out_w + tx) * 3) as usize;
                assert_eq!(
                    &samples[t..t + 3],
                    &expected(x, y)[..],
                    "step {step} ({x}, {y})"
                );
            }
        }
    };
    let plane_pixel = |frame: usize, x: u32, y: u32| {
        let i = ((y * MAP + x) * 3) as usize;
        planes[frame][i..i + 3].to_vec()
    };

    let before = |x: u32, y: u32| {
        if contains(first, x, y) {
            plane_pixel(1, x, y)
        } else {
            vec![SENTINEL; 3]
        }
    };
    for step in [1, 2] {
        check(step, &tiles, &before);
    }

    tiles.install(pending, &region_samples(&planes[2], pending));
    let after = |x: u32, y: u32| {
        if contains(pending, x, y) {
            plane_pixel(2, x, y)
        } else {
            before(x, y)
        }
    };
    for step in [1, 2] {
        check(step, &tiles, &after);
    }
}

#[test]
fn preparer_keeps_one_active_and_the_newest_pending_request() {
    use preparing::*;
    let (reader, release) = FakeReader::new(1);
    let preparer = focusforge_gui::canvas::Preparer::new(|| {});

    preparer.submit(vec![job(&reader, 1, 1)]);
    wait_for("the first read to start", || reader.reads() == 1);

    let started = std::time::Instant::now();
    for width in 2..=100 {
        preparer.submit(vec![job(&reader, width, u64::from(width))]);
    }
    assert!(
        started.elapsed() < std::time::Duration::from_secs(1),
        "submitting while a read is blocked returns at once"
    );

    release.send(()).unwrap();
    release.send(()).unwrap();
    let done = take_stamp(&preparer, 100);

    assert_eq!(reader.reads(), 2, "one active read plus the newest pending");
    assert_eq!(done.len(), 1);
    assert_eq!(
        done[0].job.draw.src.2, 100,
        "the second read is the last submit"
    );
    assert_eq!(reader.log.lock().unwrap()[1].rect.width, 100);
}

#[test]
fn preparer_serves_every_patch_in_order_before_the_newest_exact_request() {
    use focusforge_gui::canvas::{Pane, Patch};
    use preparing::*;
    let (reader, release) = FakeReader::new(1);
    let preparer = focusforge_gui::canvas::Preparer::new(|| {});

    preparer.submit(vec![job(&reader, 1, 1)]);
    wait_for("the first read to start", || reader.reads() == 1);

    let patch = |width: u32, stamp: u64| {
        let mut patch = job_in(Pane::Composite, &reader, width, stamp);
        patch.patch = Some(Patch {
            rects: vec![Rect::new(0, 0, width, 2)],
            base: (
                patch.draw.src,
                std::num::NonZeroU32::MIN,
                Default::default(),
            ),
        });
        patch
    };
    preparer.submit_patch(patch(4, 10));
    preparer.submit(vec![job(&reader, 6, 20)]);
    preparer.submit_patch(patch(5, 11));
    preparer.submit(vec![job(&reader, 7, 21)]);
    assert!(!preparer.patches_idle(), "two patch reads are queued");
    for _ in 0..4 {
        release.send(()).unwrap();
    }

    let mut done = Vec::new();
    wait_for("the newest exact read", || {
        done.extend(
            preparer
                .take()
                .into_iter()
                .flatten()
                .map(|prepared| prepared.job.stamp)
                .filter(|&stamp| stamp != 1),
        );
        done.contains(&21)
    });
    assert_eq!(
        done,
        [10, 11, 21],
        "both patches land, in submit order, ahead of the newest exact request"
    );
    let widths: Vec<u32> = reader
        .log
        .lock()
        .unwrap()
        .iter()
        .map(|served| served.rect.width)
        .collect();
    assert_eq!(
        widths,
        [1, 4, 5, 7],
        "the replaced exact request is never read"
    );
    assert!(preparer.patches_idle(), "nothing is left in flight");
}

/// A live patch over the 16 x 8 view moving the pane from edit generation
/// `generation - 1` to `generation`, reading `rect`.
fn live_patch(
    reader: &std::sync::Arc<preparing::FakeReader>,
    generation: u64,
    rect: Rect,
) -> focusforge_gui::canvas::PaneJob {
    use focusforge_gui::canvas::{EditState, Pane, Patch};
    let state = |generation: u64| EditState {
        generation: Some(generation),
        overlay: None,
    };
    let mut job = preparing::job_in(Pane::Composite, reader, 16, 100 + generation);
    job.state = state(generation);
    job.patch = Some(Patch {
        rects: vec![rect],
        base: (
            job.draw.src,
            std::num::NonZeroU32::MIN,
            state(generation - 1),
        ),
    });
    job
}

/// Drains the patch queue of a preparer whose worker is held on the first
/// read: releases every read and returns the results in `take` order.
fn drain_patches(
    preparer: &focusforge_gui::canvas::Preparer,
    release: &std::sync::mpsc::Sender<()>,
    reads: usize,
) -> Vec<focusforge_gui::canvas::Prepared> {
    for _ in 0..reads {
        release.send(()).unwrap();
    }
    let mut done = Vec::new();
    preparing::wait_for("every patch read", || {
        done.extend(preparer.take().into_iter().flatten());
        preparer.patches_idle()
    });
    done
}

#[test]
fn preparer_folds_the_live_patches_queued_behind_a_read_into_one() {
    use preparing::*;
    let (reader, release) = FakeReader::new(1);
    let preparer = focusforge_gui::canvas::Preparer::new(|| {});
    let rect = |x, y, width, height| Rect::new(x, y, width, height);

    preparer.submit_patch(live_patch(&reader, 1, rect(0, 0, 2, 2)));
    wait_for("the first patch to start", || reader.reads() == 1);
    preparer.submit_patch(live_patch(&reader, 2, rect(4, 1, 3, 2)));
    preparer.submit_patch(live_patch(&reader, 3, rect(2, 5, 4, 2)));
    preparer.submit_patch(live_patch(&reader, 4, rect(9, 0, 2, 2)));
    let done = drain_patches(&preparer, &release, 4);

    let stamps: Vec<u64> = done.iter().map(|prepared| prepared.job.stamp).collect();
    assert_eq!(
        stamps,
        [101, 104],
        "the first patch, then the three queued behind it as one"
    );
    let folded = &done[1].job;
    let patch = folded.patch.as_ref().expect("a patch job");
    assert_eq!(folded.state.generation, Some(4), "the last patch's state");
    assert_eq!(
        patch.base.2.generation,
        Some(1),
        "the first folded patch's base"
    );
    assert_eq!(
        patch.rects,
        [rect(2, 0, 9, 7)],
        "the bounding rect of the folded patches"
    );
    let served: Vec<Rect> = reader
        .log
        .lock()
        .unwrap()
        .iter()
        .map(|served| served.rect)
        .collect();
    assert_eq!(served, [rect(0, 0, 2, 2), rect(2, 0, 9, 7)], "two reads");
}

#[test]
fn preparer_leaves_a_pan_strip_out_of_a_fold() {
    use preparing::*;
    let (reader, release) = FakeReader::new(1);
    let preparer = focusforge_gui::canvas::Preparer::new(|| {});
    let rect = |x, y, width, height| Rect::new(x, y, width, height);

    preparer.submit_patch(live_patch(&reader, 1, rect(0, 0, 2, 2)));
    wait_for("the first patch to start", || reader.reads() == 1);
    preparer.submit_patch(live_patch(&reader, 2, rect(4, 1, 3, 2)));
    let mut strip = live_patch(&reader, 3, rect(0, 6, 16, 2));
    strip.patch.as_mut().expect("a patch job").base.0 = (2, 0, 16, 8);
    preparer.submit_patch(strip);
    let done = drain_patches(&preparer, &release, 3);

    let stamps: Vec<u64> = done.iter().map(|prepared| prepared.job.stamp).collect();
    assert_eq!(stamps, [101, 102, 103], "the strip is its own read");
}

#[test]
fn preparer_skips_a_superseded_requests_frame_read() {
    use focusforge_gui::canvas::Pane;
    use preparing::*;
    let (reader, release) = FakeReader::new(1);
    let preparer = focusforge_gui::canvas::Preparer::new(|| {});

    preparer.submit(vec![
        job_in(Pane::Composite, &reader, 3, 1),
        job_in(Pane::Frame, &reader, 5, 2),
    ]);
    wait_for("the composite read to start", || reader.reads() == 1);
    preparer.submit(vec![job(&reader, 7, 3)]);
    release.send(()).unwrap();
    release.send(()).unwrap();
    let done = take_stamp(&preparer, 3);

    let widths: Vec<u32> = reader
        .log
        .lock()
        .unwrap()
        .iter()
        .map(|read| read.rect.width)
        .collect();
    assert_eq!(widths, [3, 7], "the superseded frame read never starts");
    assert_eq!(done.len(), 1);
    assert_eq!(done[0].job.draw.src.2, 7);
}

/// A [`preparing::job_in`] job whose view is `ROWS` sampled rows tall: four
/// bands of the preparer's row bands, the last one short.
fn tall_job(
    pane: focusforge_gui::canvas::Pane,
    reader: &std::sync::Arc<preparing::FakeReader>,
    width: u32,
    stamp: u64,
) -> focusforge_gui::canvas::PaneJob {
    const ROWS: u32 = 200;
    let mut job = preparing::job_in(pane, reader, width, stamp);
    job.draw.src.3 = ROWS;
    job
}

/// The `(width, height)` of every rect the fake served so far.
fn served_rects(reader: &preparing::FakeReader) -> Vec<(u32, u32)> {
    let log = reader.log.lock().unwrap();
    log.iter()
        .map(|read| (read.rect.width, read.rect.height))
        .collect()
}

/// The most sampled rows a read serves per call.
const BAND_ROWS: u32 = 32;

/// The most sampled rows a backdrop read serves per call: an exact request
/// waits for at most one such band.
const BACKDROP_BAND_ROWS: u32 = 8;

/// The most source rows a backdrop band covers, one sampled row at least.
const BACKDROP_BAND_SOURCE_ROWS: u32 = 32;

/// The bands of a 200-row job, `width` wide, in bands of `rows`.
fn bands_of(width: u32, rows: u32) -> Vec<(u32, u32)> {
    (0..200)
        .step_by(rows as usize)
        .map(|first| (width, rows.min(200 - first)))
        .collect()
}

fn bands(width: u32) -> Vec<(u32, u32)> {
    bands_of(width, BAND_ROWS)
}

fn backdrop_bands(width: u32) -> Vec<(u32, u32)> {
    bands_of(width, BACKDROP_BAND_ROWS)
}

#[test]
fn replaced_request_abandons_the_running_read() {
    use focusforge_gui::canvas::{Pane, Patch, Preparer};
    use preparing::*;
    let release_all = |release: &std::sync::mpsc::Sender<()>, reads: usize| {
        for _ in 0..reads {
            release.send(()).unwrap();
        }
    };

    // A running exact Frame read stops at the next band and parks nothing; the
    // new request's Composite read starts next.
    let (reader, release) = FakeReader::new(1);
    let preparer = Preparer::new(|| {});
    preparer.submit(vec![tall_job(Pane::Frame, &reader, 5, 1)]);
    wait_for("the stale frame read's first band", || reader.reads() == 1);
    preparer.submit(vec![
        tall_job(Pane::Composite, &reader, 7, 2),
        tall_job(Pane::Frame, &reader, 9, 3),
    ]);
    release.send(()).unwrap();
    wait_for("the new request's first read", || reader.reads() == 2);
    assert_eq!(
        served_rects(&reader)[..2],
        [(5, BAND_ROWS), (7, BAND_ROWS)],
        "the stale read stops after its first band; the new Composite read is next"
    );
    assert!(
        preparer.take().is_none(),
        "an abandoned exact read parks nothing"
    );
    release_all(&release, 3 * bands(5).len());
    let done = take_stamp(&preparer, 3);
    assert!(done.iter().all(|prepared| prepared.job.stamp != 1));
    wait_for("the preparer to be idle", || preparer.exact_idle());
    let mut expected = bands(5)[..1].to_vec();
    expected.extend(bands(7));
    expected.extend(bands(9));
    assert_eq!(served_rects(&reader), expected);

    // A running backdrop read stops too and is read in full after the new request.
    let (reader, release) = FakeReader::new(1);
    let preparer = Preparer::new(|| {});
    let mut backdrop = tall_job(Pane::Composite, &reader, 5, 10);
    backdrop.backdrop = true;
    preparer.submit_backdrop(vec![backdrop]);
    wait_for("the backdrop read's first band", || reader.reads() == 1);
    preparer.submit(vec![tall_job(Pane::Composite, &reader, 7, 11)]);
    release.send(()).unwrap();
    wait_for("the new request's first read", || reader.reads() == 2);
    assert_eq!(
        served_rects(&reader)[..2],
        [(5, BACKDROP_BAND_ROWS), (7, BAND_ROWS)]
    );
    release_all(&release, 4 * backdrop_bands(5).len());
    let done = take_stamp(&preparer, 10);
    let backdrop = done.iter().find(|p| p.job.stamp == 10).unwrap();
    assert_eq!(backdrop.samples.len(), 5 * 200, "read in full");
    assert!(backdrop.samples.iter().all(|&s| s == 5));
    let mut expected = backdrop_bands(5)[..1].to_vec();
    expected.extend(bands(7));
    expected.extend(backdrop_bands(5));
    assert_eq!(served_rects(&reader), expected);

    // A newer backdrop for the pane replaces the abandoned one.
    let (reader, release) = FakeReader::new(1);
    let preparer = Preparer::new(|| {});
    let backdrop_job = |width, stamp| {
        let mut job = tall_job(Pane::Composite, &reader, width, stamp);
        job.backdrop = true;
        job
    };
    preparer.submit_backdrop(vec![backdrop_job(5, 20)]);
    wait_for("the backdrop read's first band", || reader.reads() == 1);
    preparer.submit(vec![tall_job(Pane::Composite, &reader, 7, 21)]);
    preparer.submit_backdrop(vec![backdrop_job(9, 22)]);
    release.send(()).unwrap();
    release_all(&release, 4 * backdrop_bands(5).len());
    let done = take_stamp(&preparer, 22);
    assert!(done.iter().all(|prepared| prepared.job.stamp != 20));
    let mut expected = backdrop_bands(5)[..1].to_vec();
    expected.extend(bands(7));
    expected.extend(backdrop_bands(9));
    assert_eq!(
        served_rects(&reader),
        expected,
        "the abandoned backdrop is not read again"
    );

    // A patch read runs to its end whatever is submitted.
    let (reader, release) = FakeReader::new(1);
    let preparer = Preparer::new(|| {});
    let mut patch = tall_job(Pane::Composite, &reader, 5, 30);
    patch.patch = Some(Patch {
        rects: vec![Rect::new(0, 0, 5, 200)],
        base: (patch.draw.src, NonZeroU32::MIN, patch.state.clone()),
    });
    preparer.submit_patch(patch);
    wait_for("the patch's first band", || reader.reads() == 1);
    preparer.submit(vec![tall_job(Pane::Composite, &reader, 7, 31)]);
    release.send(()).unwrap();
    wait_for("the patch's second band", || reader.reads() == 2);
    release_all(&release, bands(5).len() - 1);
    wait_for("the new request's first read", || {
        reader.reads() == bands(5).len() + 1
    });
    let done = preparer.take().expect("the patch landed");
    let landed = done.iter().find(|p| p.job.stamp == 30).unwrap();
    assert_eq!(landed.samples.len(), 5 * 200);
    release_all(&release, bands(7).len());
    take_stamp(&preparer, 31);
    let mut expected = bands(5);
    expected.extend(bands(7));
    assert_eq!(served_rects(&reader), expected);
}

#[test]
fn preparer_wakes_once_per_unconsumed_completion() {
    use preparing::*;
    let (reader, release) = FakeReader::new(1);
    for _ in 0..3 {
        release.send(()).unwrap();
    }
    let (wakes, wake) = counter();
    let preparer = focusforge_gui::canvas::Preparer::new(wake);

    preparer.submit(vec![job(&reader, 1, 1)]);
    wait_for("the first wake", || {
        wakes.load(std::sync::atomic::Ordering::SeqCst) == 1
    });
    preparer.submit(vec![job(&reader, 2, 2)]);
    wait_for("the second read", || reader.finished() == 2);

    let done = take_stamp(&preparer, 2);
    assert_eq!(done.len(), 1, "take yields only the newest completion");
    assert_eq!(
        wakes.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "a completion landing on a full slot wakes nobody"
    );
    assert!(preparer.take().is_none(), "the slot is empty after take");

    preparer.submit(vec![job(&reader, 3, 3)]);
    wait_for("the wake for an emptied slot", || {
        wakes.load(std::sync::atomic::Ordering::SeqCst) == 2
    });
    take_stamp(&preparer, 3);
}

/// Timing accounting is process-global, so this runs alone in a child.
#[test]
fn preparer_reuses_its_buffers_across_a_burst() {
    use focusforge_core::timing::{enable_trace_accounting, timing_snapshot};
    use preparing::*;

    const CHILD: &str = "FOCUSFORGE_GUI_PREPARER_BUFFER_ACCOUNTING_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let status = std::process::Command::new(
            std::env::current_exe().expect("the test binary has a path"),
        )
        .args([
            "--exact",
            "canvas::preparer_reuses_its_buffers_across_a_burst",
            "--test-threads=1",
        ])
        .env(CHILD, "1")
        .status()
        .expect("the isolated accounting test starts");
        assert!(
            status.success(),
            "the isolated accounting test passes: {status}"
        );
        return;
    }

    enable_trace_accounting();
    let sample_bytes = || {
        timing_snapshot()
            .expect("trace accounting is enabled")
            .sample_bytes
    };
    let preparer = focusforge_gui::canvas::Preparer::new(|| {});
    let mut stamp = 0;
    for spp in [3, 1] {
        let (reader, release) = FakeReader::new(spp);
        for _ in 0..200 {
            release.send(()).unwrap();
        }
        let request = |stamp: &mut u64, width: u32| {
            *stamp += 1;
            preparer.submit(vec![
                job(&reader, width, *stamp),
                job(&reader, width, *stamp),
            ]);
        };
        let settle = |stamp: u64| preparer.recycle(take_stamp(&preparer, stamp));

        // Takes both results of the request stamped `stamp` and keeps them.
        let hold = |stamp: u64| {
            let mut held = Vec::new();
            wait_for("both results of the request", || {
                if let Some(done) = preparer.take() {
                    let (mine, older): (Vec<_>, Vec<_>) =
                        done.into_iter().partition(|p| p.job.stamp == stamp);
                    preparer.recycle(older);
                    held.extend(mine);
                }
                held.len() == 2
            });
            held
        };

        // Warm-up puts a request's worth of buffers in each place one can
        // sit: with the consumer, parked in the slot, and being read into.
        request(&mut stamp, 64);
        wait_for("the first warm-up reads", || reader.finished() == 2);
        let held = hold(stamp);
        request(&mut stamp, 64);
        wait_for("the second warm-up reads", || reader.finished() == 4);
        request(&mut stamp, 64);
        wait_for("the third warm-up reads", || reader.finished() == 6);
        preparer.recycle(held);
        settle(stamp);
        let warm = sample_bytes();

        for _ in 0..20 {
            request(&mut stamp, 64);
            settle(stamp);
        }
        for _ in 0..20 {
            request(&mut stamp, 64);
        }
        settle(stamp);
        assert_eq!(
            sample_bytes() - warm,
            0,
            "spp {spp}: a burst of same-extent requests allocates no sample bytes"
        );
    }
}

#[test]
fn preparer_starts_the_newest_request_without_delay() {
    use preparing::*;
    use std::time::{Duration, Instant};

    let (reader, release) = FakeReader::new(1);
    let preparer = focusforge_gui::canvas::Preparer::new(|| {});

    let submitted = Instant::now();
    preparer.submit(vec![job(&reader, 1, 1)]);
    wait_for("the idle read to start", || reader.reads() == 1);
    let idle_start = reader.log.lock().unwrap()[0].started;
    assert!(
        idle_start - submitted < Duration::from_millis(50),
        "an idle worker starts at once: {:?}",
        idle_start - submitted
    );

    preparer.submit(vec![job(&reader, 2, 2)]);
    std::thread::sleep(Duration::from_millis(20));
    assert_eq!(reader.reads(), 1, "the busy worker starts nothing else");
    release.send(()).unwrap();
    release.send(()).unwrap();
    wait_for("the newest read to finish", || reader.finished() == 2);

    let log = reader.log.lock().unwrap();
    let first_end = log[0].ended.expect("the first read finished");
    let gap = log[1].started.saturating_duration_since(first_end);
    assert!(
        log[1].started >= first_end && gap < Duration::from_millis(50),
        "the newest read follows the active one's end: {gap:?}"
    );
}

#[test]
fn preparer_dropped_during_a_slow_read_wakes_nobody() {
    use preparing::*;
    let (reader, release) = FakeReader::new(1);
    let (wakes, wake) = counter();
    let preparer = focusforge_gui::canvas::Preparer::new(wake);

    preparer.submit(vec![job(&reader, 1, 1)]);
    wait_for("the read to start", || reader.reads() == 1);
    drop(preparer);
    release.send(()).unwrap();
    wait_for("the read to finish", || reader.finished() == 1);
    std::thread::sleep(std::time::Duration::from_millis(50));

    assert_eq!(wakes.load(std::sync::atomic::Ordering::SeqCst), 0);
}

#[test]
fn a_plane_read_is_delivered_while_a_frame_read_is_blocked() {
    use focusforge_gui::canvas::Pane;
    use preparing::*;
    let (frame, release_frame) = FakeReader::new(1);
    let (plane, release_plane) = FakeReader::new(1);
    release_plane.send(()).unwrap();
    let preparer = focusforge_gui::canvas::Preparer::new(|| {});

    preparer.submit(vec![
        job_in(Pane::Frame, &frame, 8, 1),
        job_in(Pane::Composite, &plane, 8, 2),
    ]);
    let done = take_stamp(&preparer, 2);
    assert_eq!(
        frame.finished(),
        0,
        "the composite arrives while the frame read is still blocked"
    );
    assert_eq!(done.len(), 1);
    assert_eq!(done[0].job.pane, Pane::Composite);

    release_frame.send(()).unwrap();
    let late = take_stamp(&preparer, 1);
    assert_eq!(late.len(), 1, "the frame lands on its own once released");
    assert_eq!(late[0].job.pane, Pane::Frame);
}

#[test]
fn stale_stamps_are_refused_in_any_arrival_order() {
    use focusforge_gui::canvas::StampFloor;

    let accepted = |floor: &mut StampFloor, stamps: &[u64]| -> Vec<u64> {
        stamps
            .iter()
            .copied()
            .filter(|&stamp| floor.accept(stamp))
            .collect()
    };
    assert_eq!(accepted(&mut StampFloor::default(), &[1, 2, 3]), [1, 2, 3]);
    assert_eq!(accepted(&mut StampFloor::default(), &[3, 2, 1]), [3]);
    assert_eq!(
        accepted(&mut StampFloor::default(), &[2, 1, 4, 3, 5, 5]),
        [2, 4, 5]
    );

    let mut floor = StampFloor::default();
    assert_eq!(accepted(&mut floor, &[1, 2]), [1, 2]);
    floor.reset(10);
    assert_eq!(
        accepted(&mut floor, &[9, 10, 11, 8, 12]),
        [11, 12],
        "work issued before a reset is refused, whatever its order"
    );
}

#[test]
fn prepared_samples_match_a_direct_read() {
    use focusforge_core::io::TiffStack;
    use focusforge_core::tile::Rect;
    use focusforge_gui::canvas::{Pane, PaneJob, PaneReader, Preparer};
    use focusforge_gui::viewport::PaneDraw;
    use preparing::take_stamp;
    use std::num::NonZeroU32;
    use std::sync::Arc;

    let (composite_path, _) = golden_plane_files();
    let frame_path = common::fixture_frame("mantis-64", 0);
    let frame = Arc::new(TiffStack::open_files(&[frame_path]).expect("frame opens"));
    let composite = Arc::new(TiffStack::open_files(&[composite_path]).expect("composite opens"));

    let preparer = Preparer::new(|| {});
    let mut stamp = 0;
    let mut check = |pane: Pane,
                     reader: Arc<dyn PaneReader>,
                     size: (u32, u32),
                     direct: &dyn Fn(Rect, NonZeroU32, &mut [u16])| {
        let odd = |extent: u32| (extent - 4) | 1;
        let rects = [(1, 3, odd(size.0), odd(size.1)), (0, 0, size.0, size.1)];
        for (x, y, width, height) in rects {
            for step in 1..=3 {
                let step = NonZeroU32::new(step).unwrap();
                let draw = PaneDraw {
                    src: (x, y, width, height),
                    dst: (0.0, 0.0, width as f32, height as f32),
                    crop: (0.0, 0.0, width as f32, height as f32),
                    pixelated: false,
                    step,
                };
                let (tex_w, tex_h) = draw.extent();
                let mut expected =
                    vec![
                        0u16;
                        tex_w as usize * tex_h as usize * reader.samples_per_pixel() as usize
                    ];
                let rect = Rect::new(x, y, width, height);
                direct(rect, step, &mut expected);
                stamp += 1;
                preparer.submit(vec![PaneJob {
                    pane,
                    draw,
                    stamp,
                    reader: reader.clone(),
                    indices: None,
                    state: Default::default(),
                    backdrop: false,
                    patch: None,
                }]);
                let done = take_stamp(&preparer, stamp);
                assert_eq!(
                    done[0].samples, expected,
                    "{pane:?} {:?} step {step}: worker samples equal a direct read",
                    draw.src
                );
                preparer.recycle(done);
            }
        }
    };

    check(
        Pane::Frame,
        frame.clone(),
        frame.dimensions(),
        &|rect, step, out| frame.read_tile_step_into(0, rect, step, out).unwrap(),
    );
    let composite_size = composite.dimensions();
    check(
        Pane::Composite,
        composite.clone(),
        composite_size,
        &|rect, step, out| composite.read_tile_step_into(0, rect, step, out).unwrap(),
    );
}

/// A job requested before a source switch, close, device
/// change or a newer publish renders and uploads nothing. Upload accounting
/// is process-global, so this runs alone in a child.
#[test]
fn stale_results_render_nothing() {
    use focusforge_core::timing::{enable_trace_accounting, timing_snapshot};
    use focusforge_gui::canvas::PaneJob;
    use focusforge_gui::gpu_canvas::CanvasRenderer;
    use focusforge_gui::viewport::PaneDraw;
    use std::num::NonZeroU32;

    const CHILD: &str = "FOCUSFORGE_GUI_STALE_RESULTS_ACCOUNTING_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let status = std::process::Command::new(
            std::env::current_exe().expect("the test binary has a path"),
        )
        .args([
            "--exact",
            "canvas::stale_results_render_nothing",
            "--test-threads=1",
        ])
        .env(CHILD, "1")
        .status()
        .expect("the isolated accounting test starts");
        assert!(
            status.success(),
            "the isolated accounting test passes: {status}"
        );
        return;
    }

    enable_trace_accounting();
    let Some(shared) = focusforge_gpu::device::shared_device_or_skip() else {
        return;
    };
    let (composite_path, zmap_path) = golden_plane_files();
    let frame_path = common::fixture_frame("mantis-64", 0);
    let mut renderer = CanvasRenderer::new();
    renderer.attach_device(shared.device().clone(), shared.queue().clone());
    renderer
        .set_planes(&composite_path, Some(&zmap_path))
        .unwrap();
    renderer
        .set_frame(&frame_path, None, job::host_budget())
        .unwrap();

    let draw = |x: u32| PaneDraw {
        src: (x, 5, 37, 23),
        dst: (0.0, 0.0, 37.0, 23.0),
        crop: (0.0, 0.0, 37.0, 23.0),
        pixelated: false,
        step: NonZeroU32::new(2).unwrap(),
    };
    let uploaded = || {
        timing_snapshot()
            .expect("trace accounting is enabled")
            .upload_bytes
    };
    let samples = |job: &PaneJob| {
        let (width, height) = job.draw.extent();
        let mut samples =
            vec![0u16; width as usize * height as usize * job.reader.samples_per_pixel() as usize];
        let (x, y, w, h) = job.draw.src;
        let rect = focusforge_core::tile::Rect::new(x, y, w, h);
        job.reader
            .read_step_into(rect, job.draw.step, &mut samples)
            .expect("the fixture reads");
        samples
    };
    let refused = |renderer: &mut CanvasRenderer, job: &PaneJob, label: &str| {
        let before = uploaded();
        assert!(
            renderer
                .publish_edited(job, &mut samples(job), &[], &[], None)
                .is_none(),
            "{label}: the stale job is refused"
        );
        assert_eq!(uploaded(), before, "{label}: nothing is uploaded");
    };
    let accepted = |renderer: &mut CanvasRenderer, job: &PaneJob, label: &str| {
        let before = uploaded();
        assert!(
            renderer
                .publish_edited(job, &mut samples(job), &[], &[], None)
                .is_some(),
            "{label}: the fresh job is accepted"
        );
        assert!(uploaded() > before, "{label}: the accepted job uploads");
    };

    // Older than a published view.
    let older = renderer
        .request_planes(&draw(4), None, None)
        .expect("plane job");
    let newer = renderer
        .request_planes(&draw(200), None, None)
        .expect("plane job outside retained coverage");
    accepted(&mut renderer, &newer, "newer frame view");
    refused(&mut renderer, &older, "older frame view");

    // Requesting a view the pane already shows retires work in flight.
    let in_flight = renderer
        .request_planes(&draw(350), None, None)
        .expect("plane job outside retained coverage");
    assert!(
        renderer.request_planes(&draw(200), None, None).is_none(),
        "already shown"
    );
    refused(
        &mut renderer,
        &in_flight,
        "view retired by a covered request",
    );

    // A source switch.
    let before_frame_switch = renderer.request_frame(&draw(7)).expect("frame job");
    renderer
        .set_frame(&frame_path, None, job::host_budget())
        .unwrap();
    refused(&mut renderer, &before_frame_switch, "set_frame");
    let before_frame_close = renderer.request_frame(&draw(7)).expect("frame job");
    renderer.clear_frame();
    renderer
        .set_frame(&frame_path, None, job::host_budget())
        .unwrap();
    refused(&mut renderer, &before_frame_close, "clear_frame");

    let before_planes = renderer
        .request_planes(&draw(7), None, None)
        .expect("plane job");
    let (other_composite, other_zmap) = copied_planes("stale_plane_jobs_other_planes");
    renderer
        .set_planes(&other_composite, Some(&other_zmap))
        .unwrap();
    refused(&mut renderer, &before_planes, "set_planes");
    let before_clear = renderer
        .request_planes(&draw(7), None, None)
        .expect("plane job");
    renderer.clear_planes();
    renderer
        .set_planes(&composite_path, Some(&zmap_path))
        .unwrap();
    refused(&mut renderer, &before_clear, "clear_planes");

    // A device change.
    renderer
        .set_planes(&composite_path, Some(&zmap_path))
        .unwrap();
    let before_device = renderer
        .request_planes(&draw(7), None, None)
        .expect("plane job after reset");
    renderer.detach_device();
    renderer.attach_device(shared.device().clone(), shared.queue().clone());
    refused(&mut renderer, &before_device, "detach and attach");
}

// ---------------------------------------------------------------------
// The backdrop: the whole image at a coarse step beneath a pane's exact view.
// ---------------------------------------------------------------------

/// The samples a worker would read for `job`.
fn job_samples(job: &focusforge_gui::canvas::PaneJob) -> Vec<u16> {
    let (width, height) = job.draw.extent();
    let mut samples =
        vec![0u16; width as usize * height as usize * job.reader.samples_per_pixel() as usize];
    let (x, y, w, h) = job.draw.src;
    let rect = Rect::new(x, y, w, h);
    job.reader
        .read_step_into(rect, job.draw.step, &mut samples)
        .expect("the fixture reads");
    samples
}

fn backdrop_of(width: u32, height: u32, pane: f32) -> focusforge_gui::viewport::PaneDraw {
    focusforge_gui::viewport::backdrop_draw(
        focusforge_gui::viewport::ImageSize { width, height },
        PaneRect {
            x: 0.0,
            y: 0.0,
            width: pane,
            height: pane,
            scale_factor: 1.0,
        },
    )
    .expect("a non-empty image and pane draw a backdrop")
}

/// The backdrop queue keeps one job per pane: a later submit for another
/// pane leaves a pending job alone, and one for the same pane replaces it.
/// Per pane and per content change the renderer issues one job: not again
/// while it is in flight or published, and not for any burst of pan or zoom
/// reads.
#[test]
fn backdrop_is_read_once_per_content_change() {
    use focusforge_gui::canvas::{OverlayDraw, Pane, Preparer};
    use focusforge_gui::gpu_canvas::CanvasRenderer;
    use preparing::*;

    // Worker queue, no device needed.
    let (reader, release) = FakeReader::new(1);
    let preparer = Preparer::new(|| {});
    preparer.submit(vec![job(&reader, 1, 1)]);
    wait_for("the blocking read to start", || reader.reads() == 1);
    let backdrop = |pane: Pane, stamp: u64| {
        let mut queued = job(&reader, 8 + stamp as u32, stamp);
        queued.pane = pane;
        queued.backdrop = true;
        queued
    };
    preparer.submit_backdrop(vec![backdrop(Pane::Frame, 10)]);
    preparer.submit_backdrop(vec![backdrop(Pane::Frame, 11)]);
    preparer.submit_backdrop(vec![backdrop(Pane::Composite, 12)]);
    for _ in 0..3 {
        release.send(()).unwrap();
    }
    let mut stamps = Vec::new();
    wait_for("both panes' backdrops", || {
        if let Some(done) = preparer.take() {
            stamps.extend(done.iter().map(|p| (p.job.stamp, p.job.backdrop)));
            preparer.recycle(done);
        }
        stamps.iter().filter(|(_, backdrop)| *backdrop).count() == 2
    });
    stamps.sort();
    assert_eq!(
        stamps.into_iter().filter(|(_, b)| *b).collect::<Vec<_>>(),
        [(11, true), (12, true)],
        "the newer frame job replaced the older; the composite job kept the frame's"
    );
    assert_eq!(reader.reads(), 3, "the blocker plus one read per pane");

    // Renderer job issue.
    let Some(shared) = focusforge_gpu::device::shared_device_or_skip() else {
        return;
    };
    let (composite_path, zmap_path) = golden_plane_files();
    let frame_path = common::fixture_frame("mantis-64", 0);
    let mut renderer = CanvasRenderer::new();
    renderer.attach_device(shared.device().clone(), shared.queue().clone());
    renderer
        .set_planes(&composite_path, Some(&zmap_path))
        .unwrap();
    renderer
        .set_frame(&frame_path, None, job::host_budget())
        .unwrap();
    let frame_back = backdrop_of(64, 64, 32.0);
    let plane_back = backdrop_of(512, 512, 128.0);
    let view = |x: u32| focusforge_gui::viewport::PaneDraw {
        src: (x, 5, 37, 23),
        dst: (0.0, 0.0, 37.0, 23.0),
        crop: (0.0, 0.0, 37.0, 23.0),
        pixelated: false,
        step: NonZeroU32::new(2).unwrap(),
    };

    let first = renderer
        .request_frame_backdrop(&frame_back)
        .expect("the first frame backdrop job");
    assert!(
        renderer.request_frame_backdrop(&frame_back).is_none(),
        "no second job while one is in flight"
    );
    assert!(
        renderer
            .publish_edited(&first, &mut job_samples(&first), &[], &[], None)
            .is_some()
    );
    for x in 0..20 {
        assert!(renderer.request_frame(&view(x)).is_some(), "exact view {x}");
        assert!(
            renderer.request_frame_backdrop(&frame_back).is_none(),
            "a pan or zoom repaint issues no frame backdrop job"
        );
    }

    renderer
        .set_frame(&frame_path, None, job::host_budget())
        .unwrap();
    let switched = renderer
        .request_frame_backdrop(&frame_back)
        .expect("a frame switch issues one job");
    assert!(renderer.request_frame_backdrop(&frame_back).is_none());
    assert!(
        renderer
            .publish_edited(&switched, &mut job_samples(&switched), &[], &[], None)
            .is_some()
    );
    assert!(renderer.request_frame_backdrop(&frame_back).is_none());

    let plane = |renderer: &mut CanvasRenderer,
                 generation: Option<u64>,
                 overlay: Option<&OverlayDraw>,
                 label: &str| {
        let issued = renderer
            .request_plane_backdrop(&plane_back, generation, overlay)
            .unwrap_or_else(|| panic!("{label}: one new composite backdrop job"));
        assert!(
            renderer
                .request_plane_backdrop(&plane_back, generation, overlay)
                .is_none(),
            "{label}: not again while in flight"
        );
        assert!(
            renderer
                .publish_edited(&issued, &mut job_samples(&issued), &[], &[], None)
                .is_some(),
            "{label}: the job publishes"
        );
        assert!(
            renderer
                .request_plane_backdrop(&plane_back, generation, overlay)
                .is_none(),
            "{label}: not again once published"
        );
    };
    plane(&mut renderer, None, None, "first");
    for x in 0..20 {
        assert!(
            renderer.request_planes(&view(x), None, None).is_some(),
            "exact plane view {x}"
        );
        assert!(
            renderer
                .request_plane_backdrop(&plane_back, None, None)
                .is_none(),
            "a pan or zoom repaint issues no composite backdrop job"
        );
    }
    plane(&mut renderer, Some(1), None, "an edit generation");
    plane(&mut renderer, Some(2), None, "the next edit generation");
    let overlay = OverlayDraw::for_opacity(8, 0.5);
    plane(&mut renderer, Some(2), Some(&overlay), "an overlay toggle");
}

/// The composite job of `renderer` for `generation` and `overlay`, exact or
/// backdrop, issued over freshly set planes so no earlier publish covers it.
fn composite_job(
    renderer: &mut focusforge_gui::gpu_canvas::CanvasRenderer,
    planes: (&Path, Option<&Path>),
    generation: Option<u64>,
    overlay: Option<&focusforge_gui::canvas::OverlayDraw>,
    backdrop: bool,
) -> focusforge_gui::canvas::PaneJob {
    let exact = focusforge_gui::viewport::PaneDraw {
        src: (0, 0, 64, 64),
        dst: (0.0, 0.0, 64.0, 64.0),
        crop: (0.0, 0.0, 64.0, 64.0),
        pixelated: false,
        step: NonZeroU32::MIN,
    };
    renderer
        .set_planes(planes.0, planes.1)
        .expect("the composite opens whatever the Z-Map is");
    let job = if backdrop {
        renderer.request_plane_backdrop(&backdrop_of(512, 512, 128.0), generation, overlay)
    } else {
        renderer.request_planes(&exact, generation, overlay)
    };
    job.unwrap_or_else(|| {
        panic!("a composite job issues (backdrop {backdrop}, generation {generation:?})")
    })
}

/// The composite pane draws without the Z-Map: absent, or a file that fails
/// to open, its jobs issue and publish exact and backdrop, with and without
/// an edit generation, and with the overlay requested, and none carries an
/// index reader.
#[test]
fn display_ignores_the_zmap() {
    use focusforge_gui::canvas::EditedView;
    use focusforge_gui::gpu_canvas::CanvasRenderer;

    let Some(shared) = focusforge_gpu::device::shared_device_or_skip() else {
        return;
    };
    let (composite, _) = golden_plane_files();
    let garbage = common::tree("display_ignores_the_zmap").join("zmap.tif");
    fs::write(&garbage, b"not a Z-Map").unwrap();
    let mut renderer = CanvasRenderer::new();
    renderer.attach_device(shared.device().clone(), shared.queue().clone());
    let tiles = ResidentTiles::new(16, 512, 512, 3);
    let view = EditedView { tiles: &tiles };
    let overlay = focusforge_gui::canvas::OverlayDraw::for_opacity(8, 0.5);

    for zmap in [None, Some(garbage.as_path())] {
        for generation in [None, Some(tiles.generation())] {
            for overlay in [None, Some(&overlay)] {
                let label = format!("zmap {zmap:?}, generation {generation:?}");
                let edited = generation.map(|_| &view);
                for backdrop in [false, true] {
                    let planes = (composite.as_path(), zmap);
                    let job = composite_job(&mut renderer, planes, generation, overlay, backdrop);
                    assert!(job.indices.is_none(), "{label}: no index reader");
                    let published =
                        renderer.publish_edited(&job, &mut job_samples(&job), &[], &[], edited);
                    assert!(
                        published.is_some(),
                        "{label}: the job publishes (backdrop {backdrop})"
                    );
                }
            }
        }
    }
}

/// Re-setting the planes already open keeps a composite job issued before it
/// valid; planes rewritten under the same paths refuse it.
#[test]
fn set_planes_on_the_open_planes_keeps_an_in_flight_job() {
    use focusforge_gui::gpu_canvas::CanvasRenderer;
    use std::io::Write;

    let Some(shared) = focusforge_gpu::device::shared_device_or_skip() else {
        return;
    };
    let (composite, zmap) = copied_planes("set_planes_on_the_open_planes");
    let mut renderer = CanvasRenderer::new();
    renderer.attach_device(shared.device().clone(), shared.queue().clone());
    let job = composite_job(&mut renderer, (&composite, Some(&zmap)), None, None, false);

    renderer.set_planes(&composite, Some(&zmap)).unwrap();
    assert!(
        renderer
            .publish_edited(&job, &mut job_samples(&job), &[], &[], None)
            .is_some(),
        "the same planes leave the in-flight composite valid"
    );

    let wider = focusforge_gui::viewport::PaneDraw {
        src: (0, 0, 200, 200),
        dst: (0.0, 0.0, 200.0, 200.0),
        crop: (0.0, 0.0, 200.0, 200.0),
        pixelated: false,
        step: NonZeroU32::MIN,
    };
    let job = renderer
        .request_planes(&wider, None, None)
        .expect("a composite job issues");
    fs::OpenOptions::new()
        .append(true)
        .open(&composite)
        .unwrap()
        .write_all(&[0])
        .unwrap();
    renderer.set_planes(&composite, Some(&zmap)).unwrap();
    assert!(
        renderer
            .publish_edited(&job, &mut job_samples(&job), &[], &[], None)
            .is_none(),
        "a composite rewritten in place refuses the job issued before it"
    );
}

/// The index reader rides a composite job iff the overlay is on: an edit
/// generation, the exact view and the backdrop alone never attach it.
#[test]
fn zmap_is_read_lazily() {
    use focusforge_gui::gpu_canvas::CanvasRenderer;

    let Some(shared) = focusforge_gpu::device::shared_device_or_skip() else {
        return;
    };
    let (composite, zmap) = golden_plane_files();
    let mut renderer = CanvasRenderer::new();
    renderer.attach_device(shared.device().clone(), shared.queue().clone());
    let overlay = focusforge_gui::canvas::OverlayDraw::for_opacity(8, 0.5);

    for generation in [None, Some(1)] {
        for overlay in [None, Some(&overlay)] {
            for backdrop in [false, true] {
                let planes = (composite.as_path(), Some(zmap.as_path()));
                let job = composite_job(&mut renderer, planes, generation, overlay, backdrop);
                assert_eq!(
                    job.indices.is_some(),
                    overlay.is_some(),
                    "generation {generation:?}, overlay {}, backdrop {backdrop}",
                    overlay.is_some()
                );
            }
        }
    }
}

/// A backdrop job issued before a source, frame, device or newer
/// publish renders and uploads nothing, whichever of it and the exact
/// results arrives first. Upload accounting is process-global, so this runs
/// alone in a child.
#[test]
fn backdrop_from_a_previous_content_is_refused() {
    use focusforge_core::timing::{enable_trace_accounting, timing_snapshot};
    use focusforge_gui::canvas::PaneJob;
    use focusforge_gui::gpu_canvas::CanvasRenderer;

    const CHILD: &str = "FOCUSFORGE_GUI_STALE_BACKDROP_ACCOUNTING_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let status = std::process::Command::new(
            std::env::current_exe().expect("the test binary has a path"),
        )
        .args([
            "--exact",
            "canvas::backdrop_from_a_previous_content_is_refused",
            "--test-threads=1",
        ])
        .env(CHILD, "1")
        .status()
        .expect("the isolated accounting test starts");
        assert!(
            status.success(),
            "the isolated accounting test passes: {status}"
        );
        return;
    }

    enable_trace_accounting();
    let Some(shared) = focusforge_gpu::device::shared_device_or_skip() else {
        return;
    };
    let (composite_path, zmap_path) = golden_plane_files();
    let frame_path = common::fixture_frame("mantis-64", 0);
    let mut renderer = CanvasRenderer::new();
    renderer.attach_device(shared.device().clone(), shared.queue().clone());
    renderer
        .set_planes(&composite_path, Some(&zmap_path))
        .unwrap();
    renderer
        .set_frame(&frame_path, None, job::host_budget())
        .unwrap();
    let frame_back = backdrop_of(64, 64, 32.0);
    let plane_back = backdrop_of(512, 512, 128.0);
    let exact = focusforge_gui::viewport::PaneDraw {
        src: (4, 5, 37, 23),
        dst: (0.0, 0.0, 37.0, 23.0),
        crop: (0.0, 0.0, 37.0, 23.0),
        pixelated: false,
        step: NonZeroU32::new(2).unwrap(),
    };
    let uploaded = || {
        timing_snapshot()
            .expect("trace accounting is enabled")
            .upload_bytes
    };
    let refused = |renderer: &mut CanvasRenderer, job: &PaneJob, label: &str| {
        let before = uploaded();
        assert!(
            renderer
                .publish_edited(job, &mut job_samples(job), &[], &[], None)
                .is_none(),
            "{label}: the stale backdrop is refused"
        );
        assert_eq!(uploaded(), before, "{label}: nothing is uploaded");
    };
    let accepted = |renderer: &mut CanvasRenderer, job: &PaneJob, label: &str| {
        let before = uploaded();
        assert!(
            renderer
                .publish_edited(job, &mut job_samples(job), &[], &[], None)
                .is_some(),
            "{label}: the fresh backdrop is accepted"
        );
        assert!(uploaded() > before, "{label}: the accepted job uploads");
    };

    // Every reset, each with an exact result landing before or after.
    for exact_first in [false, true] {
        let order = if exact_first {
            "exact first"
        } else {
            "exact last"
        };
        let old = renderer.request_frame_backdrop(&frame_back).expect("job");
        renderer
            .set_frame(&frame_path, None, job::host_budget())
            .unwrap();
        let fresh_exact = renderer.request_frame(&exact).expect("exact job");
        if exact_first {
            accepted(&mut renderer, &fresh_exact, "the exact result");
        }
        refused(&mut renderer, &old, &format!("set_frame, {order}"));
        if !exact_first {
            accepted(&mut renderer, &fresh_exact, "the exact result");
        }
    }
    let old = renderer.request_frame_backdrop(&frame_back).expect("job");
    renderer.clear_frame();
    renderer
        .set_frame(&frame_path, None, job::host_budget())
        .unwrap();
    refused(&mut renderer, &old, "clear_frame");

    let old = renderer
        .request_plane_backdrop(&plane_back, None, None)
        .expect("job");
    let (other_composite, other_zmap) = copied_planes("stale_backdrop_jobs_other_planes");
    renderer
        .set_planes(&other_composite, Some(&other_zmap))
        .unwrap();
    refused(&mut renderer, &old, "set_planes");
    let old = renderer
        .request_plane_backdrop(&plane_back, None, None)
        .expect("job");
    renderer.clear_planes();
    renderer
        .set_planes(&composite_path, Some(&zmap_path))
        .unwrap();
    refused(&mut renderer, &old, "clear_planes");
    let old = renderer
        .request_plane_backdrop(&plane_back, Some(1), None)
        .expect("job");
    renderer.detach_device();
    renderer.attach_device(shared.device().clone(), shared.queue().clone());
    refused(&mut renderer, &old, "detach and attach");

    // An older backdrop job behind a newer published one.
    let older = renderer.request_frame_backdrop(&frame_back).expect("job");
    let newer = renderer
        .request_frame_backdrop(&backdrop_of(64, 64, 16.0))
        .expect("job");
    accepted(&mut renderer, &newer, "the newer backdrop");
    refused(&mut renderer, &older, "behind a newer backdrop");
}

/// Without a device no backdrop is requested or shown; losing the device
/// drops the published one and a late job; attaching one asks again.
#[test]
fn backdrop_follows_device_detach_and_attach() {
    use focusforge_gui::canvas::Pane;
    use focusforge_gui::gpu_canvas::CanvasRenderer;

    let (composite_path, zmap_path) = golden_plane_files();
    let frame_path = common::fixture_frame("mantis-64", 0);
    let frame_back = backdrop_of(64, 64, 32.0);
    let plane_back = backdrop_of(512, 512, 128.0);

    let mut renderer = CanvasRenderer::new();
    renderer
        .set_planes(&composite_path, Some(&zmap_path))
        .unwrap();
    renderer
        .set_frame(&frame_path, None, job::host_budget())
        .unwrap();
    assert!(renderer.request_frame_backdrop(&frame_back).is_none());
    assert!(
        renderer
            .request_plane_backdrop(&plane_back, None, None)
            .is_none()
    );
    assert!(
        renderer
            .backdrop_placement(Pane::Frame, &frame_back)
            .is_none()
    );

    let Some(shared) = focusforge_gpu::device::shared_device_or_skip() else {
        return;
    };
    renderer.attach_device(shared.device().clone(), shared.queue().clone());
    let first = renderer.request_frame_backdrop(&frame_back).expect("job");
    assert!(
        renderer
            .publish_edited(&first, &mut job_samples(&first), &[], &[], None)
            .is_some()
    );
    assert!(
        renderer
            .backdrop_placement(Pane::Frame, &frame_back)
            .is_some()
    );
    let plane = renderer
        .request_plane_backdrop(&plane_back, None, None)
        .expect("job");
    assert!(
        renderer
            .publish_edited(&plane, &mut job_samples(&plane), &[], &[], None)
            .is_some()
    );
    assert!(
        renderer
            .backdrop_placement(Pane::Composite, &plane_back)
            .is_some()
    );

    let late = renderer
        .request_frame_backdrop(&backdrop_of(64, 64, 16.0))
        .expect("job");
    renderer.detach_device();
    assert!(
        renderer
            .backdrop_placement(Pane::Frame, &frame_back)
            .is_none(),
        "the frame backdrop is gone with the device"
    );
    assert!(
        renderer
            .backdrop_placement(Pane::Composite, &plane_back)
            .is_none(),
        "the composite backdrop is gone with the device"
    );
    assert!(renderer.request_frame_backdrop(&frame_back).is_none());
    assert!(
        renderer
            .publish_edited(&late, &mut job_samples(&late), &[], &[], None)
            .is_none()
    );

    renderer.attach_device(shared.device().clone(), shared.queue().clone());
    assert!(
        renderer
            .backdrop_placement(Pane::Frame, &frame_back)
            .is_none(),
        "an attached device starts with no backdrop"
    );
    let again = renderer
        .request_frame_backdrop(&frame_back)
        .expect("the backdrop is requested again");
    assert!(
        renderer
            .publish_edited(&again, &mut job_samples(&again), &[], &[], None)
            .is_some()
    );
    assert!(
        renderer
            .request_plane_backdrop(&plane_back, None, None)
            .is_some(),
        "the composite backdrop is requested again"
    );
}

/// The backdrop reads the same samples a direct stepped read of its source
/// does, at the step `backdrop_draw` chose.
#[test]
fn backdrop_samples_match_a_direct_read() {
    use focusforge_gui::canvas::{Pane, PaneJob, PaneReader, Preparer};
    use preparing::take_stamp;
    use std::sync::Arc;

    let (composite_path, _) = golden_plane_files();
    let frame = Arc::new(
        TiffStack::open_files(&[common::fixture_frame("mantis-64", 0)]).expect("frame opens"),
    );
    let composite = Arc::new(TiffStack::open_files(&[composite_path]).expect("composite opens"));

    let (width, height) = (1u32, 40u32);
    let column: Vec<u16> = (0..height).map(|i| (i * 311 % 1009) as u16).collect();
    let column_path = common::tree("backdrop_one_pixel_wide").join("column.tif");
    let mut writer = TiffWriter::create(
        &column_path,
        TiffSpec {
            width,
            height,
            samples_per_pixel: 1,
            description: None,
        },
    )
    .unwrap();
    writer
        .write_tile(Rect::new(0, 0, width, height), &column)
        .unwrap();
    writer.finish().unwrap();
    let thin = Arc::new(TiffStack::open_files(&[column_path]).expect("column opens"));

    let preparer = Preparer::new(|| {});
    let mut stamp = 0;
    let mut check = |label: &str,
                     pane: Pane,
                     reader: Arc<dyn PaneReader>,
                     size: (u32, u32),
                     direct: &dyn Fn(Rect, NonZeroU32, &mut [u16])| {
        // An image smaller than the pane, then panes it needs coarser reads for.
        for pane_side in [4.0 * size.0.max(size.1) as f32, 16.0, 7.0, 3.0] {
            let draw = focusforge_gui::viewport::backdrop_draw(
                focusforge_gui::viewport::ImageSize {
                    width: size.0,
                    height: size.1,
                },
                PaneRect {
                    x: 0.0,
                    y: 0.0,
                    width: pane_side,
                    height: pane_side,
                    scale_factor: 1.0,
                },
            )
            .expect("a backdrop draw");
            let (tex_w, tex_h) = draw.extent();
            let mut expected =
                vec![0u16; tex_w as usize * tex_h as usize * reader.samples_per_pixel() as usize];
            let (x, y, w, h) = draw.src;
            direct(Rect::new(x, y, w, h), draw.step, &mut expected);
            stamp += 1;
            preparer.submit_backdrop(vec![PaneJob {
                pane,
                draw,
                stamp,
                reader: reader.clone(),
                indices: None,
                state: Default::default(),
                backdrop: true,
                patch: None,
            }]);
            let done = take_stamp(&preparer, stamp);
            let got = done
                .iter()
                .find(|p| p.job.stamp == stamp)
                .expect("the backdrop completes");
            assert_eq!(
                got.samples, expected,
                "{label} in a pane of {pane_side}: step {} extent {tex_w}x{tex_h}",
                draw.step
            );
            preparer.recycle(done);
        }
    };

    check(
        "mantis-64 frame",
        Pane::Frame,
        frame.clone(),
        frame.dimensions(),
        &|rect, step, out| frame.read_tile_step_into(0, rect, step, out).unwrap(),
    );
    let size = composite.dimensions();
    check(
        "mantis-512 composite",
        Pane::Composite,
        composite.clone(),
        size,
        &|rect, step, out| composite.read_tile_step_into(0, rect, step, out).unwrap(),
    );
    check(
        "one-pixel-wide image",
        Pane::Frame,
        thin.clone(),
        (width, height),
        &|rect, step, out| thin.read_tile_step_into(0, rect, step, out).unwrap(),
    );
}

/// While an exact read runs, a backdrop read waits and a newer exact request
/// replaces a pending one; once the exact reads are done the backdrop runs,
/// and neither result replaces the other.
#[test]
fn preparer_keeps_exact_and_backdrop_results_apart() {
    use focusforge_gui::canvas::Preparer;
    use preparing::*;

    for newer_exact in [false, true] {
        let (exact, release_exact) = FakeReader::new(1);
        let (backdrop_reader, release_backdrop) = FakeReader::new(1);
        let preparer = Preparer::new(|| {});
        preparer.submit(vec![job(&exact, 1, 1)]);
        wait_for("the blocking read to start", || exact.reads() == 1);

        let mut fill = job(&backdrop_reader, 22, 2);
        fill.backdrop = true;
        preparer.submit_backdrop(vec![fill]);
        preparer.submit(vec![job(&exact, 33, 3)]);
        let last_exact = if newer_exact {
            preparer.submit(vec![job(&exact, 44, 4)]);
            4
        } else {
            3
        };
        for _ in 0..2 {
            release_exact.send(()).unwrap();
        }
        wait_for("the backdrop read to start", || {
            backdrop_reader.reads() == 1
        });
        release_backdrop.send(()).unwrap();
        wait_for("both reads", || {
            exact.finished() == 2 && backdrop_reader.finished() == 1
        });
        let widths: Vec<u32> = exact
            .log
            .lock()
            .unwrap()
            .iter()
            .map(|served| served.rect.width)
            .collect();
        assert_eq!(
            widths,
            [1, 11 * last_exact as u32],
            "the newer exact request replaces the pending one (newer exact: {newer_exact})"
        );
        let exact_ended = exact.log.lock().unwrap()[1].ended.unwrap();
        let backdrop_started = backdrop_reader.log.lock().unwrap()[0].started;
        assert!(
            backdrop_started >= exact_ended,
            "the backdrop starts once the exact reads are done (newer exact: {newer_exact})"
        );
        let mut done = Vec::new();
        wait_for("both results", || {
            if let Some(batch) = preparer.take() {
                done.extend(batch.iter().map(|p| (p.job.stamp, p.job.backdrop)));
                preparer.recycle(batch);
            }
            done.iter().any(|(_, backdrop)| *backdrop) && done.iter().any(|(s, _)| *s == last_exact)
        });
        done.retain(|(stamp, _)| *stamp != 1);
        done.sort_unstable();
        assert_eq!(
            done,
            [(2, true), (last_exact, false)],
            "the exact result and the backdrop result both arrive"
        );
    }
}

/// An exact request is read while one band of a backdrop read is blocked
/// inside its reader; once that band returns, the backdrop reads no further
/// band of the stopped read and starts again from its first row.
#[test]
fn an_exact_read_does_not_wait_for_a_blocked_backdrop_band() {
    use focusforge_gui::canvas::Preparer;
    use preparing::*;

    let (backdrop_reader, release_backdrop) = FakeReader::new(1);
    let (exact, release_exact) = FakeReader::new(1);
    let preparer = Preparer::new(|| {});
    // 192 rows, read in several backdrop bands.
    let mut backdrop = job(&backdrop_reader, 22, 1);
    backdrop.backdrop = true;
    backdrop.draw.src = (0, 0, 22, 192);
    preparer.submit_backdrop(vec![backdrop]);
    wait_for("the backdrop's first band to start", || {
        backdrop_reader.reads() == 1
    });

    release_exact.send(()).unwrap();
    preparer.submit(vec![job(&exact, 33, 2)]);
    let done = take_stamp(&preparer, 2);
    assert!(
        done.iter().any(|p| p.job.stamp == 2 && !p.job.backdrop),
        "the exact result arrives"
    );
    assert_eq!(
        backdrop_reader.finished(),
        0,
        "the backdrop band is still blocked when the exact result is taken"
    );
    preparer.recycle(done);

    release_backdrop.send(()).unwrap();
    wait_for("the backdrop to start over", || {
        backdrop_reader.reads() == 2
    });
    let rows: Vec<u32> = backdrop_reader
        .log
        .lock()
        .unwrap()
        .iter()
        .map(|served| served.rect.y)
        .collect();
    assert_eq!(
        rows,
        [0, 0],
        "the stopped backdrop read no further band: its second read begins at the first row"
    );
}

/// Exact reads are idle only once nothing is queued, none is running and the
/// result has been taken; a backdrop read does not count.
#[test]
fn preparer_is_exact_idle_only_once_the_exact_read_is_taken() {
    use focusforge_gui::canvas::Preparer;
    use preparing::*;

    let (reader, release) = FakeReader::new(1);
    let preparer = Preparer::new(|| {});
    assert!(preparer.exact_idle(), "a fresh preparer has no exact work");

    preparer.submit(vec![job(&reader, 1, 1)]);
    wait_for("the exact read to start", || reader.reads() == 1);
    assert!(!preparer.exact_idle(), "an exact read is running");

    release.send(()).unwrap();
    wait_for("the exact read to finish", || reader.finished() == 1);
    assert!(!preparer.exact_idle(), "the result is not taken yet");

    take_stamp(&preparer, 1);
    assert!(preparer.exact_idle(), "taken: nothing exact is left");

    let (reader, release) = FakeReader::new(1);
    let preparer = Preparer::new(|| {});
    let mut fill = job(&reader, 22, 2);
    fill.backdrop = true;
    preparer.submit_backdrop(vec![fill]);
    wait_for("the backdrop read to start", || reader.reads() == 1);
    assert!(preparer.exact_idle(), "a backdrop read never holds the cap");
    release.send(()).unwrap();
}

#[test]
fn overlay_keeps_sealed_pixels_where_index_unchanged() {
    let stack = mantis64_stack();
    let planes = frame_planes(&stack);
    let region = Rect::new(9, 14, 23, 19);
    // Inside the region one diagonal band comes from another frame; every
    // other pixel there keeps the first frame's.
    let mut installed = region_samples(&planes[0], region);
    for y in 0..region.height {
        for x in 0..region.width {
            if (region.x + x + region.y + y).is_multiple_of(4) {
                let i = (((region.y + y) * MAP + region.x + x) * 3) as usize;
                let at = ((y * region.width + x) * 3) as usize;
                installed[at..at + 3].copy_from_slice(&planes[1][i..i + 3]);
            }
        }
    }
    let mut tiles = ResidentTiles::new(16, MAP, MAP, 3);
    tiles.install(region, &installed);

    // The sealed composite stands in as a sentinel no frame sample equals,
    // so an installed pixel in its place cannot hide.
    let sealed_sample = |i: usize| 60000 + (i % 1000) as u16;
    for step in [1u32, 2] {
        let step = NonZeroU32::new(step).unwrap();
        let out_w = MAP.div_ceil(step.get());
        let texels = (out_w * out_w) as usize;
        let mut samples: Vec<u16> = (0..texels * 3).map(sealed_sample).collect();
        overlay_edited(&mut samples, WHOLE_MAP, step, 3, &tiles, None);
        for ty in 0..out_w {
            for tx in 0..out_w {
                let (x, y) = (tx * step.get(), ty * step.get());
                let t = (ty * out_w + tx) as usize;
                let expected: Vec<u16> = if contains(region, x, y) {
                    let at = (((y - region.y) * region.width + (x - region.x)) * 3) as usize;
                    installed[at..at + 3].to_vec()
                } else {
                    (t * 3..t * 3 + 3).map(sealed_sample).collect()
                };
                assert_eq!(
                    &samples[t * 3..t * 3 + 3],
                    expected.as_slice(),
                    "step {step} ({x}, {y})"
                );
            }
        }
    }
}

/// `FrameSource` opens an LZW-compressed frame through `open_frame_set`,
/// reading the same samples as its uncompressed original, at step 1 and
/// step 2 -- the editor is not narrowed to the mmap fast path.
#[test]
fn compressed_frame_reads_the_same_samples_as_its_uncompressed_original() {
    let uncompressed = common::fixture_frame("mantis-64", 0);
    let compressed = common::fixture_frame("mantis-64-lzw-p2-strip-ii", 0);

    for step in [
        std::num::NonZeroU32::MIN,
        std::num::NonZeroU32::new(2).unwrap(),
    ] {
        let mut plain = FrameSource::default();
        plain
            .set(&uncompressed, None, job::host_budget())
            .expect("the uncompressed fixture frame must open");
        let mut lzw = FrameSource::default();
        lzw.set(&compressed, None, job::host_budget())
            .expect("the LZW fixture frame must open through open_frame_set");

        let (w, h) = plain
            .dimensions()
            .expect("the uncompressed frame has a size");
        assert_eq!(
            lzw.dimensions(),
            Some((w, h)),
            "step {step}: both readers report the same frame size"
        );
        let spp = plain.samples_per_pixel().expect("samples per pixel");
        let rect = focusforge_core::tile::Rect::new(0, 0, w, h);
        let out_w = w.div_ceil(step.get());
        let out_h = h.div_ceil(step.get());
        let mut plain_out = vec![0u16; out_w as usize * out_h as usize * spp as usize];
        let mut lzw_out = plain_out.clone();
        plain
            .read_into(rect, step, &mut plain_out)
            .expect("the uncompressed frame reads");
        lzw.read_into(rect, step, &mut lzw_out)
            .expect("the LZW frame reads");
        assert_eq!(
            plain_out, lzw_out,
            "step {step}: the LZW frame must read the same samples as its uncompressed original"
        );
    }
}

/// Real pointer events across the Composite pane paint a stroke that settles
/// in under a second, and the click on Undo that follows is handled: the
/// stroke's pointer grab does not outlive its release.
#[test]
fn a_stroke_does_not_swallow_the_next_click() {
    use slint::platform::{PointerEventButton, WindowEvent};
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::{Arc, Mutex};

    const BUDGET: Duration = Duration::from_secs(1);

    let mut controller = AppController::new();
    controller.set_scratch_root_for_test(common::tree("stroke_next_click_scratch"));
    open_fixture_tab(&mut controller, "stroke_next_click", "mantis-64", 3);
    assert!(controller.start_fuse());
    common::wait_for_settle(&mut controller, Duration::from_secs(60))
        .expect("the fixture must fuse");
    common::enter_editor(&mut controller);

    common::init_window_backend();
    let app = AppWindow::new().unwrap();
    app.window().set_size(slint::PhysicalSize::new(1440, 900));
    app.global::<Shell>().set_project_loaded(true);
    app.global::<Shell>().set_mode("editor".into());
    let controller = Arc::new(Mutex::new(controller));
    let _installed = focusforge_gui::bridge::install(
        &app,
        controller.clone(),
        common::empty_canvas(),
        Rc::new(RefCell::new(None)),
    );
    slint::platform::update_timers_and_animations();
    app.global::<Shell>().invoke_canvas_resized();

    let rect = |id: &str| {
        let handle = ElementQuery::from_root(&app)
            .match_id(id)
            .find_first()
            .unwrap_or_else(|| panic!("no element matched id {id:?}"));
        (handle.absolute_position(), handle.size())
    };
    let event = |event: WindowEvent| {
        app.window().dispatch_event(event);
        slint::platform::update_timers_and_animations();
    };
    let (pane, size) = rect("FFCanvas::pane-right");
    let at = |fx: f32, fy: f32| {
        slint::LogicalPosition::new(pane.x + size.width * fx, pane.y + size.height * fy)
    };

    let started = Instant::now();
    let first = at(0.45, 0.5);
    event(WindowEvent::PointerMoved { position: first });
    event(WindowEvent::PointerPressed {
        position: first,
        button: PointerEventButton::Left,
    });
    for step in 1..=20 {
        event(WindowEvent::PointerMoved {
            position: at(0.45 + 0.01 * step as f32, 0.5),
        });
    }
    let last = at(0.65, 0.5);
    event(WindowEvent::PointerReleased {
        position: last,
        button: PointerEventButton::Left,
    });
    common::settle_region_renders(&mut controller.lock().unwrap());
    let stroke = started.elapsed();
    assert_eq!(
        controller
            .lock()
            .unwrap()
            .edit_session()
            .unwrap()
            .ops()
            .count(),
        1,
        "the drag across the Composite appends one stroke"
    );

    focusforge_gui::bridge::push_editor_toolbar(&app, &controller.lock().unwrap());
    assert!(
        app.global::<Shell>().get_can_undo(),
        "the stroke enables Undo"
    );
    let (undo, undo_size) = rect("FFEditorToolbar::undo");
    let button = slint::LogicalPosition::new(
        undo.x + undo_size.width / 2.0,
        undo.y + undo_size.height / 2.0,
    );
    let started = Instant::now();
    event(WindowEvent::PointerMoved { position: button });
    event(WindowEvent::PointerPressed {
        position: button,
        button: PointerEventButton::Left,
    });
    event(WindowEvent::PointerReleased {
        position: button,
        button: PointerEventButton::Left,
    });
    common::settle_region_renders(&mut controller.lock().unwrap());
    let click = started.elapsed();
    {
        let controller = controller.lock().unwrap();
        let session = controller.edit_session().unwrap();
        assert!(!session.can_undo(), "the click on Undo landed");
        assert!(session.can_redo(), "the undone stroke can be redone");
    }

    println!("stroke across the Composite, press to settled render: {stroke:?}");
    println!("click on Undo, press to settled render: {click:?}");
    assert!(
        stroke < BUDGET,
        "the stroke took {stroke:?}, over {BUDGET:?}"
    );
    assert!(
        click < BUDGET,
        "the Undo click took {click:?}, over {BUDGET:?}"
    );
}

/// A window's scale factor changes with its logical size untouched, as when
/// a window moves to another monitor: the next geometry read carries the new
/// factor into the draw.
#[test]
fn scale_factor_change_without_resize_reaches_the_next_draw() {
    use slint::platform::WindowEvent;
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::{Arc, Mutex};

    let mut controller = AppController::new();
    open_fixture_tab(&mut controller, "scale_factor_change", "mantis-512", 3);

    common::init_window_backend();
    let app = AppWindow::new().unwrap();
    app.window().set_size(slint::PhysicalSize::new(1200, 760));
    app.global::<Shell>().set_project_loaded(true);
    let controller = Arc::new(Mutex::new(controller));
    let _installed = focusforge_gui::bridge::install(
        &app,
        controller.clone(),
        common::empty_canvas(),
        Rc::new(RefCell::new(None)),
    );
    slint::platform::update_timers_and_animations();
    app.global::<Shell>().invoke_canvas_resized();
    {
        let mut controller = controller.lock().unwrap();
        controller.fit();
        controller.zoom_out();
    }
    let before = controller
        .lock()
        .unwrap()
        .frame_draw()
        .expect("a loaded project draws");
    assert!(
        before.step.get() >= 2,
        "the zoomed-out view decimates at factor 1 (step {})",
        before.step
    );
    let width = app.get_canvas_pane_left_width();

    app.window()
        .dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor: 2.0 });
    slint::platform::update_timers_and_animations();
    app.global::<Shell>().invoke_canvas_resized();

    assert_eq!(app.get_canvas_pane_left_width(), width);
    let after = controller.lock().unwrap().frame_draw().unwrap();
    assert_eq!(after.step.get(), (before.step.get() / 2).max(1));
    assert_eq!(after.src, before.src);
}

/// Float values around both ends of the 16-bit range and its rounding points.
const RAW_VALUES: [f32; 13] = [
    -9000.5, -0.25, 0.0, 0.49, 0.5, 1.5, 123.4, 40_000.5, 65_534.5, 65_535.0, 65_535.5, 80_000.0,
    1.0e9,
];

fn raw_samples(seed: usize) -> Vec<f32> {
    (0..(RAW_W * RAW_H * 3) as usize)
        .map(|i| RAW_VALUES[(i * seed + seed) % RAW_VALUES.len()])
        .collect()
}

/// `stored` (the whole plane, three samples a pixel) clipped to 16 bits and
/// decimated at `step`.
fn clipped_at(stored: &[f32], step: u32) -> Vec<u16> {
    use focusforge_core::tile::Sample;
    let mut out = Vec::new();
    for y in (0..RAW_H).step_by(step as usize) {
        for x in (0..RAW_W).step_by(step as usize) {
            let at = ((y * RAW_W + x) * 3) as usize;
            out.extend(stored[at..at + 3].iter().map(|&v| u16::narrow(v)));
        }
    }
    out
}

#[test]
fn raw_project_display_clips_once() {
    use focusforge_core::tile::Sample;
    use focusforge_gui::canvas::PaneReader;
    use focusforge_gui::gpu_canvas::CanvasRenderer;
    use focusforge_gui::viewport::PaneDraw;

    let dir = common::tree("raw_project_display_clips_once");
    let path = dir.join("composite.tif");
    let stored = raw_samples(7);
    write_float_composite(&path, &stored);

    // Unedited texels: the composite pane's read narrows the stored floats.
    let stack = TiffStack::open_staged(&path).expect("a float staged composite opens");
    for step in [1u32, 2] {
        let expected = clipped_at(&stored, step);
        let mut shown = vec![0u16; expected.len()];
        stack
            .read_step_into(RAW_WHOLE, NonZeroU32::new(step).unwrap(), &mut shown)
            .unwrap();
        assert_eq!(shown, expected, "step {step}");
    }

    // Edited texels: f32 resident tiles narrow the same way over the composite.
    let region = Rect::new(5, 3, 20, 11);
    let edited = raw_samples(11);
    let installed: Vec<f32> = (region.y..region.y + region.height)
        .flat_map(|y| {
            let start = ((y * RAW_W + region.x) * 3) as usize;
            edited[start..start + region.width as usize * 3].to_vec()
        })
        .collect();
    let mut tiles = ResidentTiles::new(16, RAW_W, RAW_H, 3);
    tiles.install(region, &installed);
    for step in [1u32, 2] {
        let mut shown = clipped_at(&stored, step);
        let nz = NonZeroU32::new(step).unwrap();
        overlay_edited(&mut shown, RAW_WHOLE, nz, 3, &tiles, None);
        let out_w = RAW_W.div_ceil(step);
        for (t, pixel) in shown.chunks_exact(3).enumerate() {
            let (x, y) = ((t as u32 % out_w) * step, (t as u32 / out_w) * step);
            let plane = if contains(region, x, y) {
                &edited
            } else {
                &stored
            };
            let at = ((y * RAW_W + x) * 3) as usize;
            let expected: Vec<u16> = plane[at..at + 3].iter().map(|&v| u16::narrow(v)).collect();
            assert_eq!(pixel, expected.as_slice(), "step {step} ({x}, {y})");
        }
    }

    // The renderer opens the float file and hands the same narrowed samples
    // to the upload.
    let Some(shared) = focusforge_gpu::device::shared_device_or_skip() else {
        return;
    };
    let mut renderer = CanvasRenderer::new();
    renderer.attach_device(shared.device().clone(), shared.queue().clone());
    renderer.set_planes(&path, None).unwrap();
    let draw = PaneDraw {
        src: (0, 0, RAW_W, RAW_H),
        dst: (0.0, 0.0, RAW_W as f32, RAW_H as f32),
        crop: (0.0, 0.0, RAW_W as f32, RAW_H as f32),
        pixelated: true,
        step: NonZeroU32::MIN,
    };
    let job = renderer
        .request_planes(&draw, None, None)
        .expect("the float composite needs a read");
    let mut shown = vec![0u16; (RAW_W * RAW_H * 3) as usize];
    job.reader
        .read_step_into(RAW_WHOLE, job.draw.step, &mut shown)
        .expect("the renderer's reader reads the float composite");
    assert_eq!(shown, clipped_at(&stored, 1));
}

/// A 16-bit TIFF export of `files`' composite, the oracle every display site
/// of a RAW document must match.
fn export_oracle(files: &common::RawFiles) -> TiffStack {
    export_oracle_of(files, vec![], "export.tif")
}

/// A 16-bit TIFF export named `file` of `files`' composite under `ops`.
fn export_oracle_of(
    files: &common::RawFiles,
    ops: Vec<focusforge_core::project::Op>,
    file: &str,
) -> TiffStack {
    export_oracle_at(files, ops, file, job::RawPrecision::default())
}

/// [`export_oracle_of`] with the RAW frames developed at `precision`.
fn export_oracle_at(
    files: &common::RawFiles,
    ops: Vec<focusforge_core::project::Op>,
    file: &str,
    precision: job::RawPrecision,
) -> TiffStack {
    use focusforge_core::project::{
        self,
        export::{ExportOptions, MetadataOptions},
    };

    let out = files.dir.join(file);
    let metadata = MetadataOptions {
        exif: false,
        icc: false,
        xmp: false,
        iptc: false,
    };
    let pending = project::PendingState {
        raw_precision: precision,
        ..common::raw_pending(files, ops)
    };
    project::export_pending(
        &pending,
        None,
        &out,
        &ExportOptions::default(),
        &metadata,
        None,
    )
    .expect("the pending composite exports");
    TiffStack::open_files(&[out]).expect("the export opens")
}

fn oracle_read(oracle: &TiffStack, rect: Rect, step: u32) -> Vec<u16> {
    let step = NonZeroU32::new(step).unwrap();
    let len = (rect.width.div_ceil(step.get()) * rect.height.div_ceil(step.get()) * 3) as usize;
    let mut out = vec![0u16; len];
    oracle.read_tile_step_into(0, rect, step, &mut out).unwrap();
    out
}

#[test]
fn raw_composite_pane_clips_like_export() {
    use focusforge_core::io::raw::highlight_clip;
    use focusforge_core::tile::Sample;
    use focusforge_gui::canvas::{ClippedComposite, PaneReader};
    use focusforge_gui::gpu_canvas::CanvasRenderer;
    use focusforge_gui::overlay::render_thumbnail_from_frame;
    use focusforge_gui::viewport::PaneDraw;
    use std::sync::Arc;

    let files = common::raw_files("raw_composite_pane_clips_like_export");
    let oracle = export_oracle(&files);
    let sub = Rect::new(5, 3, 20, 11);

    let plain: Vec<u16> = files.stored.iter().map(|&v| u16::narrow(v)).collect();
    assert_ne!(
        oracle_read(&oracle, RAW_WHOLE, 1),
        plain,
        "(a) the export differs from the per-sample clamp"
    );

    let composite =
        Arc::new(TiffStack::open_staged(&files.composite).expect("the composite opens"));
    let clip = highlight_clip(&files.sources[0], &[])
        .unwrap()
        .expect("a colour RAW source has a clip");
    let reader = ClippedComposite::new(composite.clone(), clip.clone());
    for (rect, step) in [(RAW_WHOLE, 1u32), (sub, 2)] {
        let expected = oracle_read(&oracle, rect, step);
        let mut shown = vec![0u16; expected.len()];
        reader
            .read_step_into(rect, NonZeroU32::new(step).unwrap(), &mut shown)
            .unwrap();
        assert_eq!(shown, expected, "(b) pane read, step {step}");
    }

    // (c) Edited texels narrow through the clip over the sealed composite.
    let edited: Vec<f32> = files.stored.iter().rev().copied().collect();
    let region = Rect::new(6, 4, 18, 10);
    let installed: Vec<f32> = (region.y..region.y + region.height)
        .flat_map(|y| {
            let start = ((y * RAW_W + region.x) * 3) as usize;
            edited[start..start + region.width as usize * 3].to_vec()
        })
        .collect();
    let mut tiles = ResidentTiles::new(16, RAW_W, RAW_H, 3);
    tiles.install(region, &installed);
    let mut clip_matters = false;
    for step in [1u32, 2] {
        let mut shown = oracle_read(&oracle, RAW_WHOLE, step);
        overlay_edited(
            &mut shown,
            RAW_WHOLE,
            NonZeroU32::new(step).unwrap(),
            3,
            &tiles,
            Some(&clip),
        );
        let out_w = RAW_W.div_ceil(step);
        let sealed = oracle_read(&oracle, RAW_WHOLE, step);
        for (t, pixel) in shown.chunks_exact(3).enumerate() {
            let (x, y) = ((t as u32 % out_w) * step, (t as u32 / out_w) * step);
            let expected = if contains(region, x, y) {
                let at = ((y * RAW_W + x) * 3) as usize;
                let rgb = [edited[at], edited[at + 1], edited[at + 2]];
                clip_matters |= clip.narrow(rgb) != rgb.map(u16::narrow);
                clip.narrow(rgb).to_vec()
            } else {
                sealed[t * 3..t * 3 + 3].to_vec()
            };
            assert_eq!(
                pixel,
                expected.as_slice(),
                "(c) overlay, step {step} ({x}, {y})"
            );
        }
    }
    assert!(clip_matters, "(c) the clip changes an edited texel");

    // (d) The held composite's thumbnail is the export's.
    let from_export = render_thumbnail_from_frame(&files.dir.join("export.tif"), None)
        .expect("the export has a thumbnail");
    assert_ne!(
        render_thumbnail_from_frame(&files.composite, None),
        Some(from_export.clone()),
        "(d) the thumbnail without a clip differs from the export's"
    );
    assert_eq!(
        render_thumbnail_from_frame(&files.composite, Some((&files.sources[0], &[]))),
        Some(from_export),
        "(d) thumbnail"
    );

    // (e) The renderer's job reader after set_planes + set_clip_source.
    let Some(shared) = focusforge_gpu::device::shared_device_or_skip() else {
        return;
    };
    let mut renderer = CanvasRenderer::new();
    renderer.attach_device(shared.device().clone(), shared.queue().clone());
    renderer.set_planes(&files.composite, None).unwrap();
    let draw = PaneDraw {
        src: (0, 0, RAW_W, RAW_H),
        dst: (0.0, 0.0, RAW_W as f32, RAW_H as f32),
        crop: (0.0, 0.0, RAW_W as f32, RAW_H as f32),
        pixelated: true,
        step: NonZeroU32::MIN,
    };
    let job_read = |renderer: &mut CanvasRenderer| {
        let job = renderer
            .request_planes(&draw, None, None)
            .expect("the float composite needs a read");
        let mut shown = vec![0u16; (RAW_W * RAW_H * 3) as usize];
        job.reader
            .read_step_into(RAW_WHOLE, job.draw.step, &mut shown)
            .expect("the renderer's reader reads the composite");
        shown
    };
    renderer.set_clip_source(Some((&files.sources[0], &[])));
    assert_eq!(
        job_read(&mut renderer),
        oracle_read(&oracle, RAW_WHOLE, 1),
        "(e) RAW first frame"
    );
    renderer.set_clip_source(Some((&files.composite, &[])));
    assert_eq!(job_read(&mut renderer), plain, "(e) .tif first frame");
}

/// A RAW document whose frames hold a saturated patch, and the 16-bit export
/// of a full-opacity Normal stroke from its first frame over the patch.
struct PatchDocument {
    files: common::RawFiles,
    stroke: TiffStack,
    spec: focusforge_core::retouch::preview::BrushPreviewSpec,
}

const STROKE_CENTRE: (u32, u32) = (18, 12);
const STROKE_RADIUS: f32 = 9.0;

fn patch_document(name: &str) -> PatchDocument {
    use focusforge_core::project::{BrushMode, Op, Point};
    use focusforge_core::retouch::preview::BrushPreviewSpec;

    let patch = Rect::new(14, 8, 8, 8);
    let files = common::raw_files_with_patch(name, Some(patch));
    let centre = Point {
        x: STROKE_CENTRE.0 as i32,
        y: STROKE_CENTRE.1 as i32,
    };
    let stroke = export_oracle_of(
        &files,
        vec![Op::frame_stroke(0, vec![centre], STROKE_RADIUS, 0.0)],
        "stroke.tif",
    );
    let spec = BrushPreviewSpec {
        centre,
        radius: STROKE_RADIUS,
        softness: 0.0,
        mode: BrushMode::Normal,
        opacity: 1.0,
    };
    PatchDocument {
        files,
        stroke,
        spec,
    }
}

/// Whether the stroke's mask is full at pixel `(x, y)`, a margin inside the
/// disc's edge.
fn in_stroke_core(x: u32, y: u32) -> bool {
    let (dx, dy) = (
        x as f32 - STROKE_CENTRE.0 as f32,
        y as f32 - STROKE_CENTRE.1 as f32,
    );
    (dx * dx + dy * dy).sqrt() <= STROKE_RADIUS - 1.5
}

fn whole_draw(step: u32) -> focusforge_gui::viewport::PaneDraw {
    focusforge_gui::viewport::PaneDraw {
        src: (0, 0, RAW_W, RAW_H),
        dst: (0.0, 0.0, RAW_W as f32, RAW_H as f32),
        crop: (0.0, 0.0, RAW_W as f32, RAW_H as f32),
        pixelated: true,
        step: NonZeroU32::new(step).unwrap(),
    }
}

/// A renderer holding the document's first frame and composite, read through
/// the document's clip.
fn patch_renderer(
    shared: &focusforge_gpu::device::SharedDevice,
    doc: &PatchDocument,
) -> focusforge_gui::gpu_canvas::CanvasRenderer {
    let mut renderer = focusforge_gui::gpu_canvas::CanvasRenderer::new();
    renderer.attach_device(shared.device().clone(), shared.queue().clone());
    renderer
        .set_frame(&doc.files.sources[0], None, job::host_budget())
        .expect("the first frame opens");
    renderer
        .set_planes(&doc.files.composite, None)
        .expect("the composite opens");
    renderer.set_clip_source(Some((&doc.files.sources[0], &[])));
    renderer
}

/// Asserts that every sample of the whole-image lattice of `step` in the
/// stroke's full-mask core equals the stroke's export there.
fn assert_core_matches_stroke(doc: &PatchDocument, samples: &[u16], step: u32, label: &str) {
    let expected = oracle_read(&doc.stroke, RAW_WHOLE, step);
    let columns = RAW_W.div_ceil(step);
    let mut checked = 0;
    for (t, (shown, want)) in samples
        .chunks_exact(3)
        .zip(expected.chunks_exact(3))
        .enumerate()
    {
        let (x, y) = ((t as u32 % columns) * step, (t as u32 / columns) * step);
        if in_stroke_core(x, y) {
            checked += 1;
            assert_eq!(shown, want, "{label}: pixel ({x}, {y})");
        }
    }
    assert!(checked > 0, "{label}: the core holds a sample");
}

/// The frame pane of a RAW project reads each frame at the project's develop
/// precision: a stroke that covers the frame exports the frame's develop, and
/// the pane shows those samples at either precision, before and after the
/// precision changes under the open frame.
#[test]
fn raw_frame_pane_reads_the_project_develop_precision() {
    use focusforge_core::project::{Op, Point};
    use job::RawPrecision::{F16, F32};

    let Some(shared) = focusforge_gpu::device::shared_device_or_skip() else {
        return;
    };
    let files = common::raw_files("raw_frame_pane_reads_the_project_develop_precision");
    let stroke = vec![Op::frame_stroke(
        0,
        vec![Point { x: 18, y: 12 }],
        200.0,
        0.0,
    )];
    let develop = |precision, file| {
        let oracle = export_oracle_at(&files, stroke.clone(), file, precision);
        oracle_read(&oracle, RAW_WHOLE, 1)
    };
    let (half, full) = (develop(F16, "f16.tif"), develop(F32, "f32.tif"));
    assert_ne!(half, full, "the two precisions develop differently");

    let mut renderer = focusforge_gui::gpu_canvas::CanvasRenderer::new();
    renderer.attach_device(shared.device().clone(), shared.queue().clone());
    // The frame reads through the document's highlight clip only once a
    // composite is open, as the export narrows it.
    renderer
        .set_planes(&files.composite, None)
        .expect("the composite opens");
    renderer.set_clip_source(Some((&files.sources[0], &[])));
    let mut shown = |precision| {
        renderer.set_frame_precision(precision);
        renderer
            .set_frame(&files.sources[0], None, job::host_budget())
            .expect("the first frame opens");
        let pane = renderer
            .request_frame(&whole_draw(1))
            .expect("the frame needs a read");
        job_samples(&pane)
    };
    assert_eq!(shown(F32), full, "an f32 project's frame pane");
    assert_eq!(
        shown(F16),
        half,
        "the pane reopens at f16 for an f16 project"
    );
    assert_eq!(shown(F32), full, "and at f32 again");

    renderer.set_frame_precision(F16);
    assert_eq!(
        renderer.frame_path(),
        None,
        "a precision change drops the open frame"
    );
}

#[test]
fn raw_frame_pane_matches_the_stroke_on_a_clipped_highlight() {
    let Some(shared) = focusforge_gpu::device::shared_device_or_skip() else {
        return;
    };
    let doc = patch_document("raw_frame_pane_matches_the_stroke_on_a_clipped_highlight");
    let mut renderer = patch_renderer(shared, &doc);
    let job = renderer
        .request_frame(&whole_draw(1))
        .expect("the frame needs a read");
    let shown = job_samples(&job);
    let at_patch = ((STROKE_CENTRE.1 * RAW_W + STROKE_CENTRE.0) * 3) as usize;
    assert_eq!(
        oracle_read(&doc.stroke, RAW_WHOLE, 1)[at_patch..at_patch + 3],
        [u16::MAX; 3],
        "the stroke paints the saturated patch white"
    );
    assert_core_matches_stroke(&doc, &shown, 1, "frame pane");

    // The patch spans columns 14..22 and rows 8..16: its outermost ring and
    // the ring around it hold the demosaiced edge, neutral wherever a
    // camera channel is at or above 0.95 of saturation.
    use focusforge_core::algorithm::{ReadBuf, ReadReq, TileReader};
    let stack = focusforge_core::io::RawStack::open_files(&doc.files.sources).unwrap();
    let mut frame = vec![0f32; (RAW_W * RAW_H * 3) as usize];
    stack
        .read(
            ReadReq::plain(0, RAW_WHOLE).gained(focusforge_core::equalize::UNIT_GAIN),
            ReadBuf::F32(&mut frame),
        )
        .unwrap();
    let look = focusforge_core::io::raw::dng_colour(&doc.files.sources[0])
        .unwrap()
        .look;
    let mut neutral = 0;
    for y in 7..17u32 {
        for x in 13..23u32 {
            let at = ((y * RAW_W + x) * 3) as usize;
            let camera = look.inverse(std::array::from_fn(|c| f64::from(frame[at + c]) / 65535.0));
            if camera.into_iter().fold(f64::MIN, f64::max) >= 0.95 {
                neutral += 1;
                let [r, g, b] = [shown[at], shown[at + 1], shown[at + 2]];
                assert!(
                    r.abs_diff(g) <= 1 && g.abs_diff(b) <= 1,
                    "({x}, {y}): {r} {g} {b}"
                );
            }
        }
    }
    assert!(neutral > 36, "only {neutral} saturated pixels checked");
}

#[test]
fn raw_brush_preview_frame_half_equals_the_stroke_render() {
    use focusforge_gui::gpu_canvas::PreviewTier;

    let Some(shared) = focusforge_gpu::device::shared_device_or_skip() else {
        return;
    };
    let doc = patch_document("raw_brush_preview_frame_half_equals_the_stroke_render");

    // The exact tier: both panes at step 1.
    let mut renderer = patch_renderer(shared, &doc);
    let draw = whole_draw(1);
    let job = renderer.request_frame(&draw).expect("frame job");
    assert!(
        renderer
            .publish_edited(&job, &mut job_samples(&job), &[], &[], None)
            .is_some()
    );
    let job = renderer.request_planes(&draw, None, None).expect("job");
    assert!(
        renderer
            .publish_edited(&job, &mut job_samples(&job), &[], &[], None)
            .is_some()
    );
    let grids = renderer.brush_preview_grids(&doc.spec).expect("answers");
    assert_eq!(grids.tier, PreviewTier::Exact);
    assert_core_matches_stroke(&doc, grids.source.samples, 1, "exact tier");

    // The backdrop tier: both backdrops at step 2.
    let mut renderer = patch_renderer(shared, &doc);
    let draw = whole_draw(2);
    let job = renderer.request_frame_backdrop(&draw).expect("frame job");
    assert!(
        renderer
            .publish_edited(&job, &mut job_samples(&job), &[], &[], None)
            .is_some()
    );
    let job = renderer
        .request_plane_backdrop(&draw, None, None)
        .expect("job");
    assert!(
        renderer
            .publish_edited(&job, &mut job_samples(&job), &[], &[], None)
            .is_some()
    );
    let grids = renderer.brush_preview_grids(&doc.spec).expect("answers");
    assert_eq!(grids.tier, PreviewTier::Backdrop);
    assert_core_matches_stroke(&doc, grids.source.samples, 2, "backdrop tier");
}

#[test]
fn raw_clip_change_resets_the_frame_pane() {
    use focusforge_gui::gpu_canvas::CanvasRenderer;

    let Some(shared) = focusforge_gpu::device::shared_device_or_skip() else {
        return;
    };
    let doc = patch_document("raw_clip_change_resets_the_frame_pane");
    let mut renderer = patch_renderer(shared, &doc);
    // The exact panes and the backdrops, the frame's only when `frame`.
    let publish_all = |renderer: &mut CanvasRenderer, frame: bool| {
        let exact = whole_draw(1);
        let backdrop = whole_draw(2);
        let jobs = [
            frame.then(|| renderer.request_frame(&exact)).flatten(),
            renderer.request_planes(&exact, None, None),
            frame
                .then(|| renderer.request_frame_backdrop(&backdrop))
                .flatten(),
            renderer.request_plane_backdrop(&backdrop, None, None),
        ];
        for job in jobs.into_iter().flatten() {
            assert!(
                renderer
                    .publish_edited(&job, &mut job_samples(&job), &[], &[], None)
                    .is_some()
            );
        }
    };

    publish_all(&mut renderer, true);
    assert!(renderer.brush_preview_grids(&doc.spec).is_some());
    renderer.set_clip_source(Some((&doc.files.sources[0], &[])));
    assert!(
        renderer.brush_preview_grids(&doc.spec).is_some(),
        "an unchanged source keeps the panes"
    );

    // A draw the published pane does not already hold, so a job is issued.
    let stale = renderer.request_frame(&whole_draw(2)).expect("frame job");
    let under_clip = job_samples(&stale);
    renderer.set_clip_source(None);
    assert!(
        renderer
            .publish_edited(&stale, &mut under_clip.to_vec(), &[], &[], None)
            .is_none(),
        "a job issued under the old clip is refused"
    );
    publish_all(&mut renderer, false);
    assert!(
        renderer.brush_preview_grids(&doc.spec).is_none(),
        "both frame textures are empty after the clip changed"
    );

    // Without a clip the frame job reads what the frame source reads.
    let mut frame = FrameSource::default();
    frame
        .set(&doc.files.sources[0], None, job::host_budget())
        .expect("the frame opens");
    for step in [1u32, 2] {
        let job = renderer
            .request_frame(&whole_draw(step))
            .expect("frame job");
        let mut plain = vec![0u16; job_samples(&job).len()];
        frame
            .read_into(RAW_WHOLE, job.draw.step, &mut plain)
            .expect("the frame source reads");
        assert_eq!(job_samples(&job), plain, "no clip, step {step}");
        if step == 2 {
            assert_ne!(under_clip, plain, "the clip changes the frame's read");
        }
    }
}

/// The `Image` elements below the element `id` of the main window.
fn images_in(app: &AppWindow, id: &str) -> Vec<(f32, f32)> {
    ElementQuery::from_root(app)
        .match_id(format!("FFCanvas::{id}"))
        .find_first()
        .unwrap_or_else(|| panic!("no element FFCanvas::{id}"))
        .query_descendants()
        .match_type_name("Image")
        .find_all()
        .iter()
        .map(|image| (image.size().width, image.size().height))
        .collect()
}

#[test]
fn checkpoint_source_cursor_draws_no_centre_image() {
    common::init_window_backend();
    let app = AppWindow::new().unwrap();
    app.window().set_size(slint::PhysicalSize::new(1440, 900));
    app.global::<Shell>().set_project_loaded(true);
    app.global::<Shell>().set_mode("editor".into());
    app.global::<Shell>().set_cursor_visible(true);
    let pane = ElementQuery::from_root(&app)
        .match_id("FFCanvas::pane-left")
        .find_first()
        .expect("the left pane");
    let size = pane.size();
    app.global::<Shell>().set_cursor_frame_x(40.0);
    app.global::<Shell>().set_cursor_frame_y(size.height / 2.0);
    app.global::<Shell>().set_cursor_composite_x(40.0);
    app.global::<Shell>()
        .set_cursor_composite_y(size.height / 2.0);

    let pipette = (20.0, 20.0);
    for extent in [24.0, 104.0] {
        app.global::<Shell>().set_cursor_extent(extent);
        for id in ["brush-cursor-left", "brush-cursor-right"] {
            for checkpoint in [false, true] {
                app.global::<Shell>()
                    .set_cursor_checkpoint_source(checkpoint);
                app.global::<Shell>().set_cursor_picking(false);
                assert!(
                    images_in(&app, id).is_empty(),
                    "{id} at {extent}, checkpoint source {checkpoint}: no image at the centre"
                );
                app.global::<Shell>().set_cursor_picking(true);
                assert_eq!(
                    images_in(&app, id),
                    [pipette],
                    "{id} at {extent}, checkpoint source {checkpoint}: the pipette only"
                );
            }
        }
    }
}

/// The left pane's label pill in the main window: its width and the sizes of
/// the `Image` and square `Rectangle` children it draws ahead of the text.
struct LabelParts {
    width: f32,
    /// The width the label's text element is given.
    text_width: f32,
    icons: Vec<f32>,
    squares: Vec<f32>,
}

fn left_label(app: &AppWindow) -> LabelParts {
    let pane = ElementQuery::from_root(app)
        .match_id("FFCanvas::pane-left")
        .find_first()
        .expect("the left pane");
    let label = pane
        .query_descendants()
        .match_type_name("FFPaneLabel")
        .find_first()
        .expect("the pane label");
    let sides = |kind: &str| -> Vec<f32> {
        label
            .query_descendants()
            .match_type_name(kind)
            .find_all()
            .iter()
            .map(|child| child.size())
            .filter(|size| size.width == size.height)
            .map(|size| size.width)
            .collect()
    };
    LabelParts {
        width: label.size().width,
        text_width: label
            .query_descendants()
            .match_id("FFPaneLabel::label-text")
            .find_first()
            .expect("the label's text")
            .size()
            .width,
        icons: sides("Image"),
        squares: sides("Rectangle"),
    }
}

fn label_app() -> AppWindow {
    common::init_window_backend();
    let app = AppWindow::new().unwrap();
    app.window().set_size(slint::PhysicalSize::new(1440, 900));
    app.global::<Shell>().set_project_loaded(true);
    app.global::<Shell>().set_mode("editor".into());
    app
}

#[test]
fn checkpoint_source_view_label_stays_within_300px_with_the_icon() {
    let app = label_app();
    let colour = slint::Color::from_rgb_u8(200, 120, 40);
    app.global::<Shell>().set_frame_label_icon(true);
    app.global::<Shell>().set_frame_label_icon_color(colour);

    app.global::<Shell>()
        .set_frame_label("Checkpoint \u{b7} Focus map 14:51:07".into());
    let short = left_label(&app);
    assert_eq!(short.icons, [14.0], "the layers icon is shown");
    assert!(short.squares.is_empty(), "no colour square beside the icon");
    assert!(
        (22.0..300.0).contains(&short.width),
        "a short label hugs its text: {}",
        short.width
    );

    app.global::<Shell>().set_frame_label(
        "Checkpoint \u{b7} A very long retouch name \u{b7} Detail 14:32:10 \u{b7} 12 strokes \
         and then some more text to be sure it overflows"
            .into(),
    );
    let long = left_label(&app);
    assert_eq!(long.width, 300.0, "a long label stops at 300 px and elides");
}

#[test]
fn checkpoint_source_view_label_frame_square_and_width_rule() {
    let app = label_app();
    let colour = slint::Color::from_rgb_u8(200, 120, 40);

    // A frame label: the file name cut to 16 characters, a round colour dot
    // in the icon's slot.
    let name = truncate_pane_label("20260829-IMG_9800-a-very-long-name.tif");
    assert_eq!(name.chars().count(), 16);
    app.global::<Shell>().set_frame_label(name.into());
    app.global::<Shell>().set_frame_label_swatch(true);
    app.global::<Shell>().set_frame_label_icon_color(colour);
    let square = left_label(&app);
    assert_eq!(square.squares, [8.0], "an 8 px colour dot");
    assert!(square.icons.is_empty(), "no icon for a frame");
    assert_eq!(
        square.width - square.text_width,
        11.0 + 8.0 + 6.0 + 11.0,
        "padding, 8 px dot and 6 px gap around the text"
    );
    assert!(square.width < 300.0, "{}", square.width);

    // Without a mark the label is its text and the padding.
    app.global::<Shell>().set_frame_label_swatch(false);
    let plain = left_label(&app);
    assert!(plain.icons.is_empty() && plain.squares.is_empty());
    assert_eq!(plain.width - plain.text_width, 22.0, "padding only");

    // The 300 px cap holds for every form of the label.
    app.global::<Shell>().set_frame_label("a".repeat(80).into());
    assert_eq!(
        left_label(&app).width,
        300.0,
        "a plain label stops at 300 px"
    );
}

#[test]
fn checkpoint_source_view_unreadable_scratch_render_is_refused_as_a_checkpoint() {
    use focusforge_gui::FramePane;

    let dir = common::tree("csv_unreadable_scratch");
    let junk = dir.join("0-0.tif");
    fs::write(&junk, b"not a tiff").unwrap();
    let mut canvas = focusforge_gui::bridge::Canvas::default();
    let label = "Checkpoint \u{b7} Focus map 14:51:07";
    canvas.show_frame_pane(Some(FramePane::Checkpoint(junk.clone())), label);
    assert_eq!(
        canvas.frame_refusal(),
        [Text::new(TextKey::PaneCheckpointNamed), Text::plain(label)].as_slice()
    );
    canvas.show_frame_pane(Some(FramePane::Checkpoint(junk)), label);
    assert_eq!(
        canvas.frame_refusal().len(),
        2,
        "a repaint keeps the refusal"
    );
    canvas.show_frame_pane(Some(FramePane::Rendering), label);
    assert!(canvas.frame_refusal().is_empty(), "rendering shows nothing");
    canvas.show_frame_pane(Some(FramePane::Refused), label);
    assert_eq!(
        canvas.frame_refusal(),
        [Text::new(TextKey::PaneCheckpointNamed), Text::plain(label)].as_slice(),
        "a failed render is refused under the same name"
    );
}

#[test]
fn checkpoint_source_view_opens_a_float_composite() {
    use focusforge_gui::FramePane;

    let dir = common::tree("csv_float_composite");
    let composite = dir.join("composite.tif");
    let samples = vec![0.25f32; (common::RAW_W * common::RAW_H * 3) as usize];
    common::write_float_composite(&composite, &samples);
    let mut canvas = focusforge_gui::bridge::Canvas::default();
    canvas.show_frame_pane(Some(FramePane::Checkpoint(composite)), "Focus map");
    assert!(
        canvas.frame_refusal().is_empty(),
        "a RAW fuse's composite is float and shows as any result does"
    );
}

/// One repaint's view of the composite ring: whether a preview layer is on the
/// cursor, and whether the Composite's retained samples at the press point
/// differ from the pre-stroke ones.
struct RingFrame {
    label: String,
    layer: bool,
    painted: bool,
}

#[test]
fn brush_preview_hands_over_to_the_painted_stroke_without_a_gap() {
    use focusforge_gui::bridge::{publish_completed, repaint};
    use focusforge_gui::input_map::{Button, Modifiers, PointerKind};
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::{Arc, Mutex};

    let Some(shared) = focusforge_gpu::device::shared_device_or_skip() else {
        return;
    };
    common::init_window_backend();
    let app = AppWindow::new().unwrap();
    app.window().set_size(slint::PhysicalSize::new(1440, 900));
    let pane = |x| PaneRect {
        x,
        y: 0.0,
        width: 512.0,
        height: 512.0,
        scale_factor: 1.0,
    };
    let (left, right) = (pane(0.0), pane(520.0));

    let mut opened = common::scratch_controller("brush_preview_handover");
    open_fixture_tab(&mut opened, "brush_preview_handover", "mantis-512", 2);
    assert!(opened.start_fuse());
    common::settle_all(&mut opened);
    opened.set_pane_geometry(left, right);
    common::enter_editor(&mut opened);
    opened.toggle_brush_preview();
    opened.select_frame(1);
    // The window's own polls would keep the canvas alive in a timer past the
    // test's thread.
    opened.take_session_started();
    opened.take_render_started();
    opened.take_origin_started();
    opened.take_thumbnails_started();
    let controller = Arc::new(Mutex::new(opened));
    let canvas = common::empty_canvas();
    canvas
        .borrow_mut()
        .attach_device(shared.device().clone(), shared.queue().clone());
    // The installed window keeps its own handle on the canvas until the
    // thread's statics are torn down, too late to release the device's
    // resources.
    struct Detach(std::rc::Rc<RefCell<focusforge_gui::bridge::Canvas>>);
    impl Drop for Detach {
        fn drop(&mut self) {
            self.0.borrow_mut().detach_device();
        }
    }
    let _detach = Detach(canvas.clone());
    let _installed = focusforge_gui::bridge::install(
        &app,
        controller.clone(),
        canvas.clone(),
        Rc::new(RefCell::new(None)),
    );

    let frames = RefCell::new(Vec::<RingFrame>::new());
    let press_at = RefCell::new(None);
    let before = RefCell::new(None::<Vec<u16>>);
    let observe = |label: &str| {
        let layer = app.global::<Shell>().get_cursor_preview().size().width > 0;
        let sample = press_at.borrow().and_then(|(spec, x, y)| {
            let canvas = canvas.borrow();
            let grids = canvas.renderer()?.brush_preview_grids(&spec)?;
            Some(grids.result.nearest(x, y)?.to_vec())
        });
        let painted = match (&*before.borrow(), sample) {
            (Some(was), Some(now)) => *was != now,
            _ => false,
        };
        frames.borrow_mut().push(RingFrame {
            label: label.to_string(),
            layer,
            painted,
        });
    };
    // One repaint, then every publish its reads lead to, each observed.
    let show = |label: &str| {
        repaint(&app, &controller, &canvas);
        observe(&format!("{label}: repaint"));
        let start = Instant::now();
        while !canvas.borrow().exact_idle() {
            assert!(
                start.elapsed() < Duration::from_secs(60),
                "{label}: the reads did not publish"
            );
            std::thread::sleep(Duration::from_millis(5));
            publish_completed(&app, &controller, &canvas);
            observe(&format!("{label}: publish"));
        }
    };
    // Installs what the region-render worker rendered.
    let install = || {
        common::settle_region_renders(&mut controller.lock().unwrap());
    };
    let pointer = |kind, x: f32, y: f32| {
        controller
            .lock()
            .unwrap()
            .pointer(kind, Button::Left, x, y, Modifiers::NONE);
    };

    let spot = (right.x + 256.3, 256.7);
    pointer(PointerKind::Move, spot.0, spot.1);
    for round in 0..4 {
        show(&format!("hover {round}"));
    }
    assert!(
        frames.borrow().last().unwrap().layer,
        "the hover shows the preview layer: {:?}",
        frames.borrow().iter().map(|f| &f.label).collect::<Vec<_>>()
    );

    let spec = controller
        .lock()
        .unwrap()
        .brush_preview_spec()
        .expect("the hover previews");
    let (x, y) = (spec.centre.x as u32, spec.centre.y as u32);
    *press_at.borrow_mut() = Some((spec, x, y));
    *before.borrow_mut() = canvas
        .borrow()
        .renderer()
        .and_then(|r| r.brush_preview_grids(&spec))
        .and_then(|g| g.result.nearest(x, y).map(<[u16]>::to_vec));
    assert!(
        before.borrow().is_some(),
        "the composite's samples are held"
    );
    frames.borrow_mut().clear();

    pointer(PointerKind::Down, spot.0, spot.1);
    show("press");
    controller
        .lock()
        .unwrap()
        .pointer_moved(spot.0 + 3.7, spot.1 + 2.3);
    show("first move");
    install();
    show("first install");
    controller
        .lock()
        .unwrap()
        .pointer_moved(spot.0 + 9.1, spot.1 + 4.9);
    show("second move");
    install();
    show("second install");

    let stroke = frames.borrow_mut().drain(..).collect::<Vec<_>>();
    for frame in &stroke {
        assert!(
            frame.layer || frame.painted,
            "{}: neither the preview nor the painted stroke is shown",
            frame.label
        );
    }
    assert!(
        stroke.iter().any(|f| f.layer && !f.painted),
        "the preview is held while the stroke is unpainted"
    );
    let first_painted = stroke
        .iter()
        .position(|f| f.painted)
        .expect("the stroke paints the Composite");
    for frame in &stroke[first_painted..] {
        assert!(
            frame.painted && !frame.layer,
            "{}: once painted, the ring shows no layer",
            frame.label
        );
    }

    pointer(PointerKind::Up, spot.0 + 9.1, spot.1 + 4.9);
    install();
    for round in 0..4 {
        show(&format!("released {round}"));
    }
    assert!(
        frames.borrow().last().unwrap().layer,
        "the hover preview is back after the release"
    );
}

// ---------------------------------------------------------------------
// The stage view's tile model is updated in place, not rebuilt per push.
// ---------------------------------------------------------------------

#[test]
fn stage_tiles_are_updated_in_place() {
    use focusforge_core::timing::{enable_trace_accounting, timing_snapshot};
    use slint::Model as _;

    // Timing accounting is process-global, so this runs alone in a child.
    if common::ran_in_child("canvas::stage_tiles_are_updated_in_place") {
        return;
    }
    enable_trace_accounting();
    common::init_window_backend();

    let mut controller = common::tiled_controller("stage_tiles_in_place", 2);
    let pane = PaneRect {
        x: 0.0,
        y: 0.0,
        width: 400.0,
        height: 300.0,
        scale_factor: 1.0,
    };
    controller.set_pane_geometry(pane, pane);
    controller.hold_fuse_after_for_test(Some(1));
    assert!(controller.start_fuse());
    let started = Instant::now();
    while !matches!(
        controller.stage_view(Instant::now()),
        Some(job::StageView::Picture(ref image)) if !image.tiles.is_empty()
    ) {
        assert!(
            started.elapsed() < Duration::from_secs(60),
            "the run never showed tiles"
        );
        std::thread::sleep(Duration::from_millis(5));
    }

    let app = AppWindow::new().expect("the window builds");
    let rows = |app: &AppWindow| {
        app.global::<Shell>()
            .get_stage_tiles()
            .iter()
            .collect::<Vec<_>>()
    };
    let row_updates = || {
        timing_snapshot()
            .expect("trace accounting is enabled")
            .row_updates
    };

    focusforge_gui::bridge::push_stage_view(&app, &controller);
    let model = app.global::<Shell>().get_stage_tiles();
    let landed = rows(&app);
    assert!(!landed.is_empty(), "precondition: the stage view has tiles");

    let before = row_updates();
    focusforge_gui::bridge::push_stage_view(&app, &controller);
    assert!(
        app.global::<Shell>().get_stage_tiles() == model,
        "an unchanged push keeps the tile model"
    );
    assert_eq!(rows(&app), landed);
    assert_eq!(
        row_updates() - before,
        0,
        "an unchanged push updates no row"
    );

    controller.zoom_in();
    let before = row_updates();
    focusforge_gui::bridge::push_stage_view(&app, &controller);
    let zoomed = rows(&app);
    let differing = landed
        .iter()
        .zip(&zoomed)
        .filter(|(old, new)| old != new)
        .count()
        + landed.len().abs_diff(zoomed.len());
    assert!(differing > 0, "precondition: a zoom moves the tiles");
    assert!(
        app.global::<Shell>().get_stage_tiles() == model,
        "a zoom updates the rows of the same model"
    );
    assert_eq!(
        (row_updates() - before) as usize,
        differing,
        "one update per row that differs"
    );
}

// ---------------------------------------------------------------------
// A source-frame switch: the frame pane reads as a cold open does.
// ---------------------------------------------------------------------

/// A draw of the whole `width` x `height` image at `step`.
fn whole_image_draw(width: u32, height: u32, step: u32) -> focusforge_gui::viewport::PaneDraw {
    focusforge_gui::viewport::PaneDraw {
        src: (0, 0, width, height),
        dst: (0.0, 0.0, width as f32, height as f32),
        crop: (0.0, 0.0, width as f32, height as f32),
        pixelated: true,
        step: NonZeroU32::new(step).unwrap(),
    }
}

/// What a `FrameSource` that opened `path` cold under `view` reads for `draw`.
fn cold_frame_read(
    path: &Path,
    view: Option<focusforge_gui::canvas::FrameView>,
    draw: &focusforge_gui::viewport::PaneDraw,
) -> Vec<u16> {
    let mut frame = FrameSource::default();
    frame
        .set(path, view, job::host_budget())
        .expect("the frame opens cold");
    let (columns, rows) = draw.extent();
    let spp = frame.samples_per_pixel().expect("the frame is open") as usize;
    let mut out = vec![0u16; columns as usize * rows as usize * spp];
    let (x, y, width, height) = draw.src;
    let rect = Rect::new(x, y, width, height);
    frame
        .read_into(rect, draw.step, &mut out)
        .expect("the cold frame reads");
    out
}

/// A fused view with a rotated, fractionally shifted transform, a gain other
/// than unity, a non-zero origin and an extent smaller than the 64 x 64
/// mantis frame.
fn rotated_view(shift: f64, gain: u32) -> focusforge_gui::canvas::FrameView {
    focusforge_gui::canvas::FrameView {
        transform: focusforge_core::align::Transform::similarity(1.0, 0.05, shift, -0.75),
        gain,
        origin: (5, 3),
        extent: (48, 40),
    }
}

/// Publishes `renderer`'s frame A at the whole image, exact (every
/// sample) and backdrop (every `coarse`-th), runs `switch` to frame B and asserts that both frame
/// jobs issued afterwards read exactly what `cold` reads for the same draw,
/// differ from A's and publish.
fn assert_switch_reads_as_cold(
    label: &str,
    renderer: &mut focusforge_gui::gpu_canvas::CanvasRenderer,
    size: (u32, u32),
    coarse: u32,
    switch: impl FnOnce(&mut focusforge_gui::gpu_canvas::CanvasRenderer),
    mut cold: impl FnMut(&focusforge_gui::viewport::PaneDraw, bool) -> Vec<u16>,
) {
    let exact = whole_image_draw(size.0, size.1, 1);
    let backdrop = whole_image_draw(size.0, size.1, coarse);
    let request = |renderer: &mut focusforge_gui::gpu_canvas::CanvasRenderer, coarse: bool| {
        if coarse {
            renderer.request_frame_backdrop(&backdrop)
        } else {
            renderer.request_frame(&exact)
        }
    };
    let mut from_a = Vec::new();
    for coarse in [false, true] {
        let job = request(renderer, coarse).expect("frame A's job");
        let samples = job_samples(&job);
        assert!(
            renderer
                .publish_edited(&job, &mut samples.to_vec(), &[], &[], None)
                .is_some(),
            "{label}: A"
        );
        from_a.push(samples);
    }

    switch(renderer);

    for (coarse, from_a) in [false, true].into_iter().zip(&from_a) {
        let what = if coarse { "backdrop" } else { "exact" };
        let job = request(renderer, coarse)
            .unwrap_or_else(|| panic!("{label}, {what}: B is served from A's coverage"));
        let shown = job_samples(&job);
        assert_eq!(
            shown,
            cold(&job.draw, coarse),
            "{label}, {what}: a switched read equals a cold open's"
        );
        assert_ne!(&shown, from_a, "{label}, {what}: B differs from A");
        assert!(
            renderer
                .publish_edited(&job, &mut shown.to_vec(), &[], &[], None)
                .is_some(),
            "{label}, {what}"
        );
    }
}

#[test]
fn frame_switch_shows_the_same_samples_as_a_cold_open() {
    use focusforge_core::equalize::UNIT_GAIN;
    use focusforge_gui::gpu_canvas::CanvasRenderer;

    let Some(shared) = focusforge_gpu::device::shared_device_or_skip() else {
        return;
    };
    let attached = || {
        let mut renderer = CanvasRenderer::new();
        renderer.attach_device(shared.device().clone(), shared.queue().clone());
        renderer
    };
    let frames = [
        common::fixture_frame("mantis-64", 0),
        common::fixture_frame("mantis-64", 1),
    ];

    // Legs (a) and (b): a fused view, then none.
    let views = [
        (
            "rotated, shifted, gained, cropped view",
            Some(rotated_view(1.5, UNIT_GAIN + UNIT_GAIN / 8)),
            Some(rotated_view(2.25, UNIT_GAIN + UNIT_GAIN / 4)),
            (48, 40),
        ),
        ("no view", None, None, (64, 64)),
    ];
    for (label, view_a, view_b, size) in views {
        let mut renderer = attached();
        renderer
            .set_frame(&frames[0], view_a, job::host_budget())
            .expect("frame A opens");
        assert_switch_reads_as_cold(
            label,
            &mut renderer,
            size,
            4,
            |renderer| {
                renderer
                    .set_frame(&frames[1], view_b, job::host_budget())
                    .expect("frame B opens");
            },
            |draw, _| cold_frame_read(&frames[1], view_b, draw),
        );
    }

    // Leg (c): a RAW frame read through the document's highlight clip.
    let doc = patch_document("frame_switch_reads_a_cold_open_through_the_clip");
    let mut renderer = patch_renderer(shared, &doc);
    let mut cold = attached();
    cold.set_frame(&doc.files.sources[1], None, job::host_budget())
        .expect("frame B opens cold");
    cold.set_planes(&doc.files.composite, None)
        .expect("the composite opens");
    cold.set_clip_source(Some((&doc.files.sources[0], &[])));
    assert_switch_reads_as_cold(
        "highlight clip",
        &mut renderer,
        (RAW_W, RAW_H),
        2,
        |renderer| {
            renderer
                .set_frame(&doc.files.sources[1], None, job::host_budget())
                .expect("frame B opens");
        },
        |draw, coarse| {
            let job = if coarse {
                cold.request_frame_backdrop(draw)
            } else {
                cold.request_frame(draw)
            }
            .expect("the cold renderer's job");
            let clipped = job_samples(&job);
            assert_ne!(
                clipped,
                cold_frame_read(&doc.files.sources[1], None, draw),
                "the clip changes the frame's read"
            );
            clipped
        },
    );
}

#[test]
fn a_frame_switch_burst_ends_on_the_last_frame() {
    use focusforge_core::project::{BrushMode, Point};
    use focusforge_core::retouch::preview::BrushPreviewSpec;
    use focusforge_gui::canvas::Pane;
    use focusforge_gui::gpu_canvas::{CanvasRenderer, PreviewTier};

    let Some(shared) = focusforge_gpu::device::shared_device_or_skip() else {
        return;
    };
    let frames: Vec<PathBuf> = (0..3)
        .map(|i| common::fixture_frame("mantis-64", i))
        .collect();
    let exact = whole_image_draw(64, 64, 1);
    let backdrop = whole_image_draw(64, 64, 4);
    let spec = BrushPreviewSpec {
        centre: Point { x: 32, y: 32 },
        radius: 6.0,
        softness: 0.0,
        mode: BrushMode::Normal,
        opacity: 1.0,
    };
    let issue = |renderer: &mut CanvasRenderer| {
        (
            renderer.request_frame(&exact).expect("an exact job"),
            renderer
                .request_frame_backdrop(&backdrop)
                .expect("a backdrop job"),
        )
    };

    for (order, last_first) in [("C then B", true), ("B then C", false)] {
        let mut renderer = CanvasRenderer::new();
        renderer.attach_device(shared.device().clone(), shared.queue().clone());
        renderer
            .set_planes(&frames[0], None)
            .expect("the composite opens");
        renderer
            .set_frame(&frames[0], None, job::host_budget())
            .expect("frame A opens");
        let job = renderer
            .request_planes(&exact, None, None)
            .expect("plane job");
        assert!(
            renderer
                .publish_edited(&job, &mut job_samples(&job), &[], &[], None)
                .is_some()
        );
        let (job, backdrop_job) = issue(&mut renderer);
        for job in [&job, &backdrop_job] {
            assert!(
                renderer
                    .publish_edited(job, &mut job_samples(job), &[], &[], None)
                    .is_some(),
                "A"
            );
        }

        renderer
            .set_frame(&frames[1], None, job::host_budget())
            .expect("frame B opens");
        let b = issue(&mut renderer);
        renderer
            .set_frame(&frames[2], None, job::host_budget())
            .expect("frame C opens");
        let c = issue(&mut renderer);

        let landing = if last_first {
            [(&c, true), (&b, false)]
        } else {
            [(&b, false), (&c, true)]
        };
        for ((exact_job, backdrop_job), kept) in landing {
            let owner = if kept {
                "the last frame"
            } else {
                "a frame stepped past"
            };
            for job in [exact_job, backdrop_job] {
                assert_eq!(
                    renderer
                        .publish_edited(job, &mut job_samples(job), &[], &[], None)
                        .is_some(),
                    kept,
                    "{order}: a job of {owner} is published only if it is the last frame's"
                );
            }
        }

        assert!(renderer.placement(Pane::Frame, &exact).is_some(), "{order}");
        assert!(
            renderer
                .backdrop_placement(Pane::Frame, &backdrop)
                .is_some(),
            "{order}"
        );
        let grids = renderer
            .brush_preview_grids(&spec)
            .expect("both panes answer");
        assert_eq!(grids.tier, PreviewTier::Exact, "{order}");
        assert_eq!(
            grids.source.samples,
            cold_frame_read(&frames[2], None, &exact),
            "{order}: the pane holds frame C's samples"
        );
    }
}

// tier: mantis-64; layer: GUI view
#[test]
fn result_preview_is_replaced_by_the_full_picture() {
    use focusforge_core::project::{BrushMode, Point};
    use focusforge_core::retouch::preview::BrushPreviewSpec;
    use focusforge_gui::FramePane;
    use focusforge_gui::bridge::Canvas;
    use focusforge_gui::canvas::Pane;
    use focusforge_gui::source_previews::PreviewPixels;
    use focusforge_gui::viewport::PaneDraw;
    use std::sync::Arc;

    let full = common::fixture_frame("mantis-64", 0);
    let extent = (64, 64);
    let pixels = Arc::new(PreviewPixels {
        width: 8,
        height: 4,
        rgba: [200u8, 40, 40, 255].repeat(32),
    });
    let preview = || FramePane::Preview {
        pixels: Arc::clone(&pixels),
        extent,
    };
    // Zoomed in on a corner, so the extent and the pixel size place differently.
    let draw = PaneDraw {
        src: (16, 8, 32, 32),
        dst: (0.0, 0.0, 128.0, 128.0),
        crop: (0.0, 0.0, 128.0, 128.0),
        pixelated: false,
        step: NonZeroU32::new(1).unwrap(),
    };
    let label = "Checkpoint \u{b7} Focus map 14:51:07";
    let summary = |canvas: &Canvas| {
        canvas
            .frame_backdrop_placement(&draw)
            .map(|(image, rect)| ((image.size().width, image.size().height), rect))
    };
    let preview_placement = Some(((8, 4), draw.place((0, 0, extent.0, extent.1))));
    assert_ne!(
        preview_placement.map(|(_, rect)| rect),
        Some(draw.place((0, 0, 8, 4))),
        "the extent, not the pixel size, places the preview"
    );

    // Until a frame publishes, every repaint shows the preview.
    let mut canvas = Canvas::default();
    canvas.show_frame_pane(Some(preview()), label);
    assert_eq!(summary(&canvas), preview_placement);
    for repaint in 0..3 {
        canvas.show_frame_pane(Some(FramePane::Checkpoint(full.clone())), label);
        assert_eq!(summary(&canvas), preview_placement, "repaint {repaint}");
    }
    canvas.show_frame_pane(Some(FramePane::Rendering), label);
    assert_eq!(summary(&canvas), None, "a pane that renders shows nothing");

    // A full picture that cannot open leaves the refusal and no preview.
    let junk = common::tree("result_preview_refused").join("0-0.tif");
    fs::write(&junk, b"not a tiff").unwrap();
    canvas.show_frame_pane(Some(preview()), label);
    canvas.show_frame_pane(Some(FramePane::Checkpoint(junk)), label);
    assert_eq!(canvas.frame_refusal().len(), 2, "the refusal lines show");
    assert_eq!(summary(&canvas), None, "no preview beside the refusal");

    let Some(shared) = focusforge_gpu::device::shared_device_or_skip() else {
        return;
    };
    let mut canvas = Canvas::default();
    canvas.attach_device(shared.device().clone(), shared.queue().clone());
    canvas.attach_preparer(|| {});
    let spec = BrushPreviewSpec {
        centre: Point { x: 32, y: 32 },
        radius: 6.0,
        softness: 0.0,
        mode: BrushMode::Normal,
        opacity: 1.0,
    };
    canvas.show_frame_pane(Some(preview()), label);
    assert_eq!(summary(&canvas), preview_placement);
    assert!(
        canvas
            .renderer()
            .unwrap()
            .brush_preview_grids(&spec)
            .is_none(),
        "no brush source reads the preview"
    );
    canvas.show_frame_pane(Some(FramePane::Checkpoint(full.clone())), label);
    let exact = whole_image_draw(64, 64, 1);
    let backdrop = whole_image_draw(64, 64, 4);
    canvas.request_reads(Some(&exact), None, (Some(&backdrop), None), None, None);
    let start = Instant::now();
    while canvas.renderer().unwrap().frame_path().is_none()
        || canvas
            .renderer()
            .unwrap()
            .placement(Pane::Frame, &exact)
            .is_none()
    {
        assert!(
            start.elapsed() < Duration::from_secs(60),
            "the full picture never published"
        );
        if canvas.publish_prepared(None).is_none() {
            assert_eq!(summary(&canvas), preview_placement, "no blank repaint");
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let renderer = canvas.renderer().unwrap();
    assert_eq!(renderer.frame_path(), Some(full.as_path()));
    assert_ne!(
        summary(&canvas).map(|(size, _)| size),
        Some((8, 4)),
        "the renderer's own backdrop answers, or none: never the preview"
    );
    assert_eq!(
        summary(&canvas),
        renderer
            .backdrop_placement(Pane::Frame, &draw)
            .map(|(image, rect)| ((image.size().width, image.size().height), rect)),
        "the renderer answers for the left pane"
    );

    published_frame_equals_a_cold_read_of_the_result(shared);
}

/// Clicks a result whose full render is held, so its preview stands in, then
/// lets the render go: the frame the canvas publishes holds the render's
/// samples as a cold open reads them. A controller feeds this canvas, as the
/// window does, so the composite pane the readback needs is there.
fn published_frame_equals_a_cold_read_of_the_result(shared: &focusforge_gpu::device::SharedDevice) {
    use focusforge_core::project::{BrushMode, Point};
    use focusforge_core::retouch::preview::BrushPreviewSpec;
    use focusforge_gui::FramePane;
    use focusforge_gui::bridge::{publish_completed, repaint};
    use focusforge_gui::canvas::Pane;
    use focusforge_gui::gpu_canvas::PreviewTier;
    use focusforge_gui::images::RowKind;
    use focusforge_gui::viewport::PaneDraw;
    use std::sync::{Arc, Mutex};

    common::init_window_backend();
    let app = AppWindow::new().unwrap();
    app.window().set_size(slint::PhysicalSize::new(1440, 900));
    let pane = |x| PaneRect {
        x,
        y: 0.0,
        width: 512.0,
        height: 512.0,
        scale_factor: 1.0,
    };
    let name = "result_preview_samples";
    let mut opened = common::scratch_controller(name);
    open_fixture_tab(&mut opened, name, "mantis-64", 3);
    common::fuse(&mut opened);
    opened.set_pane_geometry(pane(0.0), pane(520.0));
    common::enter_editor(&mut opened);
    common::retouch(&mut opened, &[10, 30]);
    common::settle_render(&mut opened);
    // The window's own polls are not running here.
    opened.take_session_started();
    opened.take_render_started();
    opened.take_origin_started();
    opened.take_thumbnails_started();
    opened.set_screen_long_edge(64);
    common::settle_result_previews(&mut opened);
    opened.hold_checkpoint_renders_for_test(true);
    let results: Vec<usize> = opened
        .images_panel()
        .rows
        .iter()
        .enumerate()
        .filter(|(_, row)| matches!(row.kind, RowKind::Checkpoint))
        .map(|(at, _)| at)
        .collect();
    results
        .into_iter()
        .find(|&at| {
            opened.select_image_row(at);
            matches!(opened.frame_pane(), Some(FramePane::Preview { .. }))
        })
        .expect("a result shows its preview while its render is held");
    let Some(FramePane::Preview { pixels, extent }) = opened.frame_pane() else {
        unreachable!("the click above ended on a preview");
    };

    let controller = Arc::new(Mutex::new(opened));
    let canvas = common::empty_canvas();
    canvas
        .borrow_mut()
        .attach_device(shared.device().clone(), shared.queue().clone());
    canvas.borrow_mut().attach_preparer(|| {});
    repaint(&app, &controller, &canvas);
    let draw = controller
        .lock()
        .unwrap()
        .frame_draw()
        .expect("the left pane has a draw");
    let (image, rect) = canvas
        .borrow()
        .frame_backdrop_placement(&draw)
        .expect("the preview stands in while the render is held");
    assert_eq!(
        (image.size().width, image.size().height),
        (pixels.width, pixels.height)
    );
    assert_eq!(rect, draw.place((0, 0, extent.0, extent.1)));

    controller
        .lock()
        .unwrap()
        .hold_checkpoint_renders_for_test(false);
    let start = Instant::now();
    let path = loop {
        {
            let mut controller = controller.lock().unwrap();
            controller.settle_checkpoint_render();
            controller.settle_edit_session();
        }
        repaint(&app, &controller, &canvas);
        if let Some(FramePane::Checkpoint(path)) = controller.lock().unwrap().frame_pane() {
            break path;
        }
        assert!(
            start.elapsed() < Duration::from_secs(60),
            "the full render never finished"
        );
        std::thread::sleep(Duration::from_millis(5));
    };
    while canvas.borrow().renderer().unwrap().frame_path() != Some(path.as_path())
        || !canvas.borrow().exact_idle()
    {
        assert!(
            start.elapsed() < Duration::from_secs(60),
            "the full picture never published"
        );
        std::thread::sleep(Duration::from_millis(5));
        publish_completed(&app, &controller, &canvas);
    }

    let spec = BrushPreviewSpec {
        centre: Point { x: 32, y: 32 },
        radius: 6.0,
        softness: 0.0,
        mode: BrushMode::Normal,
        opacity: 1.0,
    };
    let canvas = canvas.borrow();
    let renderer = canvas.renderer().unwrap();
    assert!(renderer.placement(Pane::Frame, &draw).is_some());
    let grids = renderer
        .brush_preview_grids(&spec)
        .expect("both panes answer");
    assert_eq!(grids.tier, PreviewTier::Exact);
    let held = grids.source.rect;
    let lattice = PaneDraw {
        src: (held.x, held.y, held.width, held.height),
        step: grids.source.step,
        ..draw
    };
    assert!(
        grids.source.samples == cold_frame_read(&path, None, &lattice),
        "the published frame holds the render's samples"
    );
}

#[test]
fn a_frame_switch_to_an_unreadable_frame_shows_its_refusal() {
    use focusforge_gui::bridge::Canvas;
    use focusforge_gui::canvas::Pane;
    use focusforge_gui::gpu_canvas::CanvasRenderer;

    let dir = common::tree("frame_switch_to_an_unreadable_frame");
    let good = common::fixture_frame("mantis-64", 0);
    let removed = dir.join("removed.tif");
    fs::copy(&good, &removed).expect("the frame copies");
    fs::remove_file(&removed).expect("the copy is removed");
    let unsupported = dir.join("compression-7.tif");
    write_compressed_copy(&good, &unsupported, 7);
    let shared = focusforge_gpu::device::shared_device_or_skip();
    let exact = whole_image_draw(64, 64, 1);
    let backdrop = whole_image_draw(64, 64, 4);

    for (leg, bad, state) in [
        ("removed file", &removed, "missing: "),
        ("Compression=7", &unsupported, "changed: "),
    ] {
        let mut canvas = Canvas::default();
        if let Some(shared) = shared {
            canvas.attach_device(shared.device().clone(), shared.queue().clone());
        }
        canvas.set_frame(Some(&good), None);
        assert!(canvas.frame_refusal().is_empty(), "{leg}: A shows");
        assert_eq!(
            canvas.renderer().unwrap().frame_path(),
            Some(good.as_path())
        );

        canvas.set_frame(Some(bad), None);
        assert_eq!(
            canvas.frame_refusal(),
            job::frame_refusal_lines(bad),
            "{leg}: the refusal names the frame"
        );
        assert!(
            canvas.frame_refusal()[1].values[0].contains(state),
            "{leg}: {:?}",
            canvas.frame_refusal()
        );
        let renderer = canvas.renderer().unwrap();
        assert_eq!(renderer.frame_path(), None, "{leg}: no frame stays open");
        if shared.is_some() {
            assert!(renderer.placement(Pane::Frame, &exact).is_none(), "{leg}");
            assert!(
                renderer
                    .backdrop_placement(Pane::Frame, &backdrop)
                    .is_none(),
                "{leg}"
            );
        }

        canvas.set_frame(Some(&good), None);
        assert!(canvas.frame_refusal().is_empty(), "{leg}: back on A");
        assert_eq!(
            canvas.renderer().unwrap().frame_path(),
            Some(good.as_path())
        );

        // The renderer alone, with A's pixels published before the switch.
        let Some(shared) = shared else {
            continue;
        };
        let mut renderer = CanvasRenderer::new();
        renderer.attach_device(shared.device().clone(), shared.queue().clone());
        renderer
            .set_frame(&good, None, job::host_budget())
            .expect("frame A opens");
        for coarse in [false, true] {
            let job = if coarse {
                renderer.request_frame_backdrop(&backdrop)
            } else {
                renderer.request_frame(&exact)
            }
            .expect("frame A's job");
            assert!(
                renderer
                    .publish_edited(&job, &mut job_samples(&job), &[], &[], None)
                    .is_some()
            );
        }
        let err = renderer
            .set_frame(bad, None, job::host_budget())
            .expect_err("an unreadable frame is refused");
        if bad == &unsupported {
            assert!(err.to_string().contains("Compression=7"), "{err}");
        }
        assert_eq!(renderer.frame_path(), None, "{leg}");
        assert!(renderer.placement(Pane::Frame, &exact).is_none(), "{leg}");
        assert!(
            renderer
                .backdrop_placement(Pane::Frame, &backdrop)
                .is_none(),
            "{leg}: A's backdrop is gone"
        );
        renderer
            .set_frame(&good, None, job::host_budget())
            .expect("switching back to A opens it");
        let job = renderer
            .request_frame(&exact)
            .expect("A is requested again");
        assert_eq!(
            job_samples(&job),
            cold_frame_read(&good, None, &job.draw),
            "{leg}: A reads as a cold open does"
        );
    }

    // A listed JPEG whose file went away after the stack opened is refused
    // by the per-switch header check, with none of the previous frame's pixels.
    let list = gradient_jpeg_set("frame_switch_to_an_unreadable_jpeg", 4);
    let (exact, backdrop) = (whole_image_draw(64, 48, 1), whole_image_draw(64, 48, 4));
    let mut canvas = Canvas::default();
    let mut renderer = CanvasRenderer::new();
    if let Some(shared) = shared {
        canvas.attach_device(shared.device().clone(), shared.queue().clone());
        renderer.attach_device(shared.device().clone(), shared.queue().clone());
    }
    canvas.set_frame_stack(&list);
    renderer.set_frame_stack(&list);
    canvas.set_frame(Some(&list[0]), None);
    renderer
        .set_frame(&list[0], None, job::host_budget())
        .expect("a listed frame opens");
    if shared.is_some() {
        for coarse in [false, true] {
            let job = if coarse {
                renderer.request_frame_backdrop(&backdrop)
            } else {
                renderer.request_frame(&exact)
            }
            .expect("frame A's job");
            assert!(
                renderer
                    .publish_edited(&job, &mut job_samples(&job), &[], &[], None)
                    .is_some()
            );
        }
    }
    fs::remove_file(&list[3]).expect("the listed file is removed");

    canvas.set_frame(Some(&list[3]), None);
    assert_eq!(
        canvas.frame_refusal(),
        job::frame_refusal_lines(&list[3]),
        "removed JPEG: the refusal names the frame"
    );
    assert!(canvas.frame_refusal()[1].values[0].contains("missing: "));
    assert_eq!(canvas.renderer().unwrap().frame_path(), None);
    renderer
        .set_frame(&list[3], None, job::host_budget())
        .expect_err("a removed listed JPEG is refused");
    assert_eq!(renderer.frame_path(), None);
    if shared.is_some() {
        assert!(renderer.placement(Pane::Frame, &exact).is_none());
        assert!(
            renderer
                .backdrop_placement(Pane::Frame, &backdrop)
                .is_none()
        );
    }
    canvas.set_frame(Some(&list[1]), None);
    assert!(
        canvas.frame_refusal().is_empty(),
        "removed JPEG: back on a frame"
    );
    assert_eq!(
        canvas.renderer().unwrap().frame_path(),
        Some(list[1].as_path())
    );
}

#[test]
fn jpeg_frame_switch_reads_the_same_samples_as_a_cold_open() {
    use focusforge_core::equalize::UNIT_GAIN;
    use focusforge_gui::gpu_canvas::CanvasRenderer;

    let Some(shared) = focusforge_gpu::device::shared_device_or_skip() else {
        return;
    };
    let list = gradient_jpeg_set("jpeg_frame_switch_reads_a_cold_open", 7);
    let mut mixed = list.clone();
    mixed[5] = write_gradient_jpeg(list[0].parent().unwrap(), "odd.jpg", 9, (32, 32));
    let view_a = Some(rotated_view(1.5, UNIT_GAIN + UNIT_GAIN / 8));
    let view_b = Some(rotated_view(2.25, UNIT_GAIN + UNIT_GAIN / 4));

    let legs = [
        ("view at index 3 of 7", &list, view_a, view_b, (48, 40)),
        ("no view", &list, None, None, (64, 48)),
        (
            "a list with a JPEG of another size",
            &mixed,
            None,
            None,
            (64, 48),
        ),
    ];
    for (label, frames, view_a, view_b, size) in legs {
        let mut renderer = CanvasRenderer::new();
        renderer.attach_device(shared.device().clone(), shared.queue().clone());
        renderer.set_frame_stack(frames);
        renderer
            .set_frame(&frames[1], view_a, job::host_budget())
            .expect("frame A opens");
        assert_switch_reads_as_cold(
            label,
            &mut renderer,
            size,
            4,
            |renderer| {
                renderer
                    .set_frame(&frames[3], view_b, job::host_budget())
                    .expect("frame B opens");
            },
            |draw, _| cold_frame_read(&frames[3], view_b, draw),
        );
    }
}

#[test]
fn jpeg_frame_revisit_reads_the_cached_frame() {
    let list = gradient_jpeg_set("jpeg_frame_revisit_reads_the_cached_frame", 7);
    let whole = Rect::new(0, 0, 64, 48);
    let step = NonZeroU32::new(1).unwrap();
    let mut frame = FrameSource::default();
    frame.set_stack(&list);
    let read = |frame: &mut FrameSource, index: usize| {
        frame
            .set(&list[index], None, job::host_budget())
            .expect("a listed frame opens");
        let mut out = vec![0u16; 64 * 48 * 3];
        frame.read_into(whole, step, &mut out).expect("it reads");
        out
    };
    let first = read(&mut frame, 2);
    read(&mut frame, 3);
    assert_eq!(frame.resident_frames(), Some(vec![2, 3]));

    // Back on frame 2: the same stack, with both frames still decoded.
    frame
        .set(&list[2], None, job::host_budget())
        .expect("a revisit opens");
    assert_eq!(frame.stack_len(), Some(7), "the stack handle is the same");
    assert_eq!(frame.resident_frames(), Some(vec![2, 3]));
    assert_eq!(read(&mut frame, 2), first, "a revisit shows the same frame");
    assert_eq!(
        first,
        cold_frame_read(&list[2], None, &whole_image_draw(64, 48, 1))
    );
}

#[test]
fn neighbour_order_starts_in_the_direction_of_travel() {
    use focusforge_gui::canvas::neighbour_order;

    assert_eq!(neighbour_order(3, 7, true), [4, 2, 5, 1]);
    assert_eq!(neighbour_order(3, 7, false), [2, 4, 1, 5]);
    assert_eq!(neighbour_order(1, 7, true), [2, 0, 3]);
    assert_eq!(neighbour_order(5, 7, false), [4, 6, 3]);
    for forward in [true, false] {
        assert_eq!(neighbour_order(0, 7, forward), [1, 2], "first frame");
        assert_eq!(neighbour_order(6, 7, forward), [5, 4], "last frame");
        assert_eq!(
            neighbour_order(0, 1, forward),
            [] as [usize; 0],
            "one frame"
        );
    }
}

#[test]
fn jpeg_neighbours_are_decoded_once_the_view_rests() {
    let list = gradient_jpeg_set("jpeg_neighbours_are_decoded_once_the_view_rests", 7);
    let mut frame = FrameSource::default();
    frame.set_stack(&list);
    frame
        .set(&list[3], None, job::host_budget())
        .expect("a listed frame opens");
    assert_eq!(
        frame.resident_frames(),
        Some(vec![]),
        "a switch alone decodes nothing"
    );

    assert!(frame.warm_neighbours(), "a rested frame starts the warm-up");
    assert!(!frame.warm_neighbours(), "once per rested frame");
    // The cap is a hang guard, not a speed claim.
    let deadline = Instant::now() + Duration::from_secs(10);
    let planned = vec![1, 2, 3, 4, 5];
    while frame.resident_frames().as_ref() != Some(&planned) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        frame.resident_frames(),
        Some(planned),
        "the neighbours within two frames and the current frame are decoded"
    );

    let mut end = FrameSource::default();
    end.set_stack(&list);
    end.set(&list[6], None, job::host_budget())
        .expect("the last frame opens");
    assert!(end.warm_neighbours());
    let deadline = Instant::now() + Duration::from_secs(10);
    while end.resident_frames().map(|r| r.len()) != Some(3) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        end.resident_frames(),
        Some(vec![4, 5, 6]),
        "clamped at the end"
    );
}

/// What a freshly opened whole-stack reader of `list` at `precision` reads of
/// frame `index` for `draw`, through `view` and `clip`: the reader a stroke
/// render uses.
fn whole_stack_read(
    list: &[PathBuf],
    precision: job::RawPrecision,
    index: usize,
    view: Option<focusforge_gui::canvas::FrameView>,
    clip: Option<&focusforge_core::io::raw::HighlightClip>,
    draw: &focusforge_gui::viewport::PaneDraw,
) -> Vec<u16> {
    use focusforge_core::algorithm::{ReadBuf, ReadReq, TileReader, derived_read};
    use focusforge_core::align::WarpingReader;
    use focusforge_core::equalize::GainReader;

    let reader =
        focusforge_core::io::open_frame_set_with(list, job::host_budget(), Some(precision))
            .expect("the list opens as one stack")
            .reader;
    let spp = reader.frame(index).samples_per_pixel;
    let (x, y, width, height) = draw.src;
    let mut rect = Rect::new(x, y, width, height);
    let (columns, rows) = draw.extent();
    let mut out = vec![0u16; (columns * rows * spp) as usize];
    let mut band = vec![0f32; out.len()];
    match view {
        None => {
            let req = ReadReq::plain(index, rect).stepped(draw.step, spp);
            match clip {
                Some(_) => derived_read(&*reader, req, ReadBuf::F32(&mut band)),
                None => reader.read(req, ReadBuf::U16(&mut out)),
            }
            .expect("the whole stack reads");
        }
        Some(view) => {
            let gains = vec![view.gain; index + 1];
            let gained = GainReader::new(&*reader, &gains);
            let warped = WarpingReader::new(
                &gained,
                reader.dimensions(),
                spp,
                vec![view.transform; index + 1],
            );
            rect.x += view.origin.0;
            rect.y += view.origin.1;
            let req = ReadReq::plain(index, rect).stepped(draw.step, spp);
            match clip {
                Some(_) => warped.read(req, ReadBuf::F32(&mut band)),
                None => warped.read(req, ReadBuf::U16(&mut out)),
            }
            .expect("the whole stack reads");
        }
    }
    if let Some(clip) = clip {
        clip.narrow_band(&band, &mut out);
    }
    out
}

/// A RAW frame at a non-zero index of a list reads, through the tab's shared
/// whole-stack reader, what a freshly opened whole-stack reader reads, with
/// the frame already in the developed store and with the store empty.
#[test]
fn raw_frame_switch_from_the_developed_store_matches_a_cold_read() {
    use focusforge_core::align::Transform;
    use focusforge_core::equalize::UNIT_GAIN;
    use focusforge_core::io::{FrameReader, open_frame_set_with};
    use focusforge_gui::canvas::FrameView;
    use focusforge_gui::gpu_canvas::CanvasRenderer;
    use job::RawPrecision::{F16, F32};

    let Some(shared) = focusforge_gpu::device::shared_device_or_skip() else {
        return;
    };
    let files = common::raw_files("raw_frame_switch_from_the_developed_store");
    let list = files.sources.clone();
    let clip = focusforge_core::io::raw::highlight_clip(&list[0], &[])
        .unwrap()
        .expect("a colour RAW source has a clip");
    let fused = FrameView {
        transform: Transform::similarity(1.0, 0.05, 1.5, -0.75),
        gain: UNIT_GAIN + UNIT_GAIN / 8,
        origin: (2, 1),
        extent: (30, 20),
    };
    let legs = [
        ("fused view", Some(fused), false, (30, 20)),
        ("no view", None, false, (RAW_W, RAW_H)),
        ("highlight clip", Some(fused), true, (30, 20)),
    ];
    for precision in [F16, F32] {
        for stored in [true, false] {
            for (leg, view, clipped, (width, height)) in legs {
                let label = format!("{precision:?}, store complete: {stored}, {leg}");
                let reader: std::sync::Arc<dyn FrameReader> = std::sync::Arc::from(
                    open_frame_set_with(&list, job::host_budget(), Some(precision))
                        .expect("the list opens")
                        .reader,
                );
                if stored {
                    for index in 0..list.len() {
                        reader
                            .store_developed_frame(&files.dir.join("developed"), index)
                            .expect("the frame is stored");
                    }
                }
                let mut renderer = CanvasRenderer::new();
                renderer.attach_device(shared.device().clone(), shared.queue().clone());
                if clipped {
                    renderer
                        .set_planes(&files.composite, None)
                        .expect("the composite opens");
                    renderer.set_clip_source(Some((&list[0], &[])));
                }
                renderer.set_frame_precision(precision);
                renderer.set_frame_stack(&list);
                renderer.set_frame_shared(Some(std::sync::Arc::clone(&reader)));
                renderer
                    .set_frame(&list[2], view, job::host_budget())
                    .expect("frame 2 opens");
                for step in [1, 2] {
                    let draw = whole_image_draw(width, height, step);
                    let job = if step == 1 {
                        renderer.request_frame(&draw)
                    } else {
                        renderer.request_frame_backdrop(&draw)
                    }
                    .expect("the frame needs a read");
                    assert_eq!(
                        job_samples(&job),
                        whole_stack_read(
                            &list,
                            precision,
                            2,
                            view,
                            clipped.then_some(&clip),
                            &draw
                        ),
                        "{label}, step {step}"
                    );
                }
                let develops = if stored { [1, 1, 1] } else { [0, 0, 1] };
                assert_eq!(
                    reader.develop_counts(),
                    Some(develops.to_vec()),
                    "{label}: the pane reads through the shared reader, one develop at most"
                );
            }
        }
    }
}

#[test]
fn raw_frame_read_beside_background_work_matches_a_cold_read() {
    use focusforge_core::align::Transform;
    use focusforge_core::equalize::UNIT_GAIN;
    use focusforge_core::io::{FrameReader, open_frame_set_with};
    use focusforge_gui::canvas::FrameView;
    use focusforge_gui::gpu_canvas::CanvasRenderer;
    use job::RawPrecision::{F16, F32};

    let Some(shared) = focusforge_gpu::device::shared_device_or_skip() else {
        return;
    };
    let files = common::raw_files("raw_frame_read_beside_background_work");
    let list = files.sources.clone();
    // A count's develops and a thumbnail's header reads run beside the reads.
    let running = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    let background: Vec<_> = (0..2)
        .map(|worker| {
            let (list, running) = (list.clone(), std::sync::Arc::clone(&running));
            std::thread::spawn(move || {
                while running.load(std::sync::atomic::Ordering::Relaxed) {
                    if worker == 0 {
                        let reader = open_frame_set_with(&list, job::host_budget(), Some(F16))
                            .expect("the list opens")
                            .reader;
                        let one = job::Rect::new(0, 0, 1, 1);
                        for index in 0..list.len() {
                            reader
                                .read(
                                    focusforge_core::algorithm::ReadReq::plain(index, one),
                                    (&mut [0u16; 3][..]).into(),
                                )
                                .expect("the frame develops");
                        }
                    } else {
                        let _ = focusforge_core::io::raw::document_clip(
                            Some(&list[0]),
                            &[],
                            focusforge_core::tile::SampleFormat::F32,
                            3,
                        );
                    }
                }
            })
        })
        .collect();
    let clip = focusforge_core::io::raw::highlight_clip(&list[0], &[])
        .unwrap()
        .expect("a colour RAW source has a clip");
    let fused = FrameView {
        transform: Transform::similarity(1.0, 0.05, 1.5, -0.75),
        gain: UNIT_GAIN + UNIT_GAIN / 8,
        origin: (2, 1),
        extent: (30, 20),
    };
    let legs = [
        ("fused view", Some(fused), false, (30, 20)),
        ("no view", None, false, (RAW_W, RAW_H)),
        ("highlight clip", Some(fused), true, (30, 20)),
    ];
    for precision in [F16, F32] {
        for stored in [true, false] {
            for (leg, view, clipped, (width, height)) in legs {
                let label = format!("{precision:?}, store complete: {stored}, {leg}");
                let reader: std::sync::Arc<dyn FrameReader> = std::sync::Arc::from(
                    open_frame_set_with(&list, job::host_budget(), Some(precision))
                        .expect("the list opens")
                        .reader,
                );
                if stored {
                    for index in 0..list.len() {
                        reader
                            .store_developed_frame(&files.dir.join("developed"), index)
                            .expect("the frame is stored");
                    }
                }
                let mut renderer = CanvasRenderer::new();
                renderer.attach_device(shared.device().clone(), shared.queue().clone());
                if clipped {
                    renderer
                        .set_planes(&files.composite, None)
                        .expect("the composite opens");
                    renderer.set_clip_source(Some((&list[0], &[])));
                }
                renderer.set_frame_precision(precision);
                renderer.set_frame_stack(&list);
                renderer.set_frame_shared(Some(std::sync::Arc::clone(&reader)));
                // Each read steps forward, so every frame but the last advises
                // the stored frames ahead of it while the next one is compared.
                for frame in 0..list.len() {
                    renderer
                        .set_frame(&list[frame], view, job::host_budget())
                        .unwrap_or_else(|error| panic!("{label}: frame {frame} opens: {error:?}"));
                    for step in [1, 2] {
                        let draw = whole_image_draw(width, height, step);
                        let job = if step == 1 {
                            renderer.request_frame(&draw)
                        } else {
                            renderer.request_frame_backdrop(&draw)
                        }
                        .expect("the frame needs a read");
                        assert_eq!(
                            job_samples(&job),
                            whole_stack_read(
                                &list,
                                precision,
                                frame,
                                view,
                                clipped.then_some(&clip),
                                &draw
                            ),
                            "{label}, frame {frame}, step {step}"
                        );
                    }
                }
                assert_eq!(
                    reader.develop_counts(),
                    Some(vec![1, 1, 1]),
                    "{label}: the pane reads through the shared reader, one develop each"
                );
            }
        }
    }

    running.store(false, std::sync::atomic::Ordering::Relaxed);
    for worker in background {
        worker.join().expect("the background work ends");
    }
}

/// A listed RAW frame whose DNG opens but fails to develop shows its refusal
/// and leaves no image of the frame before it; a readable frame shows again.
#[test]
fn a_raw_frame_that_fails_to_develop_shows_its_refusal() {
    use focusforge_core::io::{FrameReader, open_frame_set_with};
    use focusforge_gui::bridge::Canvas;
    use focusforge_gui::canvas::Pane;
    use focusforge_gui::gpu_canvas::CanvasRenderer;

    let Some(shared) = focusforge_gpu::device::shared_device_or_skip() else {
        return;
    };
    let files = common::raw_files("raw_frame_that_fails_to_develop");
    let mut spec = common::raw_dng::DngSpec::new(
        12,
        64,
        4095,
        [0, 1, 1, 2],
        vec![2_800; (RAW_W * RAW_H) as usize],
    );
    spec.width = RAW_W;
    spec.height = RAW_H;
    spec.as_shot_neutral = Some([0.5, 1.0, 0.625]);
    let truncated = common::raw_dng::write_dng(&spec, true);
    let list = vec![
        files.sources[0].clone(),
        truncated.path().to_path_buf(),
        files.sources[2].clone(),
    ];
    let reader: std::sync::Arc<dyn FrameReader> = std::sync::Arc::from(
        open_frame_set_with(&list, job::host_budget(), Some(job::RawPrecision::F16))
            .expect("a truncated DNG still opens")
            .reader,
    );
    let (exact, backdrop) = (whole_draw(1), whole_draw(2));

    let mut canvas = Canvas::default();
    canvas.attach_device(shared.device().clone(), shared.queue().clone());
    canvas.attach_preparer(|| {});
    canvas.set_frame_stack(&list);
    canvas.set_frame_shared(Some(std::sync::Arc::clone(&reader)));
    let settle = |canvas: &mut Canvas, done: &dyn Fn(&Canvas) -> bool, what: &str| {
        let start = Instant::now();
        while !done(canvas) {
            canvas.publish_prepared(None);
            assert!(start.elapsed() < Duration::from_secs(30), "{what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    let shown = |canvas: &Canvas| {
        let renderer = canvas.renderer().unwrap();
        renderer.placement(Pane::Frame, &exact).is_some()
            && renderer
                .backdrop_placement(Pane::Frame, &backdrop)
                .is_some()
    };

    canvas.set_frame(Some(&list[0]), None);
    canvas.request_reads(Some(&exact), None, (Some(&backdrop), None), None, None);
    settle(&mut canvas, &shown, "frame 0 did not publish");

    canvas.set_frame(Some(&list[1]), None);
    assert!(canvas.frame_refusal().is_empty(), "the frame opens");
    canvas.request_reads(Some(&exact), None, (Some(&backdrop), None), None, None);
    settle(
        &mut canvas,
        &|canvas| !canvas.frame_refusal().is_empty(),
        "the failed read was not refused",
    );
    assert_eq!(canvas.frame_refusal(), job::frame_refusal_lines(&list[1]));
    let renderer = canvas.renderer().unwrap();
    assert_eq!(renderer.frame_path(), None, "no frame stays open");
    assert!(renderer.placement(Pane::Frame, &exact).is_none());
    assert!(
        renderer
            .backdrop_placement(Pane::Frame, &backdrop)
            .is_none()
    );

    canvas.set_frame(Some(&list[0]), None);
    assert!(
        canvas.frame_refusal().is_empty(),
        "back on a readable frame"
    );
    canvas.request_reads(Some(&exact), None, (Some(&backdrop), None), None, None);
    settle(&mut canvas, &shown, "frame 0 did not publish again");

    let mut renderer = CanvasRenderer::new();
    renderer.attach_device(shared.device().clone(), shared.queue().clone());
    renderer.set_frame_stack(&list);
    renderer.set_frame_shared(Some(reader));
    renderer
        .set_frame(&list[2], None, job::host_budget())
        .expect("a readable frame opens");
    let job = renderer.request_frame(&exact).expect("a read is needed");
    assert_eq!(
        job_samples(&job),
        cold_frame_read(&list[2], None, &exact),
        "the readable frame reads as a cold open does"
    );
}

/// A `FrameSource` on the RAW list `files` whose shared reader is open.
fn raw_listed_frame_source(files: &common::RawFiles) -> FrameSource {
    use focusforge_core::io::open_frame_set_with;

    let precision = job::RawPrecision::F16;
    let reader: std::sync::Arc<dyn focusforge_core::io::FrameReader> = std::sync::Arc::from(
        open_frame_set_with(&files.sources, job::host_budget(), Some(precision))
            .expect("the list opens")
            .reader,
    );
    let mut frame = FrameSource::default();
    frame.set_stack(&files.sources);
    frame.set_shared_frames(Some(reader));
    frame.set_raw_precision(precision);
    frame
}

/// A listed RAW frame is served by the shared reader without its file's
/// header being parsed: a file that no longer parses still opens, takes its
/// size from the shared reader and fails only when read. A frame outside the
/// list is probed in full.
#[test]
fn a_listed_raw_frame_opens_without_parsing_its_header() {
    use focusforge_core::io::FrameError;

    let files = common::raw_files("listed_raw_frame_opens_without_header");
    let mut frame = raw_listed_frame_source(&files);
    fs::write(&files.sources[1], b"not a RAW file").expect("the frame is overwritten");

    frame
        .set(&files.sources[1], None, job::host_budget())
        .expect("a listed frame opens without its header");
    assert_eq!(frame.dimensions(), Some((RAW_W, RAW_H)));
    assert_eq!(frame.samples_per_pixel(), Some(3));
    let mut out = vec![0u16; 3];
    let pixel = job::Rect::new(0, 0, 1, 1);
    frame
        .read_into(pixel, std::num::NonZeroU32::MIN, &mut out)
        .expect_err("the read of the overwritten frame fails");

    let unlisted = files.dir.join("unlisted.dng");
    fs::write(&unlisted, b"not a RAW file").expect("the file is written");
    let error = frame
        .set(&unlisted, None, job::host_budget())
        .expect_err("a frame outside the list keeps the full probe");
    assert!(matches!(error, FrameError::Raw(_)), "{error:?}");
    assert_eq!(frame.path(), None, "nothing is left open on failure");
}

/// A listed RAW frame whose file is gone is refused at the open.
#[test]
fn a_listed_raw_frame_that_is_gone_is_refused_at_the_open() {
    use focusforge_core::io::{FrameError, RawError};

    let files = common::raw_files("listed_raw_frame_gone");
    let mut frame = raw_listed_frame_source(&files);
    fs::remove_file(&files.sources[1]).expect("the frame is removed");

    let error = frame
        .set(&files.sources[1], None, job::host_budget())
        .expect_err("a missing listed frame is refused");
    match error {
        FrameError::Raw(RawError::Io { path, source }) => {
            assert_eq!(path, files.sources[1]);
            assert_eq!(source.kind(), std::io::ErrorKind::NotFound);
        }
        other => panic!("expected the missing file's I/O error, got {other:?}"),
    }
    assert_eq!(frame.path(), None, "nothing is left open on failure");
}

/// Drops the pages of every file under `root` from the page cache.
fn evict_from_page_cache(root: &std::path::Path) {
    let script = "import os, sys\nfor d, _, names in os.walk(sys.argv[1]):\n for n in names:\n  fd = os.open(os.path.join(d, n), os.O_RDONLY)\n  os.fsync(fd)\n  os.posix_fadvise(fd, 0, 0, os.POSIX_FADV_DONTNEED)\n  os.close(fd)\n";
    let status = std::process::Command::new("python3")
        .args(["-I", "-c", script])
        .arg(root)
        .status()
        .expect("python3 evicts the store pages");
    assert!(status.success());
}

/// The frame pane's read times on a stored 45 MP RAW frame: the exact view,
/// a stepped view and the whole-image backdrop, with and without the
/// highlight clip, on warm pages and after the store's pages were evicted.
#[test]
#[ignore = "measurement: pane read times of a stored 45 MP RAW frame"]
fn raw_pane_read_times_on_a_45_megapixel_frame() {
    use focusforge_core::io::{FrameReader, open_frame_set_with};
    use job::RawPrecision::{F16, F32};

    let (width, height) = (8192u32, 5464u32);
    let files: Vec<_> = (0..2u32)
        .map(|k| {
            let samples = (0..width * height)
                .map(|i| 600 + ((i % width) * 7 + (i / width) * 13 + k * 101) % 1500)
                .map(|value| value as u16)
                .collect();
            let mut spec = common::raw_dng::DngSpec::new(12, 64, 4095, [0, 1, 1, 2], samples);
            spec.width = width;
            spec.height = height;
            spec.as_shot_neutral = Some([0.5, 1.0, 0.625]);
            common::raw_dng::write_dng(&spec, false)
        })
        .collect();
    let list: Vec<PathBuf> = files.iter().map(|f| f.path().to_path_buf()).collect();
    let clip = focusforge_core::io::raw::highlight_clip(&list[0], &[])
        .unwrap()
        .expect("a colour RAW source has a clip");
    let root = common::tree("raw_pane_read_times");
    for precision in [F16, F32] {
        let reader: std::sync::Arc<dyn FrameReader> = std::sync::Arc::from(
            open_frame_set_with(&list, job::host_budget(), Some(precision))
                .unwrap()
                .reader,
        );
        let start = Instant::now();
        for index in 0..list.len() {
            reader.store_developed_frame(&root, index).unwrap();
        }
        eprintln!(
            "{precision:?}: stored {} frames in {:?}",
            list.len(),
            start.elapsed()
        );
        let mut frame = FrameSource::default();
        frame.set_stack(&list);
        frame.set_shared_frames(Some(reader));
        frame.set_raw_precision(precision);
        frame.set(&list[1], None, job::host_budget()).unwrap();
        for (cache, label, clip) in [
            ("warm", "no clip", None),
            ("warm", "clip", Some(&clip)),
            ("cold", "no clip", None),
            ("cold", "clip", Some(&clip)),
        ] {
            let pane = frame.reader(clip).unwrap();
            let reads = [
                (
                    "exact 1280x1440 step 1",
                    Rect::new(3000, 2000, 1280, 1440),
                    1u32,
                ),
                (
                    "view 2560x1440 step 3",
                    Rect::new(1000, 1000, 2560, 1440),
                    3,
                ),
                ("backdrop whole step 7", Rect::new(0, 0, width, height), 7),
            ];
            for (what, rect, step) in reads {
                let rows = rect.height.div_ceil(step);
                let row_len = rect.width.div_ceil(step) as usize * 3;
                let mut out = vec![0u16; rows as usize * row_len];
                if cache == "cold" {
                    evict_from_page_cache(&root);
                }
                let start = Instant::now();
                for first in (0..rows).step_by(64) {
                    let count = 64.min(rows - first);
                    let above = first * step;
                    let band = Rect {
                        y: rect.y + above,
                        height: (count * step).min(rect.height - above),
                        ..rect
                    };
                    let at = first as usize * row_len;
                    pane.read_step_into(
                        band,
                        NonZeroU32::new(step).unwrap(),
                        &mut out[at..at + count as usize * row_len],
                    )
                    .unwrap();
                }
                eprintln!(
                    "{precision:?} {cache} {label}, {what}: {:?}",
                    start.elapsed()
                );
            }
        }
    }
}

/// A backdrop band covers at most `BACKDROP_BAND_SOURCE_ROWS` source rows (one
/// sampled row at the coarsest steps), so an exact request that arrives while
/// it runs waits for one short band at every step.
#[test]
fn a_running_backdrop_reads_in_short_bands() {
    use focusforge_gui::canvas::Preparer;
    use preparing::*;

    for step in [1, 4, 16, 64] {
        let (reader, release) = FakeReader::new(1);
        let preparer = Preparer::new(|| {});
        let mut backdrop = job(&reader, 22, 1);
        backdrop.backdrop = true;
        backdrop.draw.step = NonZeroU32::new(step).unwrap();
        backdrop.draw.src = (0, 0, 22, 512);
        preparer.submit_backdrop(vec![backdrop]);
        wait_for("the backdrop's first band to start", || reader.reads() == 1);
        preparer.submit(vec![job(&reader, 33, 2)]);
        release.send(()).unwrap();
        wait_for("the exact read to start", || reader.reads() == 2);

        let first = reader.log.lock().unwrap()[0].rect;
        let bound = BACKDROP_BAND_SOURCE_ROWS.max(step);
        assert!(
            first.height <= bound && first.height <= BACKDROP_BAND_ROWS * step,
            "at step {step} the first backdrop band covered {} source rows, over {bound}",
            first.height
        );
    }
}

// ---------------------------------------------------------------------
// Undo and redo on the Composite, through the window's publish path.
// ---------------------------------------------------------------------

/// Releases the canvas's device resources before the thread's statics are
/// torn down; the installed window's own handle on the canvas lives that long.
struct DetachOnDrop(std::rc::Rc<std::cell::RefCell<focusforge_gui::bridge::Canvas>>);

impl Drop for DetachOnDrop {
    fn drop(&mut self) {
        self.0.borrow_mut().detach_device();
    }
}

/// A stroke: the frame it paints from and its path in image pixels.
type Stroke = (usize, [(f32, f32); 2]);

const CROSSED: Stroke = (1, [(8.0, 20.0), (50.0, 26.0)]);
const CROSSING: Stroke = (2, [(12.0, 34.0), (44.0, 14.0)]);

/// A fused three-frame mantis-64 tab in the editor, its resident tiles 16 px,
/// installed into a window whose canvas draws on the shared device. Fields
/// drop in order: the window's handles first, then the device resources.
struct EditorWindow {
    _installed: focusforge_gui::bridge::Installed,
    _detach: DetachOnDrop,
    canvas: std::rc::Rc<std::cell::RefCell<focusforge_gui::bridge::Canvas>>,
    controller: std::sync::Arc<std::sync::Mutex<AppController>>,
    app: AppWindow,
    shared: &'static focusforge_gpu::device::SharedDevice,
    composite: PathBuf,
}

/// The right pane, where the Composite is drawn.
const COMPOSITE_PANE: PaneRect = PaneRect {
    x: 520.0,
    y: 0.0,
    width: 512.0,
    height: 512.0,
    scale_factor: 1.0,
};

impl EditorWindow {
    /// `None` without a GPU device.
    fn open(name: &str) -> Option<Self> {
        use std::cell::RefCell;
        use std::rc::Rc;
        use std::sync::{Arc, Mutex};

        let shared = focusforge_gpu::device::shared_device_or_skip()?;
        common::init_window_backend();
        let app = AppWindow::new().unwrap();
        app.window().set_size(slint::PhysicalSize::new(1440, 900));
        let mut opened = common::scratch_controller(name);
        opened.set_resident_tile_size_for_test(16);
        open_fixture_tab(&mut opened, name, "mantis-64", 3);
        assert!(opened.start_fuse());
        common::settle_all(&mut opened);
        opened.set_pane_geometry(
            PaneRect {
                x: 0.0,
                ..COMPOSITE_PANE
            },
            COMPOSITE_PANE,
        );
        common::enter_editor(&mut opened);
        // The window's own polls would keep the canvas alive in a timer past
        // the test's thread.
        opened.take_session_started();
        opened.take_render_started();
        opened.take_origin_started();
        opened.take_thumbnails_started();
        let (composite, _) = opened
            .materialize_active_tab_planes()
            .expect("the fused tab has planes");
        common::set_brush_through_flyout(&mut opened, "size", 12.0);
        common::set_brush_through_flyout(&mut opened, "softness", 60.0);
        let controller = Arc::new(Mutex::new(opened));
        let canvas = common::empty_canvas();
        canvas
            .borrow_mut()
            .attach_device(shared.device().clone(), shared.queue().clone());
        let window = Self {
            _installed: focusforge_gui::bridge::install(
                &app,
                controller.clone(),
                canvas.clone(),
                Rc::new(RefCell::new(None)),
            ),
            _detach: DetachOnDrop(canvas.clone()),
            canvas,
            controller,
            app,
            shared,
            composite,
        };
        window.show("open");
        Some(window)
    }

    /// Repaints, then publishes every read the repaint led to, twice over.
    fn show(&self, label: &str) {
        for _ in 0..2 {
            focusforge_gui::bridge::repaint(&self.app, &self.controller, &self.canvas);
            let start = Instant::now();
            while !self.canvas.borrow().exact_idle() {
                assert!(
                    start.elapsed() < Duration::from_secs(60),
                    "{label}: the reads did not publish"
                );
                std::thread::sleep(Duration::from_millis(5));
                focusforge_gui::bridge::publish_completed(
                    &self.app,
                    &self.controller,
                    &self.canvas,
                );
            }
        }
    }

    /// Paints `stroke` over the Composite and installs its render, without
    /// showing it.
    fn paint(&self, (frame, path): Stroke) {
        use focusforge_gui::input_map::{Button, Modifiers, PointerKind};

        let mut c = self.controller.lock().unwrap();
        c.select_frame(frame);
        let draw = c.plane_draw().expect("the composite draws");
        let ((sx, sy, sw, sh), (dx, dy, dw, dh)) = (draw.src, draw.dst);
        let screen = path.map(|(x, y)| {
            (
                COMPOSITE_PANE.x + dx + (x + 0.5 - sx as f32) * dw / sw as f32,
                COMPOSITE_PANE.y + dy + (y + 0.5 - sy as f32) * dh / sh as f32,
            )
        });
        let ((x0, y0), (x1, y1)) = (screen[0], screen[1]);
        c.pointer(PointerKind::Down, Button::Left, x0, y0, Modifiers::NONE);
        c.pointer_moved(x1, y1);
        c.pointer(PointerKind::Up, Button::Left, x1, y1, Modifiers::NONE);
        common::settle_region_renders(&mut c);
    }

    fn stroke(&self, stroke: Stroke, label: &str) {
        self.paint(stroke);
        self.show(label);
    }

    /// Undoes (or redoes) one op and settles its region render, without
    /// showing it.
    fn step_unshown(&self, redo: bool) {
        let mut c = self.controller.lock().unwrap();
        if redo {
            c.redo();
        } else {
            c.undo();
        }
        common::settle_region_renders(&mut c);
    }

    fn step(&self, redo: bool, label: &str) {
        self.step_unshown(redo);
        self.show(label);
    }

    fn op_count(&self) -> usize {
        self.controller
            .lock()
            .unwrap()
            .edit_session()
            .unwrap()
            .op_count()
    }

    /// The Composite's published samples and the lattice they sit on.
    fn shown(&self) -> (Vec<u16>, Rect, NonZeroU32) {
        use focusforge_core::project::{BrushMode, Point};
        use focusforge_core::retouch::preview::BrushPreviewSpec;

        let draw = self.controller.lock().unwrap().plane_draw().unwrap();
        let spec = BrushPreviewSpec {
            centre: Point {
                x: (draw.src.0 + draw.src.2 / 2) as i32,
                y: (draw.src.1 + draw.src.3 / 2) as i32,
            },
            radius: 1.0,
            softness: 0.0,
            mode: BrushMode::Normal,
            opacity: 1.0,
        };
        let canvas = self.canvas.borrow();
        let grids = canvas
            .renderer()
            .and_then(|renderer| renderer.brush_preview_grids(&spec))
            .expect("the exact panes hold samples");
        let result = grids.result;
        (result.samples.to_vec(), result.rect, result.step)
    }

    /// What a whole-view read of `rect` at `step` shows: the sealed
    /// composite, with the controller's resident tiles over it if `edited`.
    fn whole_view_read(&self, rect: Rect, step: NonZeroU32, edited: bool) -> Vec<u16> {
        use focusforge_gui::canvas::PaneReader;

        let stack = TiffStack::open_files(std::slice::from_ref(&self.composite))
            .expect("the composite opens");
        let texels = rect.width.div_ceil(step.get()) * rect.height.div_ceil(step.get());
        let mut samples = vec![0u16; texels as usize * 3];
        stack
            .read_step_into(rect, step, &mut samples)
            .expect("the composite reads");
        if edited {
            let c = self.controller.lock().unwrap();
            let view = c.edited_view().expect("an edit session");
            overlay_edited(&mut samples, rect, step, 3, view.tiles, None);
        }
        samples
    }

    /// Asserts the Composite shows what a whole-view read of its view at the
    /// current edit state shows, and returns the samples.
    fn assert_whole_view(&self, label: &str) -> Vec<u16> {
        let (shown, rect, step) = self.shown();
        assert!(
            shown == self.whole_view_read(rect, step, true),
            "{label}: the Composite differs from a whole-view read"
        );
        shown
    }

    fn unedited(&self) -> Vec<u16> {
        let (_, rect, step) = self.shown();
        self.whole_view_read(rect, step, false)
    }
}

#[test]
fn undo_and_redo_publish_what_a_whole_view_read_shows() {
    let Some(window) = EditorWindow::open("undo_redo_publish") else {
        return;
    };
    let unedited = window.unedited();
    assert!(
        window.assert_whole_view("opened") == unedited,
        "the editor opens on the unedited composite"
    );
    let layouts: [(&str, [Stroke; 3]); 2] = [
        (
            "apart",
            [
                (1, [(6.0, 8.0), (20.0, 10.0)]),
                (2, [(6.0, 32.0), (20.0, 36.0)]),
                (0, [(36.0, 48.0), (54.0, 52.0)]),
            ],
        ),
        (
            "overlapping",
            [CROSSED, CROSSING, (0, [(20.0, 10.0), (30.0, 50.0)])],
        ),
    ];
    for (layout, strokes) in layouts {
        for (at, stroke) in strokes.into_iter().enumerate() {
            window.stroke(stroke, &format!("{layout}: stroke {at}"));
            window.assert_whole_view(&format!("{layout}: stroke {at}"));
        }
        assert!(
            window.shown().0 != unedited,
            "{layout}: the strokes change the Composite"
        );
        for pass in ["undo", "redo", "undo again"] {
            for at in 0..strokes.len() {
                let label = format!("{layout}: {pass} {at}");
                window.step(pass == "redo", &label);
                window.assert_whole_view(&label);
            }
        }
        assert_eq!(window.op_count(), 0, "{layout}: every stroke is undone");
        assert!(
            window.shown().0 == unedited,
            "{layout}: the last undo shows the unedited composite"
        );
    }
}

#[test]
fn a_stroke_after_undo_blends_into_the_surviving_stroke() {
    let Some(window) = EditorWindow::open("stroke_after_undo") else {
        return;
    };
    window.stroke(CROSSED, "A");
    let only_a = window.assert_whole_view("A");
    window.stroke(CROSSING, "B across A");
    assert!(
        window.shown().0 != only_a,
        "B changes the Composite outside A"
    );
    window.step(false, "undo of B");
    assert!(
        window.assert_whole_view("undo of B") == only_a,
        "the undo leaves A alone"
    );
    window.stroke((0, CROSSING.1), "C over B's former area");
    assert_eq!(window.op_count(), 2, "A and C");
    window.assert_whole_view("C over B's former area");
}

#[test]
fn undo_without_a_kept_image_or_device_publishes_the_whole_view_read() {
    let Some(window) = EditorWindow::open("undo_fallback_publish") else {
        return;
    };
    let budget = |bytes| {
        window
            .controller
            .lock()
            .unwrap()
            .edit_session_mut()
            .unwrap()
            .set_retained_budget(bytes);
    };
    budget(0);
    window.stroke(CROSSED, "A");
    window.stroke(CROSSING, "B across A, no image kept");
    window.step(false, "the fallback undo of B");
    assert_eq!(window.op_count(), 1);
    window.assert_whole_view("the fallback undo of B");

    budget(u64::MAX);
    window.stroke(CROSSING, "B again");
    window.step_unshown(false);
    // The undo's publish runs while the device is gone; the pane the device
    // comes back with holds nothing and reads the whole view.
    window.canvas.borrow_mut().detach_device();
    focusforge_gui::bridge::repaint(&window.app, &window.controller, &window.canvas);
    window.canvas.borrow_mut().attach_device(
        window.shared.device().clone(),
        window.shared.queue().clone(),
    );
    window.show("the device is back");
    assert_eq!(window.op_count(), 1);
    window.assert_whole_view("the undo published without a device");
}
