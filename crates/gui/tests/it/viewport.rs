// SPDX-License-Identifier: GPL-3.0-only

//! The viewport model (`crate::viewport`, pure arithmetic, no window) and
//! its dispatch through `AppController::wheel`/`pointer`/`pointer_moved`
//! (also no window).

use crate::common;
use focusforge_gui::Shell;
use slint::ComponentHandle as _;
use std::fs;
use std::path::{Path, PathBuf};

use focusforge_gui::canvas::PaneSource;
use focusforge_gui::input_map::{Action, ActionEvent, Button, Modifiers, PointerKind};
use focusforge_gui::viewport::{ImageSize, PaneDraw, PaneRect, backdrop_draw, fit, fit_two, stops};
use focusforge_gui::{AppController, ShellEvent, ShellMode};

const NONE: Modifiers = Modifiers::NONE;

fn image(width: u32, height: u32) -> ImageSize {
    ImageSize { width, height }
}

fn pane(width: f32, height: f32) -> PaneRect {
    pane_at(width, height, 1.0)
}

fn pane_at(width: f32, height: f32, scale_factor: f32) -> PaneRect {
    PaneRect {
        x: 0.0,
        y: 0.0,
        width,
        height,
        scale_factor,
    }
}

#[test]
fn unequal_panes_share_centre_scale_and_bounds() {
    let image = image(1000, 1000);
    let left = pane(400.0, 800.0);
    let right = pane(900.0, 500.0);
    let mut viewport = fit_two(image, left, right);

    viewport.zoom_steps_in(3, (200.0, 400.0), image, left, right);
    assert!((viewport.scale() - 1.0).abs() < 1e-9);

    viewport.pan_by_two(-100_000.0, -100_000.0, image, left, right);
    let left_centre = viewport.to_source_in((200.0, 400.0), left);
    let right_centre = viewport.to_source_in((450.0, 250.0), right);
    assert_eq!(
        left_centre, right_centre,
        "both pane centres map to one source centre"
    );
    assert!((left_centre.0 - 800.0).abs() < 1e-6);
    assert!((left_centre.1 - 750.0).abs() < 1e-6);

    let left_draw = viewport.draw(image, left).unwrap();
    let right_draw = viewport.draw(image, right).unwrap();
    assert!((left_draw.dst.2 as f64 / left_draw.src.2 as f64 - 1.0).abs() < 1e-6);
    assert!((right_draw.dst.2 as f64 / right_draw.src.2 as f64 - 1.0).abs() < 1e-6);
}

#[test]
fn unequal_panes_each_fill_their_own_area() {
    let image = image(1000, 1000);
    let narrow = pane(400.0, 800.0);
    let wide = pane(900.0, 500.0);
    for (left, right) in [(narrow, wide), (wide, narrow)] {
        let mut viewport = fit_two(image, left, right);
        viewport.zoom_steps_in(3, (left.width / 2.0, left.height / 2.0), image, left, right);
        assert!((viewport.scale() - 1.0).abs() < 1e-9);

        let centred = |pane: PaneRect| viewport.draw(image, pane).unwrap();
        let narrow_draw = centred(narrow);
        let wide_draw = centred(wide);
        assert_eq!(narrow_draw.src, (300, 100, 400, 800));
        assert_eq!(narrow_draw.dst, (0.0, 0.0, 400.0, 800.0));
        assert_eq!(narrow_draw.crop, narrow_draw.dst);
        assert_eq!(wide_draw.src, (50, 250, 900, 500));
        assert_eq!(wide_draw.dst, (0.0, 0.0, 900.0, 500.0));
        assert_eq!(wide_draw.crop, wide_draw.dst);

        viewport.pan_by_two(-100_000.0, -100_000.0, image, left, right);
        let narrow_draw = viewport.draw(image, narrow).unwrap();
        let wide_draw = viewport.draw(image, wide).unwrap();
        assert_eq!(narrow_draw.src, (600, 350, 400, 650));
        assert_eq!(wide_draw.src, (350, 500, 650, 500));
        for draw in [narrow_draw, wide_draw] {
            assert_eq!((draw.dst.0, draw.dst.1), (0.0, 0.0));
            assert_eq!((draw.crop.0, draw.crop.1), (0.0, 0.0));
        }
    }
}

#[test]
fn subpixel_pan_keeps_the_visible_crop_stable_when_sample_rect_changes() {
    let image = image(512, 512);
    let small = pane(320.0, 320.0);
    let large = pane(600.0, 600.0);
    let mut viewport = fit_two(image, small, large);
    while viewport.scale() < 2.0 {
        viewport.zoom_steps_in(1, (160.0, 160.0), image, small, large);
    }
    assert_eq!(viewport.scale(), 2.0);

    let before = viewport.draw(image, large).expect("the centred view draws");
    viewport.pan_by_two(0.5, 0.0, image, small, large);
    let after = viewport.draw(image, large).expect("the subpixel pan draws");

    assert_eq!(before.src.0, 106);
    assert_eq!(after.src.0, 105, "the read rect expands left by one pixel");
    assert_eq!(before.crop, (0.0, 0.0, 600.0, 600.0));
    assert_ne!(
        before.dst, after.dst,
        "sample placement follows its rounded rect"
    );
    assert_eq!(
        before.crop, after.crop,
        "the continuous visible crop must not follow the rounded sample edge"
    );
}

#[test]
fn unequal_projection_roundtrips_and_boundary_zoom_uses_both_bounds() {
    let image = image(1000, 1000);
    let a = pane(400.0, 800.0);
    let b = pane(900.0, 500.0);
    for (left, right) in [(a, b), (b, a)] {
        for (gesture, other) in [(left, right), (right, left)] {
            let mut lower = fit_two(image, left, right);
            lower.zoom_steps_in(3, (0.0, 0.0), image, gesture, other);
            assert!((lower.scale() - 1.0).abs() < 1e-9);
            let lower_centre = lower.to_source_in((left.width / 2.0, left.height / 2.0), left);
            assert_eq!(lower_centre, (200.0, 250.0));

            let mut upper = fit_two(image, left, right);
            upper.zoom_steps_in(3, (gesture.width, gesture.height), image, gesture, other);
            let upper_centre = upper.to_source_in((right.width / 2.0, right.height / 2.0), right);
            assert_eq!(upper_centre, (800.0, 750.0));

            for viewport in [&lower, &upper] {
                let shared = viewport.to_source_in((left.width / 2.0, left.height / 2.0), left);
                for pane in [left, right] {
                    let centre = viewport.to_source_in((pane.width / 2.0, pane.height / 2.0), pane);
                    assert_eq!(
                        centre, shared,
                        "{pane:?}: the pane centre is the shared centre"
                    );
                    let points = [
                        (0.0, 0.0),
                        (pane.width, 0.0),
                        (0.0, pane.height),
                        (pane.width, pane.height),
                        (pane.width / 2.0, pane.height / 2.0),
                        (0.37 * pane.width, 0.81 * pane.height),
                    ];
                    for local in points {
                        let back =
                            viewport.from_source_in(viewport.to_source_in(local, pane), pane);
                        assert!(
                            (back.0 - local.0).abs() < 1e-3 && (back.1 - local.1).abs() < 1e-3,
                            "{pane:?}: {local:?} -> {back:?}"
                        );
                    }
                }
            }

            for pane in [left, right] {
                let draw = upper.draw(image, pane).unwrap();
                let source = (
                    draw.src.0 as f32 + (draw.src.2.saturating_sub(1).min(17)) as f32,
                    draw.src.1 as f32 + (draw.src.3.saturating_sub(1).min(19)) as f32,
                );
                let local = (
                    draw.dst.0
                        + (source.0 + 0.5 - draw.src.0 as f32) * draw.dst.2 / draw.src.2 as f32,
                    draw.dst.1
                        + (source.1 + 0.5 - draw.src.1 as f32) * draw.dst.3 / draw.src.3 as f32,
                );
                let roundtrip = upper.to_source_in(local, pane);
                assert!(
                    (roundtrip.0 - f64::from(source.0 + 0.5)).abs() < 1e-5
                        && (roundtrip.1 - f64::from(source.1 + 0.5)).abs() < 1e-5,
                    "{pane:?}: {source:?} -> {local:?} -> {roundtrip:?}"
                );
            }
        }
    }
}

#[test]
fn opposite_aspect_panes_use_the_smaller_fit_ladder_and_sticky_resize() {
    let image = image(1000, 1000);
    let tall = pane(200.0, 800.0);
    let wide = pane(800.0, 200.0);
    let mut viewport = fit_two(image, tall, wide);
    assert!((viewport.scale() - 0.2).abs() < 1e-9);
    assert!((focusforge_gui::viewport::stops_two(image, tall, wide)[0] - 0.1).abs() < 1e-9);
    viewport.resize_two(image, pane(400.0, 800.0), wide);
    assert!(
        (viewport.scale() - 0.2).abs() < 1e-9,
        "wide pane remains reference"
    );
    viewport.resize_two(image, pane(400.0, 800.0), pane(800.0, 400.0));
    assert!(
        (viewport.scale() - 0.4).abs() < 1e-9,
        "sticky Fit follows new smaller Fit"
    );
}

#[test]
fn unequal_pane_matrix_covers_both_anchors_bounds_and_pan_distance() {
    let left = pane(200.0, 300.0);
    let right = pane(400.0, 250.0);
    for image in [image(1000, 1000), image(1200, 1000), image(1000, 1200)] {
        for (gesture, other) in [(left, right), (right, left)] {
            let mut viewport = fit_two(image, left, right);
            let anchor = (gesture.width * 0.52, gesture.height * 0.52);
            let before = viewport.to_source_in(anchor, gesture);
            viewport.zoom_steps_in(3, anchor, image, gesture, other);
            let after = viewport.to_source_in(anchor, gesture);
            assert!(
                ((after.0 - before.0) * viewport.scale()).abs() < 1.0
                    && ((after.1 - before.1) * viewport.scale()).abs() < 1.0,
                "{image:?}, {gesture:?}: cursor anchor drifted from {before:?} to {after:?}"
            );

            let left_centre = viewport.to_source_in((left.width / 2.0, left.height / 2.0), left);
            let right_centre =
                viewport.to_source_in((right.width / 2.0, right.height / 2.0), right);
            assert_eq!(left_centre, right_centre);
            viewport.pan_by_two(-5.0, 7.0, image, left, right);
            let moved = viewport.to_source_in((left.width / 2.0, left.height / 2.0), left);
            assert!((moved.0 - left_centre.0 - 5.0 / viewport.scale()).abs() < 1e-6);
            assert!((moved.1 - left_centre.1 + 7.0 / viewport.scale()).abs() < 1e-6);

            viewport.pan_by_two(-100_000.0, -100_000.0, image, left, right);
            let upper = viewport.to_source_in((right.width / 2.0, right.height / 2.0), right);
            let scale = viewport.scale();
            assert!((upper.0 - (image.width as f64 - 200.0 / (2.0 * scale))).abs() < 1e-6);
            assert!((upper.1 - (image.height as f64 - 250.0 / (2.0 * scale))).abs() < 1e-6);
            viewport.pan_by_two(100_000.0, 100_000.0, image, left, right);
            let lower = viewport.to_source_in((left.width / 2.0, left.height / 2.0), left);
            assert!((lower.0 - 200.0 / (2.0 * scale)).abs() < 1e-6);
            assert!((lower.1 - 250.0 / (2.0 * scale)).abs() < 1e-6);
        }
    }

    let narrow_image = image(300, 1000);
    let mut below_fit = fit_two(narrow_image, left, right);
    below_fit.zoom_steps_in(
        -1,
        (left.width / 2.0, left.height / 2.0),
        narrow_image,
        left,
        right,
    );
    below_fit.pan_by_two(-100_000.0, 100_000.0, narrow_image, left, right);
    let centre = below_fit.to_source_in((left.width / 2.0, left.height / 2.0), left);
    assert_eq!(
        centre.0, 150.0,
        "an axis containing the image stays centred"
    );
}

fn mantis_512_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("fixtures")
        .join("mantis-512")
}

/// A controller with a fixture project loaded and a base-window pane
/// geometry pushed, as `src/main.rs` does after `--open` -- rebuilt on
/// `open_paths`: the fixture's own `frames/` layout (`frame_paths`'
/// redirect) makes it one `Unsaved` group, 512 x 512 image size, read from
/// the frame headers.
fn opened_controller() -> AppController {
    let mut controller = AppController::new();
    common::open_and_settle(&mut controller, &[mantis_512_dir()]);
    controller.set_pane_geometry(
        PaneRect {
            x: 16.0,
            y: 92.0,
            width: 566.0,
            height: 748.0,
            scale_factor: 1.0,
        },
        PaneRect {
            x: 598.0,
            y: 92.0,
            width: 566.0,
            height: 748.0,
            scale_factor: 1.0,
        },
    );
    controller
}

/// A tab that settles after the pane geometry was pushed gets no resize of
/// its own; the draw path's fit is what gives it a viewport.
#[test]
fn a_tab_opened_after_the_geometry_push_fits_on_draw() {
    let mut controller = AppController::new();
    controller.set_pane_geometry(pane(566.0, 748.0), pane(566.0, 748.0));
    common::open_and_settle(&mut controller, &[mantis_512_dir()]);
    assert_eq!(controller.zoom_readout(), "");

    controller.fit_if_unfitted();

    assert!(!controller.zoom_readout().is_empty());
    assert!(controller.frame_draw().is_some());
}

// ---------------------------------------------------------------------
// The model: `crate::viewport`, pure arithmetic.
// ---------------------------------------------------------------------

#[test]
fn zoom_anchors_at_the_cursor() {
    let img = image(1024, 1024);
    let p = pane(512.0, 512.0);
    let anchors = [
        (0.0, 0.0),
        (512.0, 512.0),
        (0.0, 512.0),
        (512.0, 0.0),
        (256.0, 256.0),
        (128.0, 384.0),
    ];

    for anchor in anchors {
        let mut vp = fit(img, p);
        let src_before = vp.to_source_in(anchor, p);
        vp.zoom_steps_in(1, anchor, img, p, p);
        let src_after = vp.to_source_in(anchor, p);
        let drift_x = ((src_after.0 - src_before.0) * vp.scale()).abs();
        let drift_y = ((src_after.1 - src_before.1) * vp.scale()).abs();
        assert!(
            drift_x < 1.0 && drift_y < 1.0,
            "anchor {anchor:?}: drift {drift_x}, {drift_y} screen px"
        );
    }

    // A zoom in followed by the same number of steps out, at the same
    // anchor, returns to the original viewport.
    let anchor = (128.0, 384.0);
    let mut vp = fit(img, p);
    let start = (vp.scale(), vp.to_source_in((0.0, 0.0), p));
    vp.zoom_steps_in(2, anchor, img, p, p);
    vp.zoom_steps_in(-2, anchor, img, p, p);
    assert!((vp.scale() - start.0).abs() < 1e-9, "scale must round-trip");
    let origin = vp.to_source_in((0.0, 0.0), p);
    assert!(
        (origin.0 - start.1.0).abs() < 1e-6 && (origin.1 - start.1.1).abs() < 1e-6,
        "origin must round-trip: got {origin:?}, expected {:?}",
        start.1
    );
}

#[test]
fn zoom_is_bounded_at_both_ends() {
    let img = image(8192, 5464);
    let p = pane(566.0, 748.0);
    let ladder = stops(img, p);
    let anchor = (283.0, 374.0);

    let mut low = fit(img, p);
    low.zoom_steps_in(-40, anchor, img, p, p);
    assert!((low.scale() - ladder[0]).abs() < 1e-9);
    assert!(low.at_min(img, p));

    let mut high = fit(img, p);
    high.zoom_steps_in(40, anchor, img, p, p);
    assert!((high.scale() - *ladder.last().unwrap()).abs() < 1e-9);
    assert!(high.at_max(img, p));
}

#[test]
fn zoom_cluster_steps_the_ladder() {
    let mut controller = opened_controller();
    let start = controller.zoom_readout();

    controller.zoom_in();
    let after_in = controller.zoom_readout();
    assert_ne!(start, after_in, "zoom_in must change the readout");

    controller.zoom_out();
    assert_eq!(
        controller.zoom_readout(),
        start,
        "zoom_out after zoom_in must return to the start"
    );

    controller.fit();
    assert_eq!(controller.zoom_readout(), start);
}

#[test]
fn wheel_steps_one_stop_per_detent() {
    let mut controller = opened_controller();
    let start = controller.zoom_readout();

    controller.wheel(0.0, 60.0, 100.0, 100.0, NONE);
    let after_detent = controller.zoom_readout();
    assert_ne!(start, after_detent, "one detent must step the ladder");

    controller.fit();
    controller.wheel(0.0, 20.0, 100.0, 100.0, NONE);
    controller.wheel(0.0, 20.0, 100.0, 100.0, NONE);
    controller.wheel(0.0, 20.0, 100.0, 100.0, NONE);
    assert_eq!(
        controller.zoom_readout(),
        after_detent,
        "three 20px deltas must accumulate into exactly one stop"
    );

    controller.fit();
    controller.wheel(0.0, 30.0, 100.0, 100.0, NONE);
    assert_eq!(
        controller.zoom_readout(),
        start,
        "a lone 30px delta must change nothing"
    );
}

#[test]
fn reaching_a_bound_is_visible() {
    let mut controller = opened_controller();
    assert!(!controller.at_min_zoom());

    for _ in 0..40 {
        controller.wheel(0.0, -60.0, 283.0, 374.0, NONE);
    }
    assert!(controller.at_min_zoom());
    let bound = controller.zoom_readout();

    controller.wheel(0.0, -60.0, 283.0, 374.0, NONE);
    assert_eq!(
        controller.zoom_readout(),
        bound,
        "wheeling further at the bound must not change the readout"
    );
    assert!(controller.at_min_zoom());

    for _ in 0..80 {
        controller.wheel(0.0, 60.0, 283.0, 374.0, NONE);
    }
    assert!(controller.at_max_zoom());
    let max_bound = controller.zoom_readout();
    controller.wheel(0.0, 60.0, 283.0, 374.0, NONE);
    assert_eq!(controller.zoom_readout(), max_bound);
    assert!(controller.at_max_zoom());
}

#[test]
fn unequal_panes_use_smaller_fit_for_controller_readout_and_bounds() {
    let mut controller = opened_controller();
    let tall = pane(200.0, 800.0);
    let wide = pane(800.0, 200.0);
    controller.set_pane_geometry(tall, wide);
    controller.fit();

    assert_eq!(controller.zoom_readout(), "39.1%");
    assert!(!controller.at_min_zoom());
    assert!(!controller.at_max_zoom());

    controller.zoom_out();
    assert!(controller.at_min_zoom());
    let minimum = controller.zoom_readout();
    controller.zoom_out();
    assert_eq!(controller.zoom_readout(), minimum);

    for _ in 0..40 {
        controller.zoom_in();
    }
    assert!(controller.at_max_zoom());
    let maximum = controller.zoom_readout();
    controller.zoom_in();
    assert_eq!(controller.zoom_readout(), maximum);
}

#[test]
fn fit_shows_the_whole_image() {
    for (w, h) in [(512u32, 512u32), (64u32, 64u32)] {
        let img = image(w, h);
        let p = pane(566.0, 748.0);
        let vp = fit(img, p);
        let draw = vp
            .draw(img, p)
            .expect("fit must always have something to draw");
        assert_eq!(
            draw.src,
            (0, 0, w, h),
            "fit must show the whole image at {w}x{h}"
        );

        let cx = draw.dst.0 + draw.dst.2 / 2.0;
        let cy = draw.dst.1 + draw.dst.3 / 2.0;
        assert!(
            (cx - p.width / 2.0).abs() < 1.0,
            "must be centred horizontally"
        );
        assert!(
            (cy - p.height / 2.0).abs() < 1.0,
            "must be centred vertically"
        );
    }

    // A fit that exceeds 500% is kept rather than capped -- the cap applies
    // to the wheel ladder only.
    let img = image(64, 64);
    let p = pane(566.0, 748.0);
    let vp = fit(img, p);
    assert!(
        vp.scale() > 5.0,
        "fit on a small image must exceed the wheel's 500% cap, got {}",
        vp.scale()
    );
}

#[test]
fn pan_is_clamped() {
    let img = image(1024, 1024);
    let p = pane(512.0, 512.0);

    // Below fit: pinned centred, does not move at all.
    let mut vp = fit(img, p);
    vp.zoom_steps_in(-1, (256.0, 256.0), img, p, p);
    let before = vp.to_source_in((0.0, 0.0), p);
    vp.pan_by_two(1000.0, 1000.0, img, p, p);
    assert_eq!(
        vp.to_source_in((0.0, 0.0), p),
        before,
        "below fit the image must not move at all"
    );

    // Above fit: dragging hard toward a corner stops with the pane still
    // inside the image.
    let mut vp = fit(img, p);
    vp.zoom_steps_in(3, (256.0, 256.0), img, p, p);
    let scale = vp.scale();
    let visible_w = p.width as f64 / scale;
    let visible_h = p.height as f64 / scale;

    vp.pan_by_two(-100_000.0, -100_000.0, img, p, p);
    let (ox, oy) = vp.to_source_in((0.0, 0.0), p);
    assert!(
        ox >= -1e-6 && oy >= -1e-6,
        "origin must stay non-negative: {ox}, {oy}"
    );
    assert!(ox + visible_w <= img.width as f64 + 1e-6);
    assert!(oy + visible_h <= img.height as f64 + 1e-6);

    vp.pan_by_two(100_000.0, 100_000.0, img, p, p);
    let (ox2, oy2) = vp.to_source_in((0.0, 0.0), p);
    assert!(ox2 + visible_w <= img.width as f64 + 1e-6);
    assert!(oy2 + visible_h <= img.height as f64 + 1e-6);
    assert!(ox2 >= -1e-6 && oy2 >= -1e-6);
}

#[test]
fn panes_share_one_viewport() {
    let mut controller = opened_controller();

    // Cursor over the left pane (x in [16, 582]).
    controller.wheel(0.0, 60.0, 100.0, 100.0, NONE);
    let draw_left = controller.frame_draw().expect("a project is open");

    controller.fit();

    // Cursor over the right pane (x in [598, 1164]), at the same pane-local
    // offset as the left-pane cursor above (both panes are the same size,
    // offset only by `x`) -- must resolve through the same one viewport.
    controller.wheel(0.0, 60.0, 682.0, 100.0, NONE);
    let draw_right = controller.frame_draw().expect("a project is open");

    assert_eq!(
        draw_left, draw_right,
        "one viewport must respond identically regardless of which pane the cursor is over"
    );

    // Structural: `pixelated` is one shared property read by both `FFPane`s
    // in `ui/shell/canvas.slint`; `image-*` is the right pane's own
    // (composite/Z-Map) extent and `frame-image-*` the left pane's own,
    // each driven by that one viewport but naming its own pane's `ImageSize`.
    let canvas_slint =
        fs::read_to_string(common::ui_dir().join("shell").join("canvas.slint")).unwrap();
    let needle = "pixelated: Shell.pixelated";
    // The brush cursor's own `preview-pixelated: Shell.pixelated` is another
    // property and is not a pane's.
    let count = canvas_slint
        .lines()
        .filter(|line| line.trim_start().starts_with(needle))
        .count();
    assert_eq!(
        count, 2,
        "pixelated must be forwarded identically to both panes, found {count} occurrence(s)"
    );
    for prop in ["image-x", "image-y", "image-w", "image-h"] {
        let right_needle = format!("{prop}: Shell.{prop}");
        let left_needle = format!("{prop}: Shell.frame-{prop}");
        assert_eq!(
            canvas_slint.matches(right_needle.as_str()).count(),
            1,
            "the right pane must bind its own {prop} exactly once"
        );
        assert_eq!(
            canvas_slint.matches(left_needle.as_str()).count(),
            1,
            "the left pane must bind its own frame-{prop} exactly once"
        );
    }
}

/// One viewport drives two extents at once: the frame pane's own size and a
/// composite cropped smaller on both axes, by an odd number of pixels each.
/// A zoom taken over the frame pane keeps that source point registered
/// under the cursor there, and both panes' draws report the same scale.
#[test]
fn two_pane_sizes_share_one_viewport() {
    let frame_size = image(1024, 1024);
    let plane_size = image(1024 - 7, 1024 - 5);
    let p = pane(512.0, 512.0);
    let anchor = (233.0, 177.0);

    let mut vp = fit(frame_size, p);
    let src_before = vp.to_source_in(anchor, p);
    vp.zoom_steps_in(2, anchor, frame_size, p, p);
    let src_after = vp.to_source_in(anchor, p);
    let drift_x = ((src_after.0 - src_before.0) * vp.scale()).abs();
    let drift_y = ((src_after.1 - src_before.1) * vp.scale()).abs();
    assert!(
        drift_x < 1.0 && drift_y < 1.0,
        "the anchor point must stay under the cursor in the pane it was taken in: \
         drift {drift_x}, {drift_y} screen px"
    );

    let frame_draw = vp
        .draw(frame_size, p)
        .expect("the frame pane must have something to draw");
    let plane_draw = vp
        .draw(plane_size, p)
        .expect("the plane pane must have something to draw");

    let scale_of = |d: &focusforge_gui::viewport::PaneDraw| d.dst.2 as f64 / d.src.2 as f64;
    assert!(
        (scale_of(&frame_draw) - scale_of(&plane_draw)).abs() < 1e-6,
        "both panes must draw at the same one scale: {} vs {}",
        scale_of(&frame_draw),
        scale_of(&plane_draw)
    );
    assert_eq!(
        frame_draw.pixelated, plane_draw.pixelated,
        "both panes must cross the pixelated threshold together"
    );
}

#[test]
fn gestures_come_from_the_input_map() {
    let canvas_slint =
        fs::read_to_string(common::ui_dir().join("shell").join("canvas.slint")).unwrap();
    assert_eq!(canvas_slint.matches("scroll-event(").count(), 1);
    assert_eq!(canvas_slint.matches("pointer-event(").count(), 1);
    assert_eq!(canvas_slint.matches("moved =>").count(), 1);

    // `ff_slider.slint`'s drag, `ff_scrollbar.slint`'s drag and
    // `settings_panel.slint`'s scroll are each a one-line forward to
    // `AppController`, the same as the canvas's own gesture table -- this
    // single-dispatch-point rule governs the canvas's rebindable zoom/pan/
    // drag gestures specifically, not every interactive widget in the crate.
    // Every modal scrim, the Projects, calculator and function search overlays'
    // backgrounds and the covers over a fading or folding element swallow the
    // wheel with a bare `accept`, forwarding nothing. The text field's
    // `pointer-event` only drops its keyboard-focus flag.
    let raw_gesture_callback_exceptions = [
        "canvas.slint",
        "comparison_window.slint",
        "tab_strip.slint",
        "ff_window_bar.slint",
        "ff_slider.slint",
        "ff_scrollbar.slint",
        "ff_text_field.slint",
        "settings_panel.slint",
        "images_panel.slint",
        "checkpoint_panel.slint",
        "ff_image_row.slint",
        "ff_project_card.slint",
        "gallery.slint",
        "ff_manifest_list.slint",
        "ff_modal_panel.slint",
        "ff_appear.slint",
        "ff_unfold.slint",
        "projects_overlay.slint",
        "calculator_overlay.slint",
        "rig_overlay.slint",
        "analytics_overlay.slint",
        "function_search.slint",
    ];
    for path in common::find_slint_files(&common::ui_dir()) {
        if path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|name| raw_gesture_callback_exceptions.contains(&name))
        {
            continue;
        }
        let contents = fs::read_to_string(&path).unwrap();
        for needle in ["scroll-event(", "pointer-event(", "moved =>"] {
            assert!(
                !contents.contains(needle),
                "{}: declares {needle}",
                path.display()
            );
        }
    }

    for path in common::find_rust_files(&common::src_dir()) {
        if path.file_name().and_then(|n| n.to_str()) == Some("controller.rs") {
            continue;
        }
        let contents = fs::read_to_string(&path).unwrap();
        let code = common::strip_line_comments(&contents);
        assert!(
            !code.contains(".action("),
            "{}: maps a gesture to an Action outside the dispatch point",
            path.display()
        );
    }
}

#[test]
fn readout_tracks_the_viewport() {
    let img = image(1024, 1024);
    let p = pane(512.0, 512.0);

    let vp = fit(img, p);
    assert_eq!(vp.readout(), "50%");

    let mut vp = vp;
    vp.zoom_steps_in(-1, (256.0, 256.0), img, p, p);
    assert_eq!(vp.readout(), "25%");

    vp.zoom_steps_in(2, (256.0, 256.0), img, p, p);
    assert_eq!(vp.readout(), "67%");

    let big = image(8192, 5464);
    let bp = pane(566.0, 748.0);
    let mut max = fit(big, bp);
    for _ in 0..40 {
        max.zoom_steps_in(1, (283.0, 374.0), big, bp, bp);
    }
    assert_eq!(max.readout(), "500%");
}

#[test]
fn resize_is_sticky_at_fit() {
    let img = image(8192, 5464);
    let base = pane(566.0, 748.0);
    let min_pane = pane(446.0, 608.0);

    // At fit: re-fits to the new pane.
    let mut vp = fit(img, base);
    vp.resize(img, min_pane);
    let refit = fit(img, min_pane);
    assert!((vp.scale() - refit.scale()).abs() < 1e-9);
    assert_eq!(
        vp.to_source_in((0.0, 0.0), min_pane),
        refit.to_source_in((0.0, 0.0), min_pane)
    );

    // Not at fit: scale kept, offset re-clamped.
    let mut vp2 = fit(img, base);
    vp2.zoom_steps_in(2, (283.0, 374.0), img, base, base);
    let scale_before = vp2.scale();
    vp2.resize(img, min_pane);
    assert!(
        (vp2.scale() - scale_before).abs() < 1e-9,
        "a deliberate zoom must survive a resize"
    );

    // A scale that falls below the new pane's minimum is raised to it.
    let mut vp3 = fit(img, base);
    vp3.zoom_steps_in(-1, (283.0, 374.0), img, base, base);
    let bigger = pane(1132.0, 1496.0);
    vp3.resize(img, bigger);
    let new_min = stops(img, bigger)[0];
    assert!(
        (vp3.scale() - new_min).abs() < 1e-9,
        "a scale below the new minimum must be raised to it"
    );
}

/// Every ladder stop, lowest first.
fn every_stop(img: ImageSize, p: PaneRect) -> Vec<focusforge_gui::viewport::Viewport> {
    let centre = (p.width / 2.0, p.height / 2.0);
    let mut vp = fit(img, p);
    vp.zoom_steps_in(-100, centre, img, p, p);
    let mut out = vec![vp];
    for _ in 1..stops(img, p).len() {
        vp.zoom_steps_in(1, centre, img, p, p);
        out.push(vp);
    }
    out
}

#[test]
fn step_follows_the_scale_on_every_stop() {
    for (img, p) in [
        (image(8192, 5464), pane(566.0, 748.0)),
        (image(1024, 1024), pane(512.0, 512.0)),
    ] {
        for vp in every_stop(img, p) {
            let draw = vp.draw(img, p).expect("every stop draws");
            let scale = vp.scale();
            let step = draw.step.get();
            let (ew, eh) = draw.extent();
            if scale >= 1.0 {
                assert_eq!(step, 1, "at {} the step must be 1", vp.readout());
                continue;
            }
            assert_eq!(
                step,
                ((1.0 / scale) + 1e-6).floor().max(1.0) as u32,
                "at {}",
                vp.readout()
            );
            // At least one sample per pane pixel, under twice the pane per axis.
            assert!(ew as f32 >= draw.dst.2 - 1e-3, "at {}", vp.readout());
            assert!(eh as f32 >= draw.dst.3 - 1e-3, "at {}", vp.readout());
            assert!((ew as f32) < 2.0 * draw.dst.2 + 1.0, "at {}", vp.readout());
            assert!((eh as f32) < 2.0 * draw.dst.3 + 1.0, "at {}", vp.readout());
        }
    }
}

#[test]
fn step_lands_on_whole_numbers_at_the_half_and_quarter_stops() {
    let img = image(1024, 1024);
    let p = pane(512.0, 512.0);
    let vp = fit(img, p);
    assert_eq!(vp.readout(), "50%");
    assert_eq!(vp.draw(img, p).unwrap().step.get(), 2);
    let mut vp = vp;
    vp.zoom_steps_in(-1, (256.0, 256.0), img, p, p);
    assert_eq!(vp.readout(), "25%");
    assert_eq!(vp.draw(img, p).unwrap().step.get(), 4);
}

#[test]
fn step_texels_overshoot_the_rect_by_under_one_step() {
    for (img, p) in [
        (image(8192, 5464), pane(566.0, 748.0)),
        (image(1017, 1019), pane(512.0, 512.0)),
    ] {
        for vp in every_stop(img, p) {
            let draw = vp.draw(img, p).unwrap();
            let step = draw.step.get();
            let (ew, eh) = draw.extent();
            let (_, _, sw, sh) = draw.src;
            assert!(
                ew * step >= sw && ew * step - sw < step,
                "at {}",
                vp.readout()
            );
            assert!(
                eh * step >= sh && eh * step - sh < step,
                "at {}",
                vp.readout()
            );
            // Under one logical pixel on screen.
            assert!(((ew * step - sw) as f64 * vp.scale()) < 1.0);
            assert!(((eh * step - sh) as f64 * vp.scale()) < 1.0);
        }
    }
}

#[test]
fn step_leaves_the_rect_as_it_is_at_and_above_one_to_one() {
    let img = image(8192, 5464);
    let p = pane(566.0, 748.0);
    for vp in every_stop(img, p) {
        let pct = vp.readout();
        if pct != "100 %" && pct != "200 %" {
            continue;
        }
        let draw = vp.draw(img, p).unwrap();
        assert_eq!(draw.step.get(), 1);
        assert_eq!(draw.extent(), (draw.src.2, draw.src.3));
        let (ox, oy) = vp.to_source_in((0.0, 0.0), p);
        let s = vp.scale();
        let x1 = (ox + p.width as f64 / s).min(8192.0).ceil();
        let y1 = (oy + p.height as f64 / s).min(5464.0).ceil();
        let (sx0, sy0) = (ox.max(0.0).floor(), oy.max(0.0).floor());
        assert_eq!(
            draw.src,
            (sx0 as u32, sy0 as u32, (x1 - sx0) as u32, (y1 - sy0) as u32),
            "at {pct}"
        );
        assert_eq!(
            draw.dst,
            (
                ((sx0 - ox) * s) as f32,
                ((sy0 - oy) * s) as f32,
                ((x1 - sx0) * s) as f32,
                ((y1 - sy0) * s) as f32
            ),
            "at {pct}"
        );
    }
}

/// The storage binding (128 MiB) and the 1-D dispatch ceiling
/// (65,535 workgroups of 64) that an undecimated fit draw of 8192 x 5464
/// exceeds: 268,566,528 bytes, 44,761,088 texels.
#[test]
fn step_keeps_the_fit_upload_under_the_device_limits() {
    let img = image(8192, 5464);
    for p in [pane(566.0, 377.0), pane(1920.0, 1080.0)] {
        let draw = fit(img, p).draw(img, p).unwrap();
        let (ew, eh) = draw.extent();
        let texels = ew as u64 * eh as u64;
        assert!(
            texels * 3 * 2 < 128 * 1024 * 1024,
            "{p:?}: {ew}x{eh} packs to {} bytes",
            texels * 6
        );
        assert!(texels < 4_194_240, "{p:?}: {texels} texels");
    }
}

#[test]
fn drag_moves_end_at_the_summed_pan() {
    let mut stepped = opened_controller();
    let mut whole = opened_controller();
    for c in [&mut stepped, &mut whole] {
        c.zoom_in();
        c.zoom_in();
        c.pointer(PointerKind::Down, Button::Middle, 300.0, 400.0, NONE);
    }
    let before = whole.frame_draw().unwrap();
    let (mut x, mut y) = (300.0f32, 400.0f32);
    for i in 0..60 {
        x += if i % 3 == 0 { 2.0 } else { -0.5 };
        y += if i % 2 == 0 { 1.0 } else { -0.5 };
        stepped.pointer_moved(x, y);
    }
    whole.pointer_moved(x, y);
    let a = stepped.frame_draw().unwrap();
    let b = whole.frame_draw().unwrap();
    assert_eq!(a.src, b.src);
    for (p, q) in [(a.dst.0, b.dst.0), (a.dst.1, b.dst.1)] {
        assert!((p - q).abs() < 1e-3, "{:?} vs {:?}", a.dst, b.dst);
    }
    assert_ne!(before.dst, b.dst, "the drag must have moved the view");
}

#[test]
fn rendering_switches_at_one_to_one() {
    let img = image(1024, 1024);
    let p = pane(512.0, 512.0);

    let vp = fit(img, p); // 50%, below 100
    assert!(
        !vp.draw(img, p).unwrap().pixelated,
        "below 100% must be smooth"
    );

    let mut vp = vp;
    vp.zoom_steps_in(2, (256.0, 256.0), img, p, p); // 50 -> 67 -> 100
    assert_eq!(vp.readout(), "100%");
    assert!(
        vp.draw(img, p).unwrap().pixelated,
        "at or above 100% must be pixelated"
    );
}

// ---------------------------------------------------------------------
// Trackpad scroll pans; the wheel keeps its bindings.
// ---------------------------------------------------------------------

/// An editor over a finished 64 px stack, its panes of unequal size.
fn editor_with_unequal_panes(name: &str) -> AppController {
    let mut controller = common::editor_controller(name);
    controller.set_pane_geometry(
        PaneRect {
            x: 0.0,
            y: 0.0,
            width: 40.0,
            height: 30.0,
            scale_factor: 1.0,
        },
        PaneRect {
            x: 100.0,
            y: 0.0,
            width: 50.0,
            height: 36.0,
            scale_factor: 1.0,
        },
    );
    controller
}

/// [`editor_with_unequal_panes`] zoomed until the image overflows both.
fn zoomed_editor(name: &str) -> AppController {
    let mut controller = editor_with_unequal_panes(name);
    for _ in 0..5 {
        controller.zoom_in();
    }
    controller
}

/// Where the image's own origin lands in its pane, in logical pixels.
fn origin(draw: PaneDraw) -> (f32, f32) {
    let scale = draw.dst.2 / draw.src.2 as f32;
    (
        draw.dst.0 - draw.src.0 as f32 * scale,
        draw.dst.1 - draw.src.1 as f32 * scale,
    )
}

/// The input events among `events`, draining it.
fn inputs(events: &std::sync::Mutex<Vec<ShellEvent>>) -> Vec<ActionEvent> {
    events
        .lock()
        .unwrap()
        .drain(..)
        .filter_map(|event| match event {
            ShellEvent::Input(input) => Some(input),
            _ => None,
        })
        .collect()
}

#[test]
fn trackpad_scroll_pans_the_view_by_the_delta() {
    let mut c = zoomed_editor("trackpad_pan");
    let events = common::record_events(&mut c);
    let brush = c.brush_toolbar_view().size;
    let readout = c.zoom_readout();

    // `None` is the main window at that cursor; `Some` a comparison window.
    let targets = [
        (None, (20.0, 15.0)),
        (None, (120.0, 18.0)),
        (Some(PaneSource::Composite), (25.0, 18.0)),
        (Some(PaneSource::Frame), (20.0, 15.0)),
    ];
    for (pane, (x, y)) in targets {
        for (dx, dy) in [(7.0, 0.0), (0.0, -5.5), (-6.25, 4.5)] {
            let label = format!("{pane:?} at {x},{y} by {dx},{dy}");
            let before = [c.frame_draw().unwrap(), c.plane_draw().unwrap()].map(origin);

            c.set_scroll_from_trackpad(Some(1.0));
            match pane {
                Some(pane) => c.wheel_for_pane(pane, dx, dy, x, y, NONE),
                None => c.wheel(dx, dy, x, y, NONE),
            }

            let after = [c.frame_draw().unwrap(), c.plane_draw().unwrap()].map(origin);
            for (a, b) in after.into_iter().zip(before) {
                assert!(
                    (a.0 - b.0 - dx).abs() < 1e-3 && (a.1 - b.1 - dy).abs() < 1e-3,
                    "{label}: moved from {b:?} to {a:?}"
                );
            }
            assert_eq!(
                inputs(&events),
                [ActionEvent::Update {
                    action: Action::Pan,
                    dx,
                    dy
                }],
                "{label}"
            );
            assert_eq!(c.zoom_readout(), readout, "{label}");
            assert_eq!(c.brush_toolbar_view().size, brush, "{label}");
        }
    }
}

#[test]
fn trackpad_scroll_pans_by_its_share_of_the_delta() {
    let mut c = zoomed_editor("trackpad_pan_share");
    let events = common::record_events(&mut c);

    c.set_scroll_from_trackpad(Some(0.25));
    c.wheel(28.0, -22.0, 20.0, 15.0, NONE);

    assert_eq!(
        inputs(&events),
        [ActionEvent::Update {
            action: Action::Pan,
            dx: 7.0,
            dy: -5.5
        }]
    );
}

/// Resting fingers send a zero delta, which must not end a fitted view.
#[test]
fn trackpad_scroll_with_no_movement_leaves_a_fitted_view_fitted() {
    let mut rested = editor_with_unequal_panes("trackpad_rest");
    let mut untouched = editor_with_unequal_panes("trackpad_rest_control");
    let events = common::record_events(&mut rested);

    rested.set_scroll_from_trackpad(Some(1.0));
    rested.wheel(0.0, 0.0, 20.0, 15.0, NONE);
    assert_eq!(inputs(&events), []);

    for c in [&mut rested, &mut untouched] {
        c.set_pane_geometry(pane(200.0, 160.0), pane(200.0, 160.0));
    }
    assert_eq!(rested.zoom_readout(), untouched.zoom_readout());
}

#[test]
fn trackpad_scroll_with_a_modifier_keeps_the_wheel_binding() {
    let ctrl = Modifiers { ctrl: true, ..NONE };
    let shift = Modifiers {
        shift: true,
        ..NONE
    };
    let alt = Modifiers { alt: true, ..NONE };
    for mode in [ShellMode::Stacking, ShellMode::Editor] {
        let mut c = AppController::new_with_mode_for_test(mode);
        let events = common::record_events(&mut c);
        for mods in [ctrl, shift, alt] {
            for (dx, dy) in [(0.0, 60.0), (60.0, 0.0)] {
                c.wheel(dx, dy, 0.0, 0.0, mods);
                let wheel = inputs(&events);
                c.set_scroll_from_trackpad(Some(1.0));
                c.wheel(dx, dy, 0.0, 0.0, mods);
                assert_eq!(inputs(&events), wheel, "{mode:?} {mods:?} by {dx},{dy}");
                // The comparison says nothing unless the wheel fires: a vertical
                // delta does with Ctrl and with Shift.
                if dy != 0.0 && !mods.alt {
                    assert!(!wheel.is_empty(), "{mode:?} {mods:?}");
                }
            }
        }
    }
}

#[test]
fn scroll_without_a_source_is_a_wheel() {
    let mut c = zoomed_editor("scroll_without_source");
    let events = common::record_events(&mut c);
    let wheel = ActionEvent::Fired {
        action: Action::ZoomAtCursor,
        steps: -60.0,
    };

    c.wheel(0.0, -60.0, 20.0, 15.0, NONE);
    assert_eq!(
        inputs(&events),
        std::slice::from_ref(&wheel),
        "on a fresh controller"
    );

    c.set_scroll_from_trackpad(Some(1.0));
    c.wheel(3.0, 4.0, 20.0, 15.0, NONE);
    inputs(&events);
    c.wheel(0.0, -60.0, 20.0, 15.0, NONE);
    assert_eq!(inputs(&events), [wheel], "after a trackpad scroll");
}

// tier: synthetic; layer: GUI controller
#[test]
fn trackpad_off_scroll_acts_as_the_wheel() {
    let mut marked = zoomed_editor("trackpad_off_marked");
    let mut wheel = zoomed_editor("trackpad_off_wheel");
    marked.set_trackpad_gestures(false);
    let marked_events = common::record_events(&mut marked);
    let wheel_events = common::record_events(&mut wheel);
    let view = |c: &AppController| {
        (
            [c.frame_draw().unwrap(), c.plane_draw().unwrap()].map(origin),
            c.zoom_readout(),
            c.brush_toolbar_view().size,
        )
    };

    let targets = [
        (None, (20.0, 15.0)),
        (None, (120.0, 18.0)),
        (Some(PaneSource::Composite), (25.0, 18.0)),
        (Some(PaneSource::Frame), (20.0, 15.0)),
    ];
    let held = [
        NONE,
        Modifiers {
            shift: true,
            ..NONE
        },
        Modifiers { ctrl: true, ..NONE },
        Modifiers { alt: true, ..NONE },
    ];
    for (pane, (x, y)) in targets {
        for mods in held {
            for share in [1.0, 0.25] {
                for (dx, dy) in [(7.0, 0.0), (0.0, -60.0), (-6.25, 4.5), (0.0, 60.0)] {
                    let label = format!("{pane:?}, {mods:?}, share {share}, by {dx},{dy}");
                    marked.set_scroll_from_trackpad(Some(share));
                    for c in [&mut marked, &mut wheel] {
                        match pane {
                            Some(pane) => c.wheel_for_pane(pane, dx, dy, x, y, mods),
                            None => c.wheel(dx, dy, x, y, mods),
                        }
                    }
                    assert_eq!(inputs(&marked_events), inputs(&wheel_events), "{label}");
                    assert_eq!(view(&marked), view(&wheel), "{label}");
                }
            }
        }
    }
}

#[test]
fn trackpad_scroll_is_blocked_under_a_modal() {
    let mut c = zoomed_editor("trackpad_blocked");
    let events = common::record_events(&mut c);
    let before = c.frame_draw().unwrap();

    c.open_settings();
    assert!(c.canvas_blocked());
    c.set_scroll_from_trackpad(Some(1.0));
    c.wheel(7.0, -5.0, 20.0, 15.0, NONE);
    assert_eq!(inputs(&events), []);
    assert_eq!(c.frame_draw().unwrap(), before);

    // The blocked scroll's source does not carry over to the next one.
    c.close_settings();
    c.wheel(0.0, -60.0, 20.0, 15.0, NONE);
    assert_eq!(
        inputs(&events),
        [ActionEvent::Fired {
            action: Action::ZoomAtCursor,
            steps: -60.0
        }]
    );
}

// ---------------------------------------------------------------------
// Wheel input repaints through the pointer gate, in an installed window.
// ---------------------------------------------------------------------

/// Three wheel notches arrive before the event loop turns: the window still
/// shows the old readout, and the next zero-delay turn publishes the final
/// viewport once.
#[test]
fn wheel_repaints_once_on_the_next_idle_turn() {
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    common::init_window_backend();
    let app = focusforge_gui::AppWindow::new().expect("the window builds");
    let controller = Arc::new(Mutex::new(opened_controller()));
    let canvas = common::empty_canvas();
    let _installed = focusforge_gui::bridge::install(
        &app,
        controller.clone(),
        canvas.clone(),
        std::rc::Rc::new(std::cell::RefCell::new(None)),
    );
    focusforge_gui::bridge::repaint(&app, &controller, &canvas);
    let fitted = app.global::<Shell>().get_zoom_readout().to_string();
    assert!(!fitted.is_empty(), "a repaint publishes the fit readout");

    for _ in 0..3 {
        app.global::<Shell>()
            .invoke_canvas_scrolled(0.0, 60.0, 100.0, 100.0, false, false, false);
    }

    assert_eq!(
        app.global::<Shell>().get_zoom_readout().as_str(),
        fitted,
        "the wheel does not repaint before the event loop turns"
    );
    i_slint_backend_testing::mock_elapsed_time(Duration::ZERO);
    let final_readout = controller.lock().unwrap().zoom_readout();
    assert_ne!(final_readout, fitted, "the wheel zoomed the viewport");
    assert_eq!(
        app.global::<Shell>().get_zoom_readout().as_str(),
        final_readout
    );
}

// ---------------------------------------------------------------------
// Preview placement: where a retained texture lands under a new view.
// ---------------------------------------------------------------------

fn close(a: (f32, f32, f32, f32), b: (f32, f32, f32, f32), label: &str) {
    let pairs = [(a.0, b.0), (a.1, b.1), (a.2, b.2), (a.3, b.3)];
    for (got, want) in pairs {
        assert!((got - want).abs() < 0.01, "{label}: {a:?} vs {b:?}");
    }
}

#[test]
fn place_matches_dst_for_its_own_src() {
    let cases = [
        (image(8192, 5464), pane(566.0, 748.0)),
        (image(1023, 769), pane(512.0, 512.0)),
    ];
    for (img, p) in cases {
        let ladder = stops(img, p);
        let mut vp = fit(img, p);
        for (index, _) in ladder.iter().enumerate() {
            let draw = vp.draw(img, p).expect("a fitted viewport draws");
            assert_eq!(
                draw.place(draw.src),
                draw.dst,
                "{img:?} {p:?} stop {index}: a texture on its own src sits at dst"
            );
            vp.zoom_steps_in(1, (p.width / 3.0, p.height / 3.0), img, p, p);
            vp.pan_by_two(13.0, -9.0, img, p, p);
        }
    }
}

/// The backdrop is the whole image placed through the live view: at every
/// ladder stop and at each pan limit it covers the exact texture's rect and
/// every pane pixel inside the image, and its texture never outgrows the pane.
#[test]
fn backdrop_covers_the_visible_image_at_every_stop() {
    let cases = [
        (image(8192, 5464), pane(566.0, 748.0)),
        (image(300, 200), pane(566.0, 748.0)),
        (image(1, 4000), pane(566.0, 748.0)),
    ];
    for (img, p) in cases {
        let back = backdrop_draw(img, p).expect("a non-empty image and pane draw a backdrop");
        assert_eq!(back.src, (0, 0, img.width, img.height), "the whole image");
        let (ew, eh) = back.extent();
        assert!(
            ew as f32 <= p.width && eh as f32 <= p.height,
            "{img:?} {p:?}: the backdrop texture {ew}x{eh} fits the pane"
        );

        let mut views = Vec::new();
        let mut vp = fit(img, p);
        for _ in stops(img, p) {
            views.push((vp, "stop"));
            for (dx, dy) in [(1.0e6, 0.0), (-1.0e6, 0.0), (0.0, 1.0e6), (0.0, -1.0e6)] {
                let mut panned = vp;
                panned.pan_by_two(dx, dy, img, p, p);
                views.push((panned, "pan limit"));
            }
            vp.zoom_steps_in(1, (p.width / 3.0, p.height / 3.0), img, p, p);
        }
        for (vp, what) in views {
            let draw = vp.draw(img, p).expect("a fitted viewport draws");
            assert_eq!(draw.place(draw.src), draw.dst, "the exact placement holds");
            let placed = draw.place(back.src);
            let (ox, oy) = vp.to_source_in((0.0, 0.0), p);
            let s = vp.scale();
            close(
                placed,
                (
                    (-ox * s) as f32,
                    (-oy * s) as f32,
                    (f64::from(img.width) * s) as f32,
                    (f64::from(img.height) * s) as f32,
                ),
                &format!("{img:?} {what} at {}: the whole image's rect", vp.readout()),
            );
            let (x, y, w, h) = draw.dst;
            let (bx, by, bw, bh) = placed;
            let eps = 0.01;
            assert!(
                bx <= x + eps && by <= y + eps && bx + bw >= x + w - eps && by + bh >= y + h - eps,
                "{img:?} {what} at {}: {placed:?} covers the exact rect {:?}",
                vp.readout(),
                draw.dst
            );
        }
    }
}

#[test]
fn place_follows_a_pan_by_whole_pixels() {
    let img = image(2048, 1536);
    let p = pane(566.0, 748.0);
    let mut vp = fit(img, p);
    while (vp.scale() - 1.0).abs() > 1e-9 {
        vp.zoom_steps_in(1, (0.0, 0.0), img, p, p);
    }
    vp.pan_by_two(-300.0, -300.0, img, p, p);
    let before = vp.draw(img, p).expect("draws at 100 %");

    vp.pan_by_two(-7.0, 5.0, img, p, p);
    let panned = vp.draw(img, p).expect("draws after the pan");
    let (x, y, w, h) = before.dst;
    close(
        panned.place(before.src),
        (x - 7.0, y + 5.0, w, h),
        "the retained rect follows the pan",
    );

    vp.zoom_steps_in(1, (100.0, 100.0), img, p, p);
    let zoomed = vp.draw(img, p).expect("draws after a ladder step");
    let (ox, oy) = vp.to_source_in((0.0, 0.0), p);
    let scale = vp.scale();
    let (sx, sy, sw, sh) = before.src;
    close(
        zoomed.place(before.src),
        (
            ((f64::from(sx) - ox) * scale) as f32,
            ((f64::from(sy) - oy) * scale) as f32,
            (f64::from(sw) * scale) as f32,
            (f64::from(sh) * scale) as f32,
        ),
        "the retained rect scales with the zoom",
    );
}

#[test]
fn stale_coverage_can_extend_past_the_current_crop_during_a_pan() {
    let img = image(512, 512);
    let p = pane(600.0, 400.0);
    let mut vp = fit(img, p);
    while (vp.scale() - 2.0).abs() > 1e-9 {
        vp.zoom_steps_in(1, (p.width / 2.0, p.height / 2.0), img, p, p);
    }
    let before = vp.draw(img, p).expect("the zoomed viewport draws");
    vp.pan_by_two(-16.0, 0.0, img, p, p);
    let current = vp.draw(img, p).expect("the panned viewport draws");
    let retained = current.place(before.src);

    assert!(
        retained.0 < current.dst.0 || retained.0 + retained.2 > current.dst.0 + current.dst.2,
        "without a current-crop clip, retained coverage crosses a current crop edge"
    );
}

#[test]
fn guarded_coverage_respects_the_texture_dimension_limit() {
    use focusforge_gui::viewport::PaneDraw;
    use std::num::NonZeroU32;

    let draw = PaneDraw {
        src: (300, 200, 200, 200),
        dst: (0.0, 0.0, 200.0, 200.0),
        crop: (0.0, 0.0, 200.0, 200.0),
        pixelated: true,
        step: NonZeroU32::MIN,
    };
    let guarded = draw
        .guarded(image(1024, 1024), 256)
        .expect("the visible texture fits the limit");

    assert_eq!(guarded.extent(), (256, 256));
    assert!(guarded.src.0 <= draw.src.0 && guarded.src.1 <= draw.src.1);
    assert!(
        guarded.src.0 + guarded.src.2 >= draw.src.0 + draw.src.2
            && guarded.src.1 + guarded.src.3 >= draw.src.1 + draw.src.3
    );

    let too_wide = PaneDraw {
        src: (0, 0, 257, 1),
        dst: (0.0, 0.0, 257.0, 1.0),
        ..draw
    };
    assert!(too_wide.guarded(image(1024, 1024), 256).is_none());

    let edge = PaneDraw {
        src: (480, 480, 32, 32),
        dst: (0.0, 0.0, 32.0, 32.0),
        ..draw
    }
    .guarded(image(512, 512), 256)
    .expect("an image-edge draw remains valid after guard expansion");
    assert_eq!(
        (edge.src.0 + edge.src.2, edge.src.1 + edge.src.3),
        (512, 512),
        "image-edge coverage ends at, never beyond, the source image"
    );
}

#[test]
fn guarded_origin_lies_on_the_step_lattice() {
    use focusforge_gui::viewport::PaneDraw;
    use std::num::NonZeroU32;

    let visible = |src: (u32, u32, u32, u32), step: u32| PaneDraw {
        src,
        dst: (0.0, 0.0, src.2 as f32, src.3 as f32),
        crop: (0.0, 0.0, src.2 as f32, src.3 as f32),
        pixelated: true,
        step: NonZeroU32::new(step).expect("a non-zero step"),
    };
    // (label, image, step, visible src, texture limit)
    let cases = [
        (
            "step 1 interior",
            (4000, 3000),
            1,
            (301, 203, 200, 100),
            4096,
        ),
        (
            "step 3 off the lattice",
            (4000, 3000),
            3,
            (1001, 1004, 600, 300),
            4096,
        ),
        (
            "step 4 off the lattice",
            (4000, 3000),
            4,
            (1003, 802, 800, 402),
            4096,
        ),
        (
            "step 3 left and top edge",
            (1000, 1000),
            3,
            (1, 2, 603, 602),
            4096,
        ),
        (
            "step 3 right and bottom edge",
            (1000, 1000),
            3,
            (397, 398, 603, 602),
            4096,
        ),
        (
            "step 4 right and bottom edge",
            (1002, 1001),
            4,
            (402, 401, 600, 600),
            4096,
        ),
        (
            "step 3 guard squeezed by the limit",
            (4000, 3000),
            3,
            (1001, 1001, 297, 297),
            110,
        ),
        (
            "step 3 squeezed at the far edge",
            (1000, 1000),
            3,
            (703, 703, 297, 297),
            110,
        ),
        (
            "step 4 guard partly squeezed",
            (4000, 3000),
            4,
            (1003, 802, 800, 402),
            230,
        ),
    ];
    for (label, (width, height), step, src, max) in cases {
        let draw = visible(src, step);
        let guarded = draw
            .guarded(image(width, height), max)
            .unwrap_or_else(|| panic!("{label}: the visible draw fits the limit"));
        let (x, y, w, h) = guarded.src;
        assert_eq!((x % step, y % step), (0, 0), "{label}: origin {x},{y}");
        assert!(
            x <= src.0 && y <= src.1 && x + w >= src.0 + src.2 && y + h >= src.1 + src.3,
            "{label}: {:?} contains {src:?}",
            guarded.src
        );
        assert!(
            x + w <= width && y + h <= height,
            "{label}: inside the image"
        );
        let (tw, th) = guarded.extent();
        assert!(
            tw <= max && th <= max,
            "{label}: extent {tw}x{th} within {max}"
        );
    }

    // A pan across every phase of the lattice keeps the texture extent, so a
    // pan can keep the shown texels.
    for step in [3, 4] {
        let extents: Vec<_> = (0..2 * step)
            .map(|shift| {
                visible((1000 + shift, 1000 + shift, 600, 400), step)
                    .guarded(image(4000, 3000), 4096)
                    .expect("an interior draw fits")
                    .extent()
            })
            .collect();
        assert!(
            extents.windows(2).all(|pair| pair[0] == pair[1]),
            "step {step}: extents {extents:?}"
        );
    }
}

#[test]
fn guarded_coverage_refuses_empty_or_outside_visible_draws() {
    use focusforge_gui::viewport::PaneDraw;
    use std::num::NonZeroU32;

    let draw = PaneDraw {
        src: (0, 0, 16, 16),
        dst: (0.0, 0.0, 16.0, 16.0),
        crop: (0.0, 0.0, 16.0, 16.0),
        pixelated: true,
        step: NonZeroU32::MIN,
    };
    for src in [
        (0, 0, 0, 16),
        (0, 0, 16, 0),
        (512, 0, 1, 1),
        (600, 0, 10, 10),
        (500, 500, 20, 20),
    ] {
        assert!(
            PaneDraw { src, ..draw }
                .guarded(image(512, 512), 256)
                .is_none(),
            "invalid visible draw {src:?} must not be clamped into guarded coverage"
        );
    }
}

// ---------------------------------------------------------------------
// The pane's device scale factor.
// ---------------------------------------------------------------------

/// A viewport at `scale` logical px per source px: `fit` lands on it in a
/// pane of `image * scale`, so the ladder needs no walking.
fn viewport_at(image: ImageSize, scale: f64) -> focusforge_gui::viewport::Viewport {
    let side = |len: u32| (f64::from(len) * scale) as f32;
    fit(image, pane(side(image.width), side(image.height)))
}

#[test]
fn step_follows_the_pane_scale_factor() {
    let img = image(1000, 1000);
    // (logical scale, factor, expected step)
    for (scale, factor, step) in [
        (0.5, 1.0, 2),
        (0.5, 2.0, 1),
        (0.5, 1.5, 1),
        (0.25, 1.0, 4),
        (0.25, 2.0, 2),
    ] {
        let viewport = viewport_at(img, scale);
        let at_one = viewport.draw(img, pane(500.0, 500.0)).unwrap();
        let draw = viewport.draw(img, pane_at(500.0, 500.0, factor)).unwrap();
        assert_eq!(draw.step.get(), step, "scale {scale}, factor {factor}");
        assert_eq!(draw.src, at_one.src);
        assert_eq!(draw.dst, at_one.dst);
        assert_eq!(draw.crop, at_one.crop);
        assert_eq!(draw.pixelated, at_one.pixelated);
    }
}

#[test]
fn backdrop_step_follows_the_pane_scale_factor() {
    let img = image(6000, 4000);
    let step = |factor| {
        backdrop_draw(img, pane_at(600.0, 400.0, factor))
            .unwrap()
            .step
            .get()
    };
    assert_eq!(step(1.0), 10);
    assert_eq!(step(2.0), 5);
}

#[test]
fn invalid_scale_factor_draws_as_one() {
    let img = image(1000, 1000);
    let viewport = viewport_at(img, 0.5);
    let exact = viewport.draw(img, pane(500.0, 500.0)).unwrap();
    let backdrop = backdrop_draw(image(6000, 4000), pane(600.0, 400.0)).unwrap();
    for bad in [0.0, -1.0, f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        let draw = viewport.draw(img, pane_at(500.0, 500.0, bad)).unwrap();
        assert_eq!(draw, exact, "exact draw at factor {bad}");
        let back = backdrop_draw(image(6000, 4000), pane_at(600.0, 400.0, bad)).unwrap();
        assert_eq!(back, backdrop, "backdrop at factor {bad}");
    }
}

#[test]
fn panes_with_different_scale_factors_draw_at_their_own_step() {
    let img = image(1000, 1000);
    let viewport = viewport_at(img, 0.5);
    let (left, right) = (pane_at(500.0, 500.0, 1.0), pane_at(500.0, 500.0, 2.0));
    let (left_draw, right_draw) = (
        viewport.draw(img, left).unwrap(),
        viewport.draw(img, right).unwrap(),
    );
    assert_eq!((left_draw.step.get(), right_draw.step.get()), (2, 1));

    let equal = viewport.draw(img, pane_at(500.0, 500.0, 2.0)).unwrap();
    assert_eq!(left_draw.src, equal.src);
    assert_eq!(right_draw.src, equal.src);
}

#[test]
fn guarded_refuses_a_physical_step_past_the_texture_limit() {
    let img = image(1000, 1000);
    let viewport = fit(img, pane(400.0, 400.0));

    let logical = viewport.draw(img, pane_at(400.0, 400.0, 1.0)).unwrap();
    assert_eq!((logical.step.get(), logical.extent()), (2, (500, 500)));
    assert!(logical.guarded(img, 600).is_some());

    let physical = viewport.draw(img, pane_at(400.0, 400.0, 2.0)).unwrap();
    assert_eq!((physical.step.get(), physical.extent()), (1, (1000, 1000)));
    assert!(physical.guarded(img, 600).is_none());
}

// ---------------------------------------------------------------------
// Stepless zoom: a pinch sets any scale between the ladder's two ends.
// ---------------------------------------------------------------------

#[test]
fn pinch_zoom_keeps_anchor() {
    let images = [image(1000, 1000), image(8192, 5464), image(1200, 3000)];
    let pairs = [
        (pane(400.0, 800.0), pane(900.0, 500.0)),
        (pane(566.0, 748.0), pane(566.0, 748.0)),
        (pane(640.0, 480.0), pane(300.0, 200.0)),
    ];
    let mut unclamped = 0;
    let mut round_trips = 0;
    for image in images {
        for (left, right) in pairs {
            let ladder = focusforge_gui::viewport::stops_two(image, left, right);
            let (first, last) = (ladder[0], ladder[ladder.len() - 1]);
            for (gesture, other) in [(left, right), (right, left)] {
                let anchors = [
                    (gesture.width * 0.5, gesture.height * 0.5),
                    (gesture.width * 0.31, gesture.height * 0.77),
                    (gesture.width, 0.0),
                ];
                for anchor in anchors {
                    for start in [first * 1.3, 0.8, 1.7] {
                        for factor in [1.07, 0.93, 1.6, 0.4, 12.0, 0.01] {
                            let label = format!(
                                "{image:?} {gesture:?}/{other:?} at {anchor:?}: {start} x {factor}"
                            );
                            let mut viewport = fit_two(image, left, right);
                            let middle = (gesture.width / 2.0, gesture.height / 2.0);
                            viewport.zoom_to(start, middle, image, gesture, other);
                            viewport.pan_by_two(-13.0, 7.0, image, left, right);
                            let start = viewport.scale();
                            let source = viewport.to_source_in(anchor, gesture);

                            viewport.zoom_to(start * factor, anchor, image, gesture, other);

                            let scale = (start * factor).clamp(first, last);
                            assert!(
                                (viewport.scale() - scale).abs() < 1e-9,
                                "{label}: scale {} instead of {scale}",
                                viewport.scale()
                            );
                            let axis =
                                |source: f64, anchor: f32, own: f32, smaller: f32, size: u32| {
                                    let wanted =
                                        source - (f64::from(anchor) - f64::from(own) / 2.0) / scale;
                                    let visible = f64::from(smaller) / scale;
                                    let size = f64::from(size);
                                    let held = if visible >= size {
                                        size / 2.0
                                    } else {
                                        wanted.clamp(visible / 2.0, size - visible / 2.0)
                                    };
                                    (held, held == wanted)
                                };
                            let x = axis(
                                source.0,
                                anchor.0,
                                gesture.width,
                                left.width.min(right.width),
                                image.width,
                            );
                            let y = axis(
                                source.1,
                                anchor.1,
                                gesture.height,
                                left.height.min(right.height),
                                image.height,
                            );
                            let centre = viewport.to_source_in(middle, gesture);
                            assert!(
                                (centre.0 - x.0).abs() < 1e-6 && (centre.1 - y.0).abs() < 1e-6,
                                "{label}: centre {centre:?} instead of {x:?}, {y:?}"
                            );
                            let after = viewport.to_source_in(anchor, gesture);
                            if x.1 {
                                unclamped += 1;
                                assert!((after.0 - source.0).abs() < 1e-6, "{label}: x drifts");
                            }
                            if y.1 {
                                assert!((after.1 - source.1).abs() < 1e-6, "{label}: y drifts");
                            }

                            if scale == start * factor {
                                round_trips += 1;
                                let out = viewport.scale() / factor;
                                viewport.zoom_to(out, anchor, image, gesture, other);
                                assert!(
                                    (viewport.scale() - start).abs() < 1e-9,
                                    "{label}: back out to {}",
                                    viewport.scale()
                                );
                            }
                        }
                    }
                }
            }
        }
    }
    assert!(unclamped > 100, "{unclamped} cases left the anchor free");
    assert!(round_trips > 100, "{round_trips} round trips");
}

#[test]
fn pinch_zoom_clamps_degenerate_factors() {
    let image = image(3000, 2000);
    let (left, right) = (pane(400.0, 800.0), pane(900.0, 500.0));
    let ladder = focusforge_gui::viewport::stops_two(image, left, right);
    let (first, last) = (ladder[0], ladder[ladder.len() - 1]);
    let corner = (right.width, right.height);
    let fitted = fit_two(image, left, right);

    for (factor, expected) in [
        (0.0, first),
        (-1.0, first),
        (f64::NEG_INFINITY, first),
        (1e-30, first),
        (f64::INFINITY, last),
        (1e30, last),
    ] {
        for steps in [0, 3] {
            let mut viewport = fitted;
            viewport.zoom_steps_in(steps, corner, image, right, left);
            assert!(
                viewport.zoom_to(viewport.scale() * factor, corner, image, right, left),
                "{factor} after {steps} steps: the view changes"
            );
            assert_eq!(viewport.scale(), expected, "{factor} after {steps} steps");
            let centre = viewport.to_source_in((right.width / 2.0, right.height / 2.0), right);
            for (centre, smaller, size) in [(centre.0, 400.0, 3000.0), (centre.1, 500.0, 2000.0)] {
                let half = smaller / viewport.scale() / 2.0;
                let (low, high) = if half * 2.0 >= size {
                    (size / 2.0, size / 2.0)
                } else {
                    (half, size - half)
                };
                assert!(
                    centre >= low - 1e-6 && centre <= high + 1e-6,
                    "{factor} after {steps} steps: centre {centre} outside {low}..{high}"
                );
            }
        }
    }

    for factor in [f64::NAN, 1.0] {
        let mut viewport = fitted;
        assert!(!viewport.zoom_to(viewport.scale() * factor, corner, image, right, left));
        assert_eq!(viewport, fitted, "{factor} leaves a fitted view alone");
        viewport.resize_two(image, pane(800.0, 800.0), pane(900.0, 900.0));
        assert_eq!(
            viewport,
            fit_two(image, pane(800.0, 800.0), pane(900.0, 900.0)),
            "{factor}: the fitted view still refits"
        );
    }

    // A scale a resize left below the ladder stays on a factor of 1.
    let mut low = fitted;
    low.zoom_steps_in(-1, corner, image, right, left);
    low.resize_two(image, pane(1600.0, 1600.0), pane(1600.0, 1600.0));
    let before = low;
    assert!(!low.zoom_to(low.scale(), corner, image, right, left));
    assert_eq!(low, before);

    // An image whose fit is the last stop: zooming further in keeps the fit.
    let tiny = self::image(40, 40);
    let fitted = fit_two(tiny, left, right);
    let mut viewport = fitted;
    assert!(!viewport.zoom_to(fitted.scale() * 2.0, corner, tiny, right, left));
    assert_eq!(viewport, fitted);
}

#[test]
fn step_from_between_stops_reaches_adjacent_stop() {
    let (left, right) = (pane(400.0, 800.0), pane(900.0, 500.0));
    let anchor = (200.0, 400.0);
    // Fit 0.4 and fit about 0.048.
    for image in [image(1000, 1000), image(8192, 5464)] {
        let ladder = focusforge_gui::viewport::stops_two(image, left, right);
        let top = ladder.len() - 1;
        // Steps of 1 to 3 from `scale`. `below` and `above` are the stops on
        // either side of it, the same stop twice when it is on one.
        let steps = |scale: f64, below: usize, above: usize, label: &str| {
            let mut start = fit_two(image, left, right);
            start.zoom_to(scale, anchor, image, left, right);
            assert_eq!(start.scale(), scale, "{image:?} {label}: start");
            for n in 1..=3usize {
                for (delta, stop) in [
                    (n as i32, (below + n).min(top)),
                    (-(n as i32), above.saturating_sub(n)),
                ] {
                    let mut viewport = start;
                    viewport.zoom_steps_in(delta, anchor, image, left, right);
                    assert_eq!(
                        viewport.scale(),
                        ladder[stop],
                        "{image:?} {label}: {delta} steps from {scale}"
                    );
                }
            }
        };
        for i in 0..top {
            let (low, high) = (ladder[i], ladder[i + 1]);
            steps(low + (high - low) * 0.001, i, i + 1, "just above a stop");
            steps(high - (high - low) * 0.001, i, i + 1, "just below a stop");
        }
        for (i, &stop) in ladder.iter().enumerate() {
            if i < top {
                steps(stop + 1e-12, i, i, "a float error above a stop");
            }
            if i > 0 {
                steps(stop - 1e-12, i, i, "a float error below a stop");
            }
        }
    }
}

/// The logical px per source px the two panes are drawn at.
fn drawn_scale(c: &AppController) -> f32 {
    let draw = c.frame_draw().unwrap();
    draw.dst.2 / draw.src.2 as f32
}

#[test]
fn pinch_entry_scales_from_gesture_start() {
    let mut c = editor_with_unequal_panes("pinch_entry");
    // `None` is the main window at that canvas position, `Some` a comparison
    // window at that pane-local one; then the pane-local anchor and its pane.
    let targets = [
        (None, (12.0, 9.0), (12.0, 9.0), PaneSource::Frame),
        (None, (118.0, 22.0), (18.0, 22.0), PaneSource::Composite),
        (
            Some(PaneSource::Composite),
            (18.0, 22.0),
            (18.0, 22.0),
            PaneSource::Composite,
        ),
        (
            Some(PaneSource::Frame),
            (12.0, 9.0),
            (12.0, 9.0),
            PaneSource::Frame,
        ),
    ];
    for (pane, (x, y), anchor, side) in targets {
        for first in [1.0f32, 1.5] {
            let label = format!("{pane:?} at {x},{y}, first factor {first}");
            c.fit();
            for _ in 0..5 {
                c.zoom_in();
            }
            let pinch = |c: &mut AppController, kind, factor: f32| match pane {
                Some(pane) => c.pinch_for_pane(pane, kind, factor, x, y, (0.0, 0.0)),
                None => c.pinch(kind, factor, x, y, (0.0, 0.0)),
            };
            let under_anchor = |c: &AppController| {
                let draw = match side {
                    PaneSource::Frame => c.frame_draw(),
                    PaneSource::Composite => c.plane_draw(),
                }
                .unwrap();
                let origin = origin(draw);
                let scale = draw.dst.2 / draw.src.2 as f32;
                ((anchor.0 - origin.0) / scale, (anchor.1 - origin.1) / scale)
            };
            let assert_scale = |c: &AppController, scale: f32, step: &str| {
                let drawn = drawn_scale(c);
                assert!(
                    (drawn - scale).abs() < 1e-4,
                    "{label}, {step}: {drawn} instead of {scale}"
                );
            };
            let start = drawn_scale(&c);
            let held = under_anchor(&c);

            assert!(!pinch(&mut c, PointerKind::Down, first), "{label}");
            assert_scale(&c, start, "start");
            for factor in [1.2, 1.5, 0.9] {
                assert!(pinch(&mut c, PointerKind::Move, first * factor), "{label}");
                assert_scale(&c, start * factor, "update");
                let now = under_anchor(&c);
                assert!(
                    (now.0 - held.0).abs() < 1e-3 && (now.1 - held.1).abs() < 1e-3,
                    "{label}: the anchor moved from {held:?} to {now:?}"
                );
            }
            assert!(!pinch(&mut c, PointerKind::Up, first), "{label}");
            assert_scale(&c, start * 0.9, "end");
            assert!(!pinch(&mut c, PointerKind::Move, 3.0), "{label}");
            assert_scale(&c, start * 0.9, "update after the end");

            pinch(&mut c, PointerKind::Down, first);
            pinch(&mut c, PointerKind::Move, first * 1.1);
            assert_scale(&c, start * 0.9 * 1.1, "the next pinch");
            pinch(&mut c, PointerKind::Up, first * 1.1);

            let left = drawn_scale(&c);
            c.open_settings();
            assert!(!pinch(&mut c, PointerKind::Down, first), "{label}");
            assert!(!pinch(&mut c, PointerKind::Move, first * 1.3), "{label}");
            c.close_settings();
            assert!(!pinch(&mut c, PointerKind::Move, first * 1.3), "{label}");
            assert_scale(&c, left, "started under a dialog");

            pinch(&mut c, PointerKind::Down, first);
            c.open_settings();
            assert!(!pinch(&mut c, PointerKind::Move, first * 1.3), "{label}");
            assert!(!pinch(&mut c, PointerKind::Up, first * 1.3), "{label}");
            c.close_settings();
            assert!(!pinch(&mut c, PointerKind::Move, first * 1.3), "{label}");
            assert_scale(&c, left, "a dialog opened mid-gesture");
        }
    }
}

#[test]
fn pinch_holds_background_work_like_the_wheel() {
    use focusforge_gui::job::INTERACTION_QUIET;
    use std::time::Instant;

    let mut c = zoomed_editor("pinch_holds");
    let held = |c: &AppController, at: Instant| c.previews_held_at_for_test(at);

    c.open_settings();
    c.pinch(PointerKind::Down, 1.0, 20.0, 15.0, (0.0, 0.0));
    assert_eq!(held(&c, Instant::now()), Some(false), "under a dialog");
    c.close_settings();

    for kind in [PointerKind::Down, PointerKind::Move] {
        let begun = Instant::now();
        c.pinch(kind, 1.0, 20.0, 15.0, (0.0, 0.0));
        let pinched = Instant::now();
        let inside = begun + INTERACTION_QUIET - std::time::Duration::from_micros(1);
        assert_eq!(held(&c, inside), Some(true), "{kind:?}");
        assert_eq!(
            held(&c, pinched + INTERACTION_QUIET),
            Some(false),
            "{kind:?}: the hold ends by itself"
        );
    }
}
