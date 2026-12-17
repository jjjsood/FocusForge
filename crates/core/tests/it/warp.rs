// SPDX-License-Identifier: GPL-3.0-only

//! The tiled warp exercised against `fixtures/mantis-512` and synthetic
//! `Tile`s. Opened the way `crates/core/tests/it/pyramid.rs` opens its
//! fixture: `mod common;` plus `TiffStack::open(common::mantis_512_dir())`,
//! never a relative literal.

use crate::common;
use common::align::{CallCountingReader, open_fixture, similarity_about};

use std::num::NonZeroU32;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use focusforge_core::algorithm::{AlgorithmError, ReadBuf, ReadReq, TileReader, derived_read};
use focusforge_core::align::warp::{clamp_tap, warp_from_tile, warp_samples_into, warp_tile};
use focusforge_core::align::{
    AlignError, KERNEL_RADIUS, SourceFootprint, Transform, WarpingReader,
};
use focusforge_core::equalize::{GainReader, UNIT_GAIN};
use focusforge_core::tile::{Rect, Sample, SampleFormat, Tile};

#[test]
fn identity_warp_is_bit_identical() {
    let stack = open_fixture();
    let (width, height) = stack.dimensions();
    assert_eq!((width, height), (512, 512));
    let frame = (width, height);
    let spp = stack.header(0).samples_per_pixel;
    let t = Transform::identity();

    let interior = Rect::new(200, 200, 96, 96);
    let edge_flush = Rect::new(width - 96, height - 96, 96, 96);

    for dst in [interior, edge_flush] {
        let warped =
            warp_tile(&stack, 0, frame, spp, dst, &t).expect("identity warp should succeed");
        assert!(
            warped.covered.iter().all(|&c| c),
            "every pixel must be covered for {dst:?}"
        );
        let expected = stack
            .read_tile(0, dst)
            .expect("reading the same rect directly");
        assert_eq!(
            warped.tile.samples, expected.samples,
            "identity warp must be bit-identical for {dst:?}"
        );
    }
}

#[test]
fn integer_translation_is_exact() {
    let stack = open_fixture();
    let (width, height) = stack.dimensions();
    let frame = (width, height);
    let spp = stack.header(0).samples_per_pixel;
    // Every destination pixel (dx, dy) maps to source (dx + 5, dy - 3): a
    // pure integer shift, no interpolation blur.
    let t = Transform::translation(5.0, -3.0);
    let dst = Rect::new(100, 100, 64, 64);

    let warped = warp_tile(&stack, 0, frame, spp, dst, &t).expect("translation warp");
    assert!(warped.covered.iter().all(|&c| c));

    let source_rect = Rect::new(dst.x + 5, dst.y - 3, dst.width, dst.height);
    let expected = stack
        .read_tile(0, source_rect)
        .expect("reading the shifted rect directly");
    assert_eq!(warped.tile.samples, expected.samples);
}

#[test]
fn round_trip_through_inverse() {
    let stack = open_fixture();
    let (width, height) = stack.dimensions();
    let frame = (width, height);
    let spp = stack.header(0).samples_per_pixel;

    // A small similarity transform whose footprint on a 96 px interior tile
    // stays well inside the 512 px frame in both directions, so every
    // pixel in both passes is covered.
    let t = Transform::similarity(1.05, 0.05, 3.0, -2.0);
    let t_inv = t.inverse().expect("similarity transform is invertible");
    let dst = Rect::new(200, 200, 96, 96);
    // The forward pass warps a padded rect so the *second* (inverse) warp
    // has enough margin for its own kernel taps -- the reach of the
    // inverse map across a rotated, scaled rect is larger at its corners
    // than `KERNEL_RADIUS` alone, so the padding here is generous rather
    // than the tight footprint margin the reader-driven path computes.
    const ROUND_TRIP_PAD: u32 = 24;
    let padded_dst = Rect::new(
        dst.x - ROUND_TRIP_PAD,
        dst.y - ROUND_TRIP_PAD,
        dst.width + 2 * ROUND_TRIP_PAD,
        dst.height + 2 * ROUND_TRIP_PAD,
    );

    let forward = warp_tile(&stack, 0, frame, spp, padded_dst, &t).expect("forward warp");
    assert!(
        forward.covered.iter().all(|&c| c),
        "forward warp must stay fully covered for this transform and rect"
    );

    let back = warp_from_tile(&forward.tile, frame, dst, &t_inv).expect("inverse warp");
    assert!(
        back.covered.iter().all(|&c| c),
        "inverse warp must stay fully covered for this transform and rect"
    );

    let original = stack.read_tile(0, dst).expect("reading the original rect");

    let mut worst = 0i32;
    let mut deviations: Vec<i32> = Vec::new();
    for (a, b) in original.samples.iter().zip(back.tile.samples.iter()) {
        let d = (*a as i32 - *b as i32).abs();
        worst = worst.max(d);
        deviations.push(d);
    }
    deviations.sort_unstable();
    let p99_index = (deviations.len() * 99 / 100).min(deviations.len() - 1);
    let p99 = deviations[p99_index];

    // Measured 2026-09-13 on fixtures/mantis-512 frame 0, dst = (200, 200,
    // 96, 96), t = similarity(1.05, 0.05, 3.0, -2.0), forward pass padded
    // by 24 px so the inverse pass always has its own kernel margin:
    // worst-case and p99 absolute deviation of a T-then-T^-1 round trip, in
    // u16 LSB, against a fixture whose largest neighbour-to-neighbour
    // gradient is 1117 LSB/px. Pinned as the tolerance rather than a round
    // number.
    const ROUND_TRIP_WORST_CASE_LSB: i32 = 184;
    const ROUND_TRIP_P99_LSB: i32 = 117;
    assert!(
        worst <= ROUND_TRIP_WORST_CASE_LSB,
        "worst-case round-trip deviation {worst} exceeds recorded {ROUND_TRIP_WORST_CASE_LSB}"
    );
    assert!(
        p99 <= ROUND_TRIP_P99_LSB,
        "p99 round-trip deviation {p99} exceeds recorded {ROUND_TRIP_P99_LSB}"
    );
}

#[test]
fn tile_whose_source_crosses_the_frame_edge() {
    let stack = open_fixture();
    let (width, height) = stack.dimensions();
    let frame = (width, height);
    let spp = stack.header(0).samples_per_pixel;

    // Half the destination tile maps past the right edge of the frame:
    // dst x in 400..496 maps to source x in 450..546, and the frame is only
    // 512 px wide (valid source x is 0..=511).
    let t = Transform::translation(50.0, 0.0);
    let dst = Rect::new(400, 200, 96, 32);
    let warped = warp_tile(&stack, 0, frame, spp, dst, &t).expect("no panic warping past the edge");

    for dy in 0..dst.height {
        for dx in 0..dst.width {
            let idx = (dy * dst.width + dx) as usize;
            let source_x = dst.x + dx + 50;
            if source_x > width - 1 {
                assert!(!warped.covered[idx], "dx={dx} dy={dy} should be uncovered");
                for c in 0..spp as usize {
                    assert_eq!(warped.tile.samples[idx * spp as usize + c], 0);
                }
            } else {
                assert!(warped.covered[idx], "dx={dx} dy={dy} should be covered");
            }
        }
    }

    // A destination rect that pulls entirely from outside the frame: no
    // read attempted, all pixels uncovered.
    let counting = CallCountingReader {
        inner: &stack,
        calls: AtomicUsize::new(0),
    };
    let far_outside = Rect::new(0, 0, 32, 32);
    let t_far = Transform::translation(600.0, 0.0);
    let warped_outside = warp_tile(&counting, 0, frame, spp, far_outside, &t_far)
        .expect("entirely-outside warp must not error");
    assert!(warped_outside.covered.iter().all(|&c| !c));
    assert!(warped_outside.tile.samples.iter().all(|&s| s == 0));
    assert_eq!(
        counting.calls.load(Ordering::SeqCst),
        0,
        "an entirely-outside destination rect must not read anything"
    );
}

#[test]
fn tiled_warp_matches_single_piece_warp() {
    let stack = open_fixture();
    let (width, height) = stack.dimensions();
    let frame = (width, height);
    let spp = stack.header(0).samples_per_pixel;
    let t = Transform::similarity(1.02, 0.03, 1.5, -1.0);

    let whole = Rect::new(0, 0, width, height);
    let single = warp_tile(&stack, 0, frame, spp, whole, &t).expect("single-piece warp");

    let mut tiled_samples = vec![0u16; single.tile.samples.len()];
    let mut tiled_covered = vec![false; single.covered.len()];

    const TILE: u32 = 96;
    let mut y = 0u32;
    while y < height {
        let th = TILE.min(height - y);
        let mut x = 0u32;
        while x < width {
            let tw = TILE.min(width - x);
            let dst = Rect::new(x, y, tw, th);
            let warped = warp_tile(&stack, 0, frame, spp, dst, &t).expect("per-tile warp");
            for dy in 0..th {
                for dx in 0..tw {
                    let local_idx = (dy * tw + dx) as usize;
                    let global_x = x + dx;
                    let global_y = y + dy;
                    let global_pixel = (global_y * width + global_x) as usize;
                    tiled_covered[global_pixel] = warped.covered[local_idx];
                    for c in 0..spp as usize {
                        tiled_samples[global_pixel * spp as usize + c] =
                            warped.tile.samples[local_idx * spp as usize + c];
                    }
                }
            }
            x += tw;
        }
        y += th;
    }

    assert_eq!(
        tiled_covered, single.covered,
        "coverage must match, no seams"
    );
    assert_eq!(
        tiled_samples, single.tile.samples,
        "samples must be bit-identical, no seams"
    );
}

#[test]
fn warping_reader_identity_matches_a_direct_read() {
    let stack = open_fixture();
    let (width, height) = stack.dimensions();
    let spp = stack.header(0).samples_per_pixel;
    let frame_count = stack.len();

    // All-identity transforms, one per frame.
    let transforms = vec![Transform::identity(); frame_count];
    let reader = WarpingReader::new(&stack, (width, height), spp, transforms);

    // A tile straddling the frame edge, matching this file's own
    // `edge_flush` convention above.
    let dst = Rect::new(width - 96, height - 96, 96, 96);
    let mut got = vec![0u16; dst.width as usize * dst.height as usize * spp as usize];
    reader
        .read(ReadReq::plain(0, dst), ReadBuf::U16(&mut got))
        .expect("identity WarpingReader read");

    let direct = stack.read_tile(0, dst).expect("direct read");
    assert_eq!(
        got, direct.samples,
        "an identity WarpingReader must be bit-identical to a direct read"
    );
}

#[test]
fn warping_reader_clamps_at_the_frame_edge() {
    let stack = open_fixture();
    let (width, height) = stack.dimensions();
    let spp = stack.header(0).samples_per_pixel;
    let frame_count = stack.len();

    // A large translation whose destination rect's footprint reaches past
    // the frame edge: `source_footprint` clamps rather than refusing, and
    // the read must succeed with the out-of-source part zero, never
    // `TiffError::OutOfBounds`.
    let mut transforms = vec![Transform::identity(); frame_count];
    transforms[0] = Transform::translation(500.0, 0.0);
    let reader = WarpingReader::new(&stack, (width, height), spp, transforms);

    let dst = Rect::new(0, 200, 64, 32);
    let mut got = vec![0u16; dst.width as usize * dst.height as usize * spp as usize];
    reader
        .read(ReadReq::plain(0, dst), ReadBuf::U16(&mut got))
        .expect("a clamped-footprint read must succeed, not error");

    // Some destination pixels map past the right edge (source x = dst.x +
    // 500 >= width), so their samples are zero -- proving the clamp
    // happened and no `AlgorithmError::Frame(FrameError::Tiff(TiffError::OutOfBounds))` was
    // raised for the whole tile.
    assert!(
        got.contains(&0),
        "at least one sample must be the zero fill from the clamped, uncovered region"
    );
}

#[test]
fn coverage_is_none_for_identity_and_for_an_unclamped_translation() {
    let stack = open_fixture();
    let spp = stack.header(0).samples_per_pixel;
    let mut transforms = vec![Transform::identity(); stack.len()];
    transforms[1] = Transform::translation(0.25, 0.0);
    let reader = WarpingReader::new(&stack, (512, 512), spp, transforms);

    let rect = Rect::new(100, 100, 64, 8);
    let mut out = vec![0u16; 64 * 8 * spp as usize];
    for frame in [0, 1] {
        assert_eq!(
            reader
                .read(
                    ReadReq::plain(frame, rect).covered(),
                    ReadBuf::U16(&mut out)
                )
                .unwrap(),
            None,
            "frame {frame}"
        );
    }
}

#[test]
fn coverage_names_exactly_the_uncovered_columns_and_leaves_samples_untouched() {
    let stack = open_fixture();
    let spp = stack.header(0).samples_per_pixel as usize;
    let mut transforms = vec![Transform::identity(); stack.len()];
    transforms[2] = Transform::translation(5.5, 0.0);
    let reader = WarpingReader::new(&stack, (512, 512), spp as u32, transforms);

    // A destination pixel is covered while its source x = x + 5.5 stays within
    // 0..=511, so the last six columns of the frame (x >= 506) are uncovered.
    for width in [64u32, 37] {
        let rect = Rect::new(512 - width, 100, width, 8);
        let len = width as usize * 8 * spp;
        let mut via_coverage = vec![0u16; len];
        let covered = reader
            .read(
                ReadReq::plain(2, rect).covered(),
                ReadBuf::U16(&mut via_coverage),
            )
            .unwrap()
            .expect("the right edge is uncovered");
        assert_eq!(covered.len(), width as usize * 8);
        for (i, &c) in covered.iter().enumerate() {
            let column = i % width as usize;
            assert_eq!(c, column < width as usize - 6, "width {width} pixel {i}");
        }

        let mut via_read = vec![0u16; len];
        reader
            .read(ReadReq::plain(2, rect), ReadBuf::U16(&mut via_read))
            .unwrap();
        assert_eq!(via_coverage, via_read, "width {width}");
    }
}

#[test]
fn source_tile_too_small_is_an_error() {
    // A source tile exactly the size of the destination rect has no margin
    // for the kernel's taps, even under an identity transform.
    let src = Tile {
        rect: Rect::new(5, 5, 1, 1),
        samples_per_pixel: 1,
        samples: vec![1000],
    };
    let dst = Rect::new(5, 5, 1, 1);
    let t = Transform::identity();
    match warp_from_tile(&src, (100, 100), dst, &t) {
        Err(AlignError::SourceTileTooSmall { have, .. }) => assert_eq!(have, src.rect),
        other => panic!("expected SourceTileTooSmall, got {other:?}"),
    }
}

#[test]
fn projective_transform_warps_with_the_perspective_divide() {
    // A mild perspective transform: w = 1 + 0.001*x, which is not exactly 1
    // anywhere in the destination rect below, so the divide is genuinely
    // exercised rather than being a no-op.
    let t = Transform::projective([[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.001, 0.0, 1.0]]);

    let width = 64u32;
    let height = 64u32;
    let mut samples = vec![0u16; (width * height) as usize];
    for y in 0..height {
        for x in 0..width {
            samples[(y * width + x) as usize] = (x as u16).wrapping_mul(200) ^ (y as u16);
        }
    }
    let src = Tile {
        rect: Rect::new(0, 0, width, height),
        samples_per_pixel: 1,
        samples,
    };
    let dst = Rect::new(20, 20, 4, 4);

    // The divide changes where a point lands: without it the numerator
    // alone would put x = 20 at x' = 20, but w = 1.02 at x = 20, so the
    // true mapped coordinate is meaningfully different.
    let (mapped_x, _mapped_y) = t.map_point(20.0, 20.0).unwrap();
    let numerator_only_x = 1.0 * 20.0 + 0.0 * 20.0 + 0.0;
    assert!(
        (mapped_x - numerator_only_x).abs() > 1e-3,
        "the perspective divide must change the mapped coordinate"
    );

    let warped = warp_from_tile(&src, (width, height), dst, &t).expect("projective warp");
    assert!(warped.covered.iter().all(|&c| c));
    // Self-consistency: the warped tile's own coverage/centre rule agrees
    // with `map_point`'s divide for every destination pixel in range.
    for dy in 0..dst.height {
        for dx in 0..dst.width {
            let ddx = (dst.x + dx) as f64;
            let ddy = (dst.y + dy) as f64;
            let (sx, sy) = t.map_point(ddx, ddy).unwrap();
            assert!(sx >= 0.0 && sx <= (width - 1) as f64);
            assert!(sy >= 0.0 && sy <= (height - 1) as f64);
        }
    }
}

#[test]
fn coordinate_precision_worst_case_is_measured() {
    // The gradient regime named in `crates/core/src/align/warp.rs`'s module
    // doc: a hard horizontal edge at frame coordinates near 8192 px, where
    // `ulp(8192.0f32) ~= 9.8e-4` px against a neighbour-to-neighbour delta
    // of 1117 LSB (measured on `fixtures/mantis-512/frames/00.tif`) is where
    // float32 rounding in coordinate arithmetic becomes visible at the
    // 16-bit LSB -- the 512 px fixture never reaches it.
    const DELTA_PER_PIXEL: i64 = 1117;
    let tile_origin_x = 8176u32; // 8192 - 16
    let width = 32u32;
    let mut samples = vec![0u16; width as usize];
    for (i, s) in samples.iter_mut().enumerate() {
        *s = (i as i64 * DELTA_PER_PIXEL).clamp(0, 65535) as u16;
    }
    let src = Tile {
        rect: Rect::new(tile_origin_x, 0, width, 1),
        samples_per_pixel: 1,
        samples,
    };
    let frame = (tile_origin_x + width + 16, 1);

    // Destination pixel at frame x = 8192, offset by a fractional
    // translation of 0.00045 px -- searched (not guessed) for the
    // fractional offset in this exact geometry (1117 LSB/px ramp, tile
    // origin at 8176) that maximizes the f64-vs-f32-coordinate deviation;
    // see this test's own arithmetic below, which is the search's
    // reference implementation. The coordinate that reaches
    // `Transform::map_point` is `8192.00045`, cast to `f32` for the sample
    // fraction exactly once in the production path.
    let dx = 8192u32;
    let dst = Rect::new(dx, 0, 1, 1);
    let t = Transform::translation(0.00045, 0.0);

    let production = warp_from_tile(&src, frame, dst, &t).expect("production warp");
    let production_value = production.tile.samples[0];

    // Simulate an f32-coordinate pipeline: cast the source coordinate to
    // f32 *before* taking the fractional part, instead of forming it in
    // f64 and casting once.
    let sx_f64: f64 = dx as f64 + 0.00045;
    let sx_f32 = sx_f64 as f32;
    let ix_f64 = sx_f64.floor() as i64;
    let ix_f32 = sx_f32.floor() as i64;
    assert_eq!(
        ix_f64, ix_f32,
        "no integer-boundary crossing in this regime"
    );
    let tx_f32_pipeline = sx_f32 - ix_f32 as f32;

    fn crw(t: f32) -> [f32; 4] {
        [
            t * (t * (-0.5 * t + 1.0) - 0.5),
            t * t * (1.5 * t - 2.5) + 1.0,
            t * (t * (-1.5 * t + 2.0) + 0.5),
            t * t * (0.5 * t - 0.5),
        ]
    }
    let w = crw(tx_f32_pipeline);
    let base = (ix_f64 - src.rect.x as i64 - 1) as usize;
    let taps: [f32; 4] = [
        f32::from(src.samples[base]),
        f32::from(src.samples[base + 1]),
        f32::from(src.samples[base + 2]),
        f32::from(src.samples[base + 3]),
    ];
    let f32_pipeline_value_raw = w[0] * taps[0] + w[1] * taps[1] + w[2] * taps[2] + w[3] * taps[3];
    let f32_pipeline_value = (f32_pipeline_value_raw.clamp(0.0, 65535.0) + 0.5).floor() as u16;

    let deviation = (production_value as i32 - f32_pipeline_value as i32).abs();

    // Measured 2026-09-13: worst-case f64-vs-f32-coordinate deviation found
    // by an exhaustive 200,000-point sweep of the fractional offset in this
    // geometry (linear 1117 LSB/px ramp, tile origin 8176, destination x =
    // 8192). At the 512 px fixture's own scale the same construction
    // measures 0 -- float32 coordinate rounding is already marginal at
    // 8192 px, and this pins the worst case concretely.
    const COORDINATE_PRECISION_WORST_CASE_LSB: i32 = 1;
    assert_eq!(
        deviation, COORDINATE_PRECISION_WORST_CASE_LSB,
        "measured deviation {deviation} no longer matches the recorded worst case \
         {COORDINATE_PRECISION_WORST_CASE_LSB} -- re-measure and update the constant"
    );
}

#[test]
fn bicubic_overshoot_is_clamped() {
    // Synthetic 0 <-> 65535 step: Catmull-Rom rings past both ends here.
    let samples: Vec<u16> = vec![0, 0, 0, 0, 65535, 65535, 65535, 65535];
    let src = Tile {
        rect: Rect::new(0, 0, 8, 1),
        samples_per_pixel: 1,
        samples,
    };
    let frame = (8u32, 1u32);

    // Undershoot: sampling at x = 2.5 (t = 0.5) puts most negative weight
    // on the step's high side, producing a raw accumulation below 0.
    let low = warp_from_tile(
        &src,
        frame,
        Rect::new(2, 0, 1, 1),
        &Transform::translation(0.5, 0.0),
    )
    .expect("warp near the low side of the step");
    assert_eq!(
        low.tile.samples[0], 0,
        "undershoot must clamp to 0, not wrap"
    );

    // Overshoot: sampling at x = 4.5 (t = 0.5) puts most positive weight
    // beyond the step's high side, producing a raw accumulation above
    // 65535.
    let high = warp_from_tile(
        &src,
        frame,
        Rect::new(4, 0, 1, 1),
        &Transform::translation(0.5, 0.0),
    )
    .expect("warp near the high side of the step");
    assert_eq!(
        high.tile.samples[0], 65535,
        "overshoot must clamp to 65535, not wrap"
    );

    // Ringing on real data: fixture frame 00 spans [9471, 49782] and never
    // reaches either clamp (largest neighbour delta 1117 LSB), so it can
    // only demonstrate ringing -- a warped value outside its own 4-tap
    // window's [min, max] -- not the clamp.
    let stack = open_fixture();
    let spp = stack.header(0).samples_per_pixel as usize;
    let region = Rect::new(480, 490, 32, 16);
    let region_tile = stack
        .read_tile(0, region)
        .expect("reading the ringing region");
    let t = Transform::translation(0.5, 0.0);
    let dst = Rect::new(490, 496, 8, 1);
    let warped = warp_from_tile(&region_tile, stack.dimensions(), dst, &t).expect("ringing warp");

    let mut found_ringing = false;
    for dx in 0..dst.width {
        for c in 0..spp {
            let sx = (dst.x + dx) as f64 + 0.5;
            let ix = sx.floor() as i64;
            let mut lo = u16::MAX;
            let mut hi = 0u16;
            let rel_y = (dst.y - region.y) as usize;
            for tap in (ix - 1)..=(ix + 2) {
                let tap = tap.clamp(0, 511) as u32;
                let rel_x = (tap - region.x) as usize;
                let v = region_tile.samples[(rel_y * region.width as usize + rel_x) * spp + c];
                lo = lo.min(v);
                hi = hi.max(v);
            }
            let idx = dx as usize;
            let out = warped.tile.samples[idx * spp + c];
            if out < lo || out > hi {
                found_ringing = true;
            }
        }
    }
    assert!(
        found_ringing,
        "expected at least one warped sample to ring outside its own 4-tap window"
    );
}

/// Reports one byte of scratch per pixel of the rect it is asked about.
struct PixelScratchReader;

impl TileReader for PixelScratchReader {
    fn read_plain(
        &self,
        _frame: usize,
        _rect: Rect,
        out: &mut [u16],
    ) -> Result<(), AlgorithmError> {
        out.fill(0);
        Ok(())
    }

    fn read_scratch_bytes(&self, width: u32, height: u32) -> u64 {
        u64::from(width) * u64::from(height)
    }

    fn read_page_cache_bytes(&self, width: u32, height: u32) -> u64 {
        u64::from(width) * u64::from(height) * 6
    }
}

/// The scratch the warp of a centred `rect` allocates, worked out from the
/// footprint the warp itself reads.
fn expected_warp_scratch(t: &Transform, frame: (u32, u32), spp: u64, rect: (u32, u32)) -> u64 {
    let dst = Rect::new(
        (frame.0 - rect.0) / 2,
        (frame.1 - rect.1) / 2,
        rect.0,
        rect.1,
    );
    let SourceFootprint::Covers { read, .. } = t.source_footprint(dst, frame).unwrap() else {
        panic!("the centred rect must land inside the frame");
    };
    let footprint = u64::from(read.width) * u64::from(read.height);
    let rect_pixels = u64::from(rect.0) * u64::from(rect.1);
    // The source buffer, one coverage byte per pixel, and the footprint's own
    // inner scratch.
    footprint * spp * 2 + rect_pixels + footprint
}

#[test]
fn warp_scratch_of_identity_is_the_inner_scratch() {
    let reader = WarpingReader::new(
        &PixelScratchReader,
        (512, 512),
        3,
        vec![Transform::identity(); 3],
    );
    assert_eq!(reader.read_scratch_bytes(64, 64), 64 * 64);
}

#[test]
fn warp_scratch_of_a_translation_adds_the_kernel_margin() {
    let t = Transform::translation(5.5, 3.25);
    let reader = WarpingReader::new(
        &PixelScratchReader,
        (512, 512),
        3,
        vec![Transform::identity(), t],
    );
    let scratch = reader.read_scratch_bytes(64, 64);
    assert_eq!(scratch, expected_warp_scratch(&t, (512, 512), 3, (64, 64)));
    let margin = u64::from(2 * KERNEL_RADIUS);
    assert!(
        scratch > (64 + margin) * (64 + margin) * 3 * 2,
        "the footprint must exceed the destination rect by the kernel margin: {scratch}"
    );
}

#[test]
fn warp_scratch_of_a_scaling_similarity_exceeds_a_translation() {
    let scale = Transform::similarity(1.5, 0.0, 0.0, 0.0);
    let shift = Transform::translation(5.5, 3.25);
    let scaled = WarpingReader::new(&PixelScratchReader, (512, 512), 3, vec![scale]);
    let shifted = WarpingReader::new(&PixelScratchReader, (512, 512), 3, vec![shift]);
    assert_eq!(
        scaled.read_scratch_bytes(64, 64),
        expected_warp_scratch(&scale, (512, 512), 3, (64, 64))
    );
    assert!(scaled.read_scratch_bytes(64, 64) > shifted.read_scratch_bytes(64, 64));
}

#[test]
fn warp_scratch_footprint_is_clamped_to_the_frame() {
    let scale = Transform::similarity(1.5, 0.0, 0.0, 0.0);
    let reader = WarpingReader::new(&PixelScratchReader, (64, 64), 3, vec![scale]);
    let frame_pixels = 64u64 * 64;
    assert_eq!(
        reader.read_scratch_bytes(64, 64),
        frame_pixels * 3 * 2 + frame_pixels + frame_pixels
    );
}

#[test]
fn working_set_of_identity_is_the_inner_figure() {
    let reader = WarpingReader::new(
        &PixelScratchReader,
        (512, 512),
        3,
        vec![Transform::identity(); 3],
    );
    assert_eq!(reader.read_page_cache_bytes(64, 64), 64 * 64 * 6);
}

#[test]
fn working_set_of_a_translation_follows_the_wider_footprint() {
    let t = Transform::translation(5.5, 3.25);
    let reader = WarpingReader::new(
        &PixelScratchReader,
        (512, 512),
        3,
        vec![Transform::identity(), t],
    );
    let dst = Rect::new((512 - 64) / 2, (512 - 64) / 2, 64, 64);
    let SourceFootprint::Covers { read, .. } = t.source_footprint(dst, (512, 512)).unwrap() else {
        panic!("the centred rect must land inside the frame");
    };
    let working_set = reader.read_page_cache_bytes(64, 64);
    assert_eq!(
        working_set,
        u64::from(read.width) * u64::from(read.height) * 6
    );
    assert!(working_set > 64 * 64 * 6);
}

#[test]
fn working_set_takes_the_largest_footprint_over_all_frames() {
    let shift = Transform::translation(5.5, 3.25);
    let scale = Transform::similarity(1.5, 0.0, 0.0, 0.0);
    let one = |transforms| {
        WarpingReader::new(&PixelScratchReader, (512, 512), 3, transforms)
            .read_page_cache_bytes(64, 64)
    };
    let both = one(vec![shift, scale]);
    assert_eq!(both, one(vec![scale]));
    assert!(both > one(vec![shift]));
}

const NOISE_FRAME: (u32, u32) = (100, 140);
const NOISE_SPP: u32 = 3;
const LATTICE_BAND_ROWS: u32 = 16;

/// Deterministic noise frames that log every read they serve, in `u16` or
/// native `f32`, with a gain that is linear-light when asked to be.
struct NoiseFrames {
    format: SampleFormat,
    linear_light: bool,
    reads: Mutex<Vec<Rect>>,
    fail_on_read: Option<usize>,
    spp: u32,
}

impl NoiseFrames {
    fn new(format: SampleFormat, linear_light: bool) -> Self {
        NoiseFrames {
            format,
            linear_light,
            reads: Mutex::new(Vec::new()),
            fail_on_read: None,
            spp: NOISE_SPP,
        }
    }

    fn with_spp(mut self, spp: u32) -> Self {
        self.spp = spp;
        self
    }

    fn failing_on_read(mut self, index: usize) -> Self {
        self.fail_on_read = Some(index);
        self
    }

    fn logged(&self) -> Vec<Rect> {
        self.reads.lock().unwrap().clone()
    }

    fn noise(&self, frame: usize, x: u32, y: u32, c: usize) -> f32 {
        let mut h = x.wrapping_mul(0x9E37_79B1)
            ^ y.wrapping_mul(0x85EB_CA6B)
            ^ (c as u32).wrapping_mul(0xC2B2_AE35)
            ^ frame as u32;
        h ^= h >> 15;
        h = h.wrapping_mul(0x2C1B_3C6D);
        h ^= h >> 12;
        let base = (h & 0xFFFF) as f32;
        match self.format {
            SampleFormat::U16 => base,
            SampleFormat::F32 => base * 1.5 + 0.25,
        }
    }

    fn gained(&self, value: f32, gain: u32) -> f32 {
        let g = gain as f32 / UNIT_GAIN as f32;
        if self.linear_light {
            (value * value * g).sqrt()
        } else {
            value * g
        }
    }

    fn log(&self, rect: Rect) -> Result<(), AlgorithmError> {
        let mut reads = self.reads.lock().unwrap();
        let index = reads.len();
        reads.push(rect);
        if self.fail_on_read == Some(index) {
            return Err(AlgorithmError::Failed {
                algorithm: "noise".to_string(),
                detail: format!("read {index} hit a bad sector"),
            });
        }
        Ok(())
    }

    fn fill<T>(&self, frame: usize, rect: Rect, out: &mut [T], value: impl Fn(f32) -> T) {
        let spp = self.spp as usize;
        assert_eq!(out.len(), rect.width as usize * rect.height as usize * spp);
        for (i, sample) in out.iter_mut().enumerate() {
            let pixel = i / spp;
            let x = rect.x + (pixel % rect.width as usize) as u32;
            let y = rect.y + (pixel / rect.width as usize) as u32;
            *sample = value(self.noise(frame, x, y, i % spp));
        }
    }
}

impl TileReader for NoiseFrames {
    fn sample_format(&self) -> SampleFormat {
        self.format
    }

    fn read_plain(&self, frame: usize, rect: Rect, out: &mut [u16]) -> Result<(), AlgorithmError> {
        assert_eq!(self.format, SampleFormat::U16, "serves u16 only");
        self.log(rect)?;
        self.fill(frame, rect, out, |v| v as u16);
        Ok(())
    }

    fn read_plain_f32(
        &self,
        frame: usize,
        rect: Rect,
        out: &mut [f32],
    ) -> Result<(), AlgorithmError> {
        self.log(rect)?;
        self.fill(frame, rect, out, |v| v);
        Ok(())
    }

    fn read(&self, req: ReadReq, out: ReadBuf<'_>) -> Result<Option<Vec<bool>>, AlgorithmError> {
        let (Some(gain), 1, false) = (req.gain, req.step.get(), req.coverage) else {
            return derived_read(self, req, out);
        };
        let ReadReq { frame, rect, .. } = req;
        self.log(rect)?;
        match out {
            ReadBuf::U16(out) => self.fill(frame, rect, out, |v| {
                if self.linear_light {
                    self.gained(v, gain).round() as u16
                } else {
                    // The Q16 round-to-nearest every encoded reader's default gained read applies.
                    ((v as u64 * u64::from(gain) + u64::from(UNIT_GAIN / 2)) >> 16).min(65_535)
                        as u16
                }
            }),
            ReadBuf::F32(out) => self.fill(frame, rect, out, |v| self.gained(v, gain)),
        }
        Ok(None)
    }

    fn linear_means(&self, _frame: usize) -> Result<Option<[f64; 3]>, AlgorithmError> {
        Ok(self.linear_light.then_some([1.0; 3]))
    }
}

fn step_of(step: u32) -> NonZeroU32 {
    NonZeroU32::new(step).expect("a nonzero step")
}

fn lattice_len(rect: Rect, step: u32) -> usize {
    (rect.width.div_ceil(step) * rect.height.div_ceil(step) * NOISE_SPP) as usize
}

/// Every non-identity shape the stepped read has to reproduce: a fractional
/// shift, a rotation with scale, a perspective, footprints clamped at the
/// top-left and at the bottom-right, and lattice points that leave the frame.
fn warp_shapes() -> Vec<(&'static str, Transform)> {
    vec![
        ("translation", Transform::translation(3.37, -2.61)),
        (
            "rotation with scale",
            similarity_about(1.08, 0.21, 50.0, 70.0),
        ),
        (
            "projective",
            Transform::projective([
                [1.01, 0.02, 1.5],
                [-0.015, 0.99, -2.0],
                [0.0004, 0.0003, 1.0],
            ]),
        ),
        ("clamped top-left", Transform::translation(-9.5, -11.25)),
        ("clamped bottom-right", Transform::translation(12.5, 14.75)),
        ("points outside", Transform::translation(25.5, 60.25)),
    ]
}

/// Rotations with scale and a bottom row `[0, 0, w]`: `w` a few ulp off 1 on
/// both sides, and far enough from 1 that a skipped divide changes samples.
fn constant_w_shapes() -> [(&'static str, Transform); 3] {
    let one = 1.0f64.to_bits();
    [
        ("w below one", one - 7),
        ("w above one", one + 5),
        ("w of 1.25", 1.25f64.to_bits()),
    ]
    .map(|(name, w)| {
        let mut m = Transform::similarity(1.01, 0.02, 3.37, 2.61).m;
        m[2][2] = f64::from_bits(w);
        (name, Transform::projective(m))
    })
}

/// The two rects every step is read over: one the steps mostly do not divide,
/// and one taller than a lattice band at every step up to 8.
fn read_rects() -> [Rect; 2] {
    [Rect::new(7, 5, 53, 37), Rect::new(3, 2, 91, 134)]
}

/// The stepped read through `view` and its oracle as sample bits: for the
/// identity, the inner reader's own stepped read; otherwise one one-row read
/// per sampled row.
fn stepped_and_oracle(
    view: &WarpingReader,
    inner: &GainReader,
    identity: bool,
    format: SampleFormat,
    rect: Rect,
    step: u32,
) -> (Vec<u32>, Vec<u32>) {
    let len = lattice_len(rect, step);
    let step = step_of(step);
    match format {
        SampleFormat::U16 => {
            let mut got = vec![0u16; len];
            let mut want = vec![0u16; len];
            view.read(
                ReadReq::plain(0, rect).stepped(step, NOISE_SPP),
                ReadBuf::U16(&mut got),
            )
            .expect("the stepped read");
            if identity {
                inner.read(
                    ReadReq::plain(0, rect).stepped(step, NOISE_SPP),
                    ReadBuf::U16(&mut want),
                )
            } else {
                derived_read(
                    view,
                    ReadReq::plain(0, rect).stepped(step, NOISE_SPP),
                    ReadBuf::U16(&mut want),
                )
            }
            .expect("the oracle read");
            let bits = |s: Vec<u16>| s.into_iter().map(u32::from).collect();
            (bits(got), bits(want))
        }
        SampleFormat::F32 => {
            let mut got = vec![0f32; len];
            let mut want = vec![0f32; len];
            view.read(
                ReadReq::plain(0, rect).stepped(step, NOISE_SPP),
                ReadBuf::F32(&mut got),
            )
            .expect("the stepped read");
            if identity {
                derived_read(
                    inner,
                    ReadReq::plain(0, rect).stepped(step, NOISE_SPP),
                    ReadBuf::F32(&mut want),
                )
            } else {
                derived_read(
                    view,
                    ReadReq::plain(0, rect).stepped(step, NOISE_SPP),
                    ReadBuf::F32(&mut want),
                )
            }
            .expect("the oracle read");
            let bits = |s: Vec<f32>| s.into_iter().map(f32::to_bits).collect();
            (bits(got), bits(want))
        }
    }
}

#[test]
fn stepped_warped_read_matches_the_per_row_read() {
    let gains = [
        ("unit gain", UNIT_GAIN, false),
        ("display-light gain", UNIT_GAIN + UNIT_GAIN / 3, false),
        ("linear-light gain", UNIT_GAIN + UNIT_GAIN / 3, true),
    ];
    let mut shapes = warp_shapes();
    shapes.push(("identity", Transform::identity()));
    for format in [SampleFormat::U16, SampleFormat::F32] {
        for (gain_name, gain, linear_light) in gains {
            let frames = NoiseFrames::new(format, linear_light);
            let gain_table = [gain];
            let inner = GainReader::new(&frames, &gain_table);
            for &(shape, t) in &shapes {
                let view = WarpingReader::new(&inner, NOISE_FRAME, NOISE_SPP, vec![t]);
                for rect in read_rects() {
                    for step in 2..=8 {
                        let identity = shape == "identity";
                        let (got, want) =
                            stepped_and_oracle(&view, &inner, identity, format, rect, step);
                        let first_difference = got.iter().zip(&want).position(|(g, w)| g != w);
                        assert!(
                            first_difference.is_none() && got.len() == want.len(),
                            "{format:?} {gain_name} {shape} {rect:?} step {step}: sample {first_difference:?} differs from the per-row read"
                        );
                    }
                }
            }
        }
    }
}

/// The source rect of every 16-row lattice band of a stepped read of `rect`
/// whose footprint is not `Outside`, and how many bands the read has.
fn band_footprints(t: &Transform, rect: Rect, step: u32) -> (Vec<Rect>, usize) {
    let rows = rect.height.div_ceil(step);
    let mut covers = Vec::new();
    let mut bands = 0;
    for first in (0..rows).step_by(LATTICE_BAND_ROWS as usize) {
        let last = (first + LATTICE_BAND_ROWS).min(rows) - 1;
        let band = Rect::new(
            rect.x,
            rect.y + first * step,
            rect.width,
            (last - first) * step + 1,
        );
        bands += 1;
        if let SourceFootprint::Covers { read, .. } = t.source_footprint(band, NOISE_FRAME).unwrap()
        {
            covers.push(read);
        }
    }
    (covers, bands)
}

#[test]
fn stepped_warped_read_reads_each_source_row_once() {
    let mut saw_outside_band = false;
    for (shape, t) in [
        (
            "rotation with scale",
            similarity_about(1.08, 0.21, 50.0, 70.0),
        ),
        ("points outside", Transform::translation(25.5, 60.25)),
    ] {
        for step in [2, 4] {
            for height in [70, 134] {
                let label = format!("{shape} step {step} height {height}");
                let frames = NoiseFrames::new(SampleFormat::U16, false);
                let view = WarpingReader::new(&frames, NOISE_FRAME, NOISE_SPP, vec![t]);
                let rect = Rect::new(3, 2, 91, height);
                let mut out = vec![0u16; lattice_len(rect, step)];
                view.read(
                    ReadReq::plain(0, rect).stepped(step_of(step), NOISE_SPP),
                    ReadBuf::U16(&mut out),
                )
                .unwrap();

                let (covers, bands) = band_footprints(&t, rect, step);
                saw_outside_band |= covers.len() < bands;
                assert!(bands >= 2, "{label}: the rect must span several bands");
                assert_eq!(
                    frames.logged(),
                    covers,
                    "{label}: one footprint read per band"
                );

                // At step 2 the bands read fewer rows than the 2 * KERNEL_RADIUS + 1 rows
                // each sampled row's own footprint holds at least; at step 4 and up they read
                // the rows between the samples, so only the call count shrinks.
                let rows_read: u32 = frames.logged().iter().map(|r| r.height).sum();
                let per_row_rows = rect.height.div_ceil(step) * (2 * KERNEL_RADIUS + 1);
                assert!(
                    step > 2 || rows_read < per_row_rows,
                    "{label}: {rows_read} source rows read, a per-row read needs at least {per_row_rows}"
                );
            }
        }
    }
    assert!(
        saw_outside_band,
        "a case must have a band wholly outside the frame"
    );
}

#[test]
fn stepped_warped_read_refuses_and_propagates_errors() {
    let t = similarity_about(1.08, 0.21, 50.0, 70.0);
    let rect = Rect::new(3, 2, 91, 134);
    let step = 2;
    let failed_warp = |err: AlgorithmError| match err {
        AlgorithmError::Failed { algorithm, detail } => {
            assert_eq!(algorithm, "warp");
            detail
        }
        other => panic!("expected AlgorithmError::Failed, got {other:?}"),
    };

    // The third band's read fails: the error carries the inner text and no fourth read follows.
    for format in [SampleFormat::U16, SampleFormat::F32] {
        let frames = NoiseFrames::new(format, false).failing_on_read(2);
        let view = WarpingReader::new(&frames, NOISE_FRAME, NOISE_SPP, vec![t]);
        let result = if format == SampleFormat::U16 {
            let mut out = vec![0u16; lattice_len(rect, step)];
            view.read(
                ReadReq::plain(0, rect).stepped(step_of(step), NOISE_SPP),
                ReadBuf::U16(&mut out),
            )
            .map(drop)
        } else {
            let mut out = vec![0f32; lattice_len(rect, step)];
            view.read(
                ReadReq::plain(0, rect).stepped(step_of(step), NOISE_SPP),
                ReadBuf::F32(&mut out),
            )
            .map(drop)
        };
        let detail = failed_warp(result.expect_err("the third band's read fails"));
        assert!(
            detail.contains("read 2 hit a bad sector"),
            "{format:?}: {detail}"
        );
        assert_eq!(
            frames.logged().len(),
            3,
            "{format:?}: reads stop at the failure"
        );
    }

    // A wrong `out` length is refused before any inner call.
    let frames = NoiseFrames::new(SampleFormat::U16, false);
    let view = WarpingReader::new(&frames, NOISE_FRAME, NOISE_SPP, vec![t]);
    let mut short = vec![0u16; lattice_len(rect, step) - 1];
    let detail = failed_warp(
        view.read(
            ReadReq::plain(0, rect).stepped(step_of(step), NOISE_SPP),
            ReadBuf::U16(&mut short),
        )
        .expect_err("a short buffer is refused"),
    );
    assert!(detail.contains("buffer size mismatch"), "{detail}");
    let mut long = vec![0f32; lattice_len(rect, step) + 1];
    let detail = failed_warp(
        view.read(
            ReadReq::plain(0, rect).stepped(step_of(step), NOISE_SPP),
            ReadBuf::F32(&mut long),
        )
        .expect_err("a long buffer is refused"),
    );
    assert!(detail.contains("buffer size mismatch"), "{detail}");
    assert!(frames.logged().is_empty(), "a refused buffer reads nothing");

    // A rect whose whole footprint is outside the frame is zero and reads nothing.
    let far = WarpingReader::new(
        &frames,
        NOISE_FRAME,
        NOISE_SPP,
        vec![Transform::translation(0.0, 500.0)],
    );
    let mut out = vec![7u16; lattice_len(rect, step)];
    far.read(
        ReadReq::plain(0, rect).stepped(step_of(step), NOISE_SPP),
        ReadBuf::U16(&mut out),
    )
    .unwrap();
    assert!(
        out.iter().all(|&s| s == 0),
        "uncovered lattice points are zero"
    );
    let mut out = vec![7f32; lattice_len(rect, step)];
    far.read(
        ReadReq::plain(0, rect).stepped(step_of(step), NOISE_SPP),
        ReadBuf::F32(&mut out),
    )
    .unwrap();
    assert!(
        out.iter().all(|&s| s == 0.0),
        "uncovered lattice points are zero"
    );
    assert!(
        frames.logged().is_empty(),
        "an outside footprint reads nothing"
    );
}

/// The per-pixel kernel the warp is held to, without the affine and interior
/// fast paths: `map_point` with its divide, the centre test, the edge-clamped
/// taps, the window check and the pinned accumulation order.
#[allow(clippy::too_many_arguments)] // the window's parts, the frame, the target and the two outputs
fn reference_warp<S: Sample>(
    samples: &[S],
    src_rect: Rect,
    spp: usize,
    frame: (u32, u32),
    dst: Rect,
    t: &Transform,
    out: &mut [S],
    covered: &mut [bool],
) -> Result<(), AlignError> {
    let (frame_w, frame_h) = frame;
    let src_stride = src_rect.width as usize * spp;
    let sample = |col: i64, row: i64, c: usize| -> f32 {
        let x = (col as u32 - src_rect.x) as usize;
        let y = (row as u32 - src_rect.y) as usize;
        samples[y * src_stride + x * spp + c].widen()
    };
    let weights = |t: f32| {
        [
            t * (t * (-0.5 * t + 1.0) - 0.5),
            t * t * (1.5 * t - 2.5) + 1.0,
            t * (t * (-1.5 * t + 2.0) + 0.5),
            t * t * (0.5 * t - 0.5),
        ]
    };
    for dy in 0..dst.height {
        for dx in 0..dst.width {
            let pixel = dy as usize * dst.width as usize + dx as usize;
            let px = &mut out[pixel * spp..(pixel + 1) * spp];
            let mapped = t.map_point((dst.x + dx) as f64, (dst.y + dy) as f64);
            let covered_centre = mapped.is_some_and(|(sx, sy)| {
                sx >= 0.0 && sx <= (frame_w - 1) as f64 && sy >= 0.0 && sy <= (frame_h - 1) as f64
            });
            covered[pixel] = covered_centre;
            if !covered_centre {
                px.fill(S::default());
                continue;
            }
            let (sx, sy) = mapped.unwrap();
            let ix = sx.floor() as i64;
            let iy = sy.floor() as i64;
            let wx = weights((sx - ix as f64) as f32);
            let wy = weights((sy - iy as f64) as f32);
            let cols = [-1, 0, 1, 2].map(|k| clamp_tap(ix + k, frame_w));
            let rows = [-1, 0, 1, 2].map(|k| clamp_tap(iy + k, frame_h));
            let needed = Rect::new(
                cols[0] as u32,
                rows[0] as u32,
                (cols[3] - cols[0] + 1) as u32,
                (rows[3] - rows[0] + 1) as u32,
            );
            let fits = needed.x >= src_rect.x
                && needed.y >= src_rect.y
                && needed.x + needed.width <= src_rect.x + src_rect.width
                && needed.y + needed.height <= src_rect.y + src_rect.height;
            if !fits {
                return Err(AlignError::SourceTileTooSmall {
                    needed,
                    have: src_rect,
                });
            }
            for (c, slot) in px.iter_mut().enumerate() {
                let mut row_results = [0f32; 4];
                for (j, &row) in rows.iter().enumerate() {
                    row_results[j] = wx[0] * sample(cols[0], row, c)
                        + wx[1] * sample(cols[1], row, c)
                        + wx[2] * sample(cols[2], row, c)
                        + wx[3] * sample(cols[3], row, c);
                }
                let value = wy[0] * row_results[0]
                    + wy[1] * row_results[1]
                    + wy[2] * row_results[2]
                    + wy[3] * row_results[3];
                *slot = S::narrow(value);
            }
        }
    }
    Ok(())
}

/// The rects the bit-identity test reads on the noise frame: two inside it,
/// the whole frame, and one flush with each corner, none a multiple of 16.
fn reference_rects() -> Vec<Rect> {
    let (w, h) = NOISE_FRAME;
    let mut rects = read_rects().to_vec();
    rects.extend([
        Rect::new(0, 0, w, h),
        Rect::new(0, 0, 17, 23),
        Rect::new(w - 41, 0, 41, 19),
        Rect::new(0, h - 33, 29, 33),
        Rect::new(w - 45, h - 39, 45, 39),
    ]);
    rects
}

/// The interleaved samples of `rect` cut out of a whole noise frame.
fn cut<S: Sample>(whole: &[S], spp: usize, rect: Rect) -> Vec<S> {
    let stride = NOISE_FRAME.0 as usize * spp;
    (rect.y..rect.y + rect.height)
        .flat_map(|y| {
            let start = y as usize * stride + rect.x as usize * spp;
            whole[start..start + rect.width as usize * spp]
                .iter()
                .copied()
        })
        .collect()
}

/// Holds every read path of the warp to [`reference_warp`] for one transform,
/// rect, channel count and sample type: the step-1 coverage read, two stepped
/// reads, and `warp_samples_into` over exactly the footprint and over the
/// footprint one column short. Outputs start as a non-zero sentinel.
fn check_against_reference<S: Sample>(
    label: &str,
    format: SampleFormat,
    spp: u32,
    t: &Transform,
    rect: Rect,
    stepped: impl Fn(&WarpingReader, Rect, NonZeroU32, &mut [S]) -> Result<(), AlgorithmError>,
) {
    let bits = |s: &[S]| s.iter().map(|v| v.widen().to_bits()).collect::<Vec<u32>>();
    let sentinel = S::narrow(4242.0);
    let channels = spp as usize;
    let pixels = rect.width as usize * rect.height as usize;
    let frames = NoiseFrames::new(format, false).with_spp(spp);
    let whole_rect = Rect::new(0, 0, NOISE_FRAME.0, NOISE_FRAME.1);
    let mut whole = vec![S::default(); (NOISE_FRAME.0 * NOISE_FRAME.1 * spp) as usize];
    frames
        .read(ReadReq::plain(0, whole_rect), S::buf(&mut whole))
        .unwrap();
    let mut want = vec![sentinel; pixels * channels];
    let mut want_covered = vec![false; pixels];
    reference_warp(
        &whole,
        whole_rect,
        channels,
        NOISE_FRAME,
        rect,
        t,
        &mut want,
        &mut want_covered,
    )
    .expect("the whole frame holds every tap");

    let view = WarpingReader::new(&frames, NOISE_FRAME, spp, vec![*t]);
    let mut got = vec![sentinel; pixels * channels];
    let coverage = view
        .read(ReadReq::plain(0, rect).covered(), S::buf(&mut got))
        .unwrap();
    assert_eq!(bits(&got), bits(&want), "{label}: step-1 samples");
    let got_covered = coverage.unwrap_or_else(|| vec![true; pixels]);
    assert_eq!(got_covered, want_covered, "{label}: step-1 coverage");

    for step in [2u32, 3] {
        let lattice: Vec<u32> = (0..rect.height)
            .step_by(step as usize)
            .flat_map(|y| {
                let want = &want;
                (0..rect.width).step_by(step as usize).flat_map(move |x| {
                    let pixel = (y * rect.width + x) as usize;
                    want[pixel * channels..(pixel + 1) * channels]
                        .iter()
                        .map(|v| v.widen().to_bits())
                })
            })
            .collect();
        let mut got = vec![sentinel; lattice.len()];
        stepped(&view, rect, step_of(step), &mut got).unwrap();
        assert_eq!(bits(&got), lattice, "{label}: step {step}");
    }

    let SourceFootprint::Covers { read, .. } = t.source_footprint(rect, NOISE_FRAME).unwrap()
    else {
        return;
    };
    let mut windows = vec![read];
    if read.width > 1 {
        windows.push(Rect {
            width: read.width - 1,
            ..read
        });
    }
    for window in windows {
        let source = cut(&whole, channels, window);
        let mut want = vec![sentinel; pixels * channels];
        let mut want_covered = vec![false; pixels];
        let expected = reference_warp(
            &source,
            window,
            channels,
            NOISE_FRAME,
            rect,
            t,
            &mut want,
            &mut want_covered,
        );
        let mut got = vec![sentinel; pixels * channels];
        let mut got_covered = vec![false; pixels];
        let result = warp_samples_into(
            &source,
            window,
            spp,
            NOISE_FRAME,
            rect,
            t,
            &mut got,
            &mut got_covered,
        );
        assert_eq!(
            format!("{result:?}"),
            format!("{expected:?}"),
            "{label}: window {window:?}"
        );
        if expected.is_ok() {
            assert_eq!(bits(&got), bits(&want), "{label}: window {window:?}");
            assert_eq!(got_covered, want_covered, "{label}: window {window:?}");
        }
    }
}

/// Tier: synthetic; layer: core integration.
#[test]
fn warped_read_matches_the_reference_kernel_bit_for_bit() {
    let mut interior = Vec::new();
    let fully_outside = ("fully outside", Transform::translation(0.0, 500.0));
    for spp in [1u32, 2, 3] {
        for (name, t) in warp_shapes()
            .into_iter()
            .chain(constant_w_shapes())
            .chain([fully_outside])
        {
            for rect in reference_rects() {
                let label = format!("{name}, spp {spp}, {rect:?}");
                if let SourceFootprint::Covers {
                    read,
                    clamped: false,
                } = t.source_footprint(rect, NOISE_FRAME).unwrap()
                    && t.m[2][0] == 0.0
                    && t.m[2][1] == 0.0
                {
                    interior.push(name);
                    // The footprint one column short refuses the read.
                    let narrow = Rect {
                        width: read.width - 1,
                        ..read
                    };
                    let pixels = (rect.width * rect.height) as usize;
                    let result = warp_samples_into(
                        &vec![0u16; (narrow.width * narrow.height * spp) as usize],
                        narrow,
                        spp,
                        NOISE_FRAME,
                        rect,
                        &t,
                        &mut vec![0u16; pixels * spp as usize],
                        &mut vec![false; pixels],
                    );
                    assert!(
                        matches!(result, Err(AlignError::SourceTileTooSmall { .. })),
                        "{label}: {result:?}"
                    );
                }
                check_against_reference::<u16>(
                    &label,
                    SampleFormat::U16,
                    spp,
                    &t,
                    rect,
                    |view, rect, step, out| {
                        view.read(
                            ReadReq::plain(0, rect).stepped(step, spp),
                            ReadBuf::U16(out),
                        )
                        .map(drop)
                    },
                );
                check_against_reference::<f32>(
                    &label,
                    SampleFormat::F32,
                    spp,
                    &t,
                    rect,
                    |view, rect, step, out| {
                        view.read(
                            ReadReq::plain(0, rect).stepped(step, spp),
                            ReadBuf::F32(out),
                        )
                        .map(drop)
                    },
                );
            }
        }
    }
    for (name, _) in constant_w_shapes() {
        assert!(
            interior.contains(&name),
            "{name}: no case took the interior path"
        );
    }
}

/// Tier: synthetic; layer: core integration.
#[test]
fn warped_read_refuses_bad_buffers_before_reading() {
    let t = Transform::translation(3.37, -2.61);
    let rect = read_rects()[0];
    let pixels = (rect.width * rect.height) as usize;
    let len = pixels * NOISE_SPP as usize;
    let failed_warp = |err: AlgorithmError| match err {
        AlgorithmError::Failed { algorithm, detail } => {
            assert_eq!(algorithm, "warp");
            detail
        }
        other => panic!("expected AlgorithmError::Failed, got {other:?}"),
    };

    // A wrong `out` length is refused before the inner reader is called.
    let frames = NoiseFrames::new(SampleFormat::F32, false);
    let view = WarpingReader::new(&frames, NOISE_FRAME, NOISE_SPP, vec![t]);
    for wrong in [len - 1, len + 1] {
        let mut out = vec![0f32; wrong];
        let detail = failed_warp(
            view.read(ReadReq::plain(0, rect).covered(), ReadBuf::F32(&mut out))
                .expect_err("a wrong coverage buffer is refused"),
        );
        assert!(detail.contains("buffer size mismatch"), "{detail}");
        let detail = failed_warp(
            view.read(ReadReq::plain(0, rect), ReadBuf::F32(&mut out))
                .expect_err("a wrong buffer is refused"),
        );
        assert!(detail.contains("buffer size mismatch"), "{detail}");
    }
    assert!(frames.logged().is_empty(), "a refused buffer reads nothing");

    // A failed inner read names the frame and the rect it asked for.
    let failing = NoiseFrames::new(SampleFormat::U16, false).failing_on_read(0);
    let view = WarpingReader::new(
        &failing,
        NOISE_FRAME,
        NOISE_SPP,
        vec![Transform::identity(), t],
    );
    let mut out = vec![0u16; len];
    let detail = failed_warp(
        view.read(ReadReq::plain(1, rect), ReadBuf::U16(&mut out))
            .expect_err("the inner read fails"),
    );
    let read = failing.logged()[0];
    assert!(
        detail.contains("read 0 hit a bad sector")
            && detail.contains("reading frame 1")
            && detail.contains(&format!("{read:?}")),
        "{detail}"
    );

    // A footprint wholly outside the frame is zero and uncovered, read from nothing.
    let far = WarpingReader::new(
        &frames,
        NOISE_FRAME,
        NOISE_SPP,
        vec![Transform::translation(0.0, 500.0)],
    );
    let mut out = vec![7f32; len];
    let coverage = far
        .read(ReadReq::plain(0, rect).covered(), ReadBuf::F32(&mut out))
        .unwrap()
        .expect("nothing is covered");
    assert!(out.iter().all(|&s| s == 0.0), "samples are zero");
    assert_eq!(coverage, vec![false; pixels]);
    assert!(
        frames.logged().is_empty(),
        "an outside footprint reads nothing"
    );
}

/// One warped read of `rect` through a fresh warping reader over noise
/// frames: the samples (pre-filled with a marker, so an unwritten sample
/// shows), the coverage as a full mask, and every source rect the frames
/// served.
struct ConeRead<S> {
    samples: Vec<S>,
    covered: Vec<bool>,
    reads: Vec<Rect>,
}

const MARKER: f32 = 777.0;

fn cone_read<S: Sample>(
    format: SampleFormat,
    spp: u32,
    t: Transform,
    rect: Rect,
    cone: Option<Rect>,
) -> ConeRead<S> {
    let frames = NoiseFrames::new(format, false).with_spp(spp);
    let view = WarpingReader::new(&frames, NOISE_FRAME, spp, vec![t]);
    let pixels = rect.width as usize * rect.height as usize;
    let mut samples = vec![S::narrow(MARKER); pixels * spp as usize];
    let req = ReadReq::plain(0, rect).covered();
    let req = cone.map_or(req, |cone| req.warp_within(cone));
    let mask = view.read(req, S::buf(&mut samples)).expect("the read");
    ConeRead {
        samples,
        covered: mask.unwrap_or_else(|| vec![true; pixels]),
        reads: frames.logged(),
    }
}

/// Reads `rect` with and without `cone` and checks the cone read against the
/// whole-rect warp: equal samples and coverage inside the cone, zero samples
/// and coverage outside it. Returns `(whole, cone)`.
fn assert_cone_read_matches_whole<S: Sample>(
    label: &str,
    format: SampleFormat,
    spp: u32,
    t: Transform,
    rect: Rect,
    cone: Rect,
) -> (ConeRead<S>, ConeRead<S>) {
    let whole = cone_read::<S>(format, spp, t, rect, None);
    let trimmed = cone_read::<S>(format, spp, t, rect, Some(cone));
    let spp = spp as usize;
    for dy in 0..rect.height {
        for dx in 0..rect.width {
            let p = (dy * rect.width + dx) as usize;
            let (x, y) = (rect.x + dx, rect.y + dy);
            let in_cone =
                x >= cone.x && x < cone.x + cone.width && y >= cone.y && y < cone.y + cone.height;
            let got = &trimmed.samples[p * spp..(p + 1) * spp];
            if in_cone {
                let want = &whole.samples[p * spp..(p + 1) * spp];
                let bits = |s: &[S]| s.iter().map(|v| v.widen().to_bits()).collect::<Vec<_>>();
                assert_eq!(bits(got), bits(want), "{label}: cone sample at ({x}, {y})");
                assert_eq!(
                    trimmed.covered[p], whole.covered[p],
                    "{label}: cone coverage at ({x}, {y})"
                );
            } else {
                assert!(
                    got.iter().all(|v| v.widen() == 0.0),
                    "{label}: ring sample at ({x}, {y}) is zero"
                );
                assert!(trimmed.covered[p], "{label}: ring ({x}, {y}) is covered");
            }
        }
    }
    (whole, trimmed)
}

fn footprint(t: &Transform, dst: Rect) -> Option<Rect> {
    match t.source_footprint(dst, NOISE_FRAME).expect("a footprint") {
        SourceFootprint::Covers { read, .. } => Some(read),
        SourceFootprint::Outside => None,
    }
}

#[test]
fn cone_read_warps_only_the_cone() {
    let t = similarity_about(1.08, 0.21, 50.0, 70.0);
    let rect = Rect::new(10, 20, 60, 80);
    let cone = Rect::new(25, 35, 30, 50);
    let cases = [
        (SampleFormat::U16, 1),
        (SampleFormat::U16, 3),
        (SampleFormat::F32, 1),
        (SampleFormat::F32, 3),
    ];
    for (format, spp) in cases {
        let label = format!("{format:?} spp {spp}");
        let (whole, trimmed) = match format {
            SampleFormat::U16 => {
                let (w, c) =
                    assert_cone_read_matches_whole::<u16>(&label, format, spp, t, rect, cone);
                (w.reads, c.reads)
            }
            SampleFormat::F32 => {
                let (w, c) =
                    assert_cone_read_matches_whole::<f32>(&label, format, spp, t, rect, cone);
                (w.reads, c.reads)
            }
        };
        // The source rect read is the cone's footprint, narrower than the
        // whole rect's.
        let cone_source = footprint(&t, cone).expect("the cone maps into the frame");
        let whole_source = footprint(&t, rect).expect("the rect maps into the frame");
        assert_eq!(trimmed, vec![cone_source], "{label}: cone footprint");
        assert_eq!(whole, vec![whole_source], "{label}: whole footprint");
        assert_ne!(cone_source, whole_source);
    }
}

#[test]
fn cone_read_edge_cases() {
    let (format, spp) = (SampleFormat::U16, NOISE_SPP);
    let check = |label: &str, t: Transform, rect: Rect, cone: Rect| {
        assert_cone_read_matches_whole::<u16>(label, format, spp, t, rect, cone)
    };

    // A corner tile: the read rect is clamped to the frame on two sides and
    // the cone is flush with it there, in the top-left and bottom-right.
    check(
        "top-left corner",
        Transform::translation(-9.5, -11.25),
        Rect::new(0, 0, 70, 60),
        Rect::new(0, 0, 50, 40),
    );
    let (_, bottom_right) = check(
        "bottom-right corner",
        Transform::translation(12.5, 14.75),
        Rect::new(40, 80, 60, 60),
        Rect::new(50, 90, 50, 50),
    );
    assert_eq!(
        bottom_right.reads,
        vec![
            footprint(
                &Transform::translation(12.5, 14.75),
                Rect::new(50, 90, 50, 50)
            )
            .expect("the corner cone maps into the frame")
        ]
    );

    // A reach equal to the margin: the cone is the read rect, and the read is
    // the whole-rect warp, source rect included.
    let t = similarity_about(1.08, 0.21, 50.0, 70.0);
    let rect = Rect::new(10, 20, 60, 80);
    let (whole, full) = check("cone is the rect", t, rect, rect);
    assert_eq!(full.reads, whole.reads);

    // A reach of 0 carries no cone: the read is the whole-rect warp.
    let plain = cone_read::<u16>(format, spp, t, rect, None);
    assert_eq!(plain.samples, whole.samples);
    assert_eq!(plain.reads, whole.reads);

    // A cone whose source lies outside the frame: nothing is read for it,
    // its pixels are zero and uncovered, the ring stays covered.
    let outside = Transform::translation(-60.0, 0.0);
    let rect = Rect::new(0, 0, 70, 60);
    let cone = Rect::new(0, 0, 20, 30);
    assert_eq!(footprint(&outside, cone), None);
    assert!(footprint(&outside, rect).is_some());
    let (_, trimmed) = check("cone outside the frame", outside, rect, cone);
    assert!(trimmed.reads.is_empty());
    for y in 0..cone.height {
        for x in 0..cone.width {
            assert!(!trimmed.covered[(y * rect.width + x) as usize]);
        }
    }

    // An identity frame is read whole: the ring holds source samples.
    let frames = NoiseFrames::new(format, false);
    let view = WarpingReader::new(&frames, NOISE_FRAME, NOISE_SPP, vec![Transform::identity()]);
    let len = (rect.width * rect.height * NOISE_SPP) as usize;
    let mut warped = vec![0u16; len];
    let mask = view
        .read(
            ReadReq::plain(0, rect).covered().warp_within(cone),
            ReadBuf::U16(&mut warped),
        )
        .expect("the identity read");
    let mut direct = vec![0u16; len];
    frames
        .read_plain(0, rect, &mut direct)
        .expect("the direct read");
    assert_eq!(warped, direct);
    assert_eq!(mask, None);
    assert_eq!(frames.logged(), vec![rect; 2]);
}
