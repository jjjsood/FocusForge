// SPDX-License-Identifier: GPL-3.0-only

//! Fixture-backed driver tests for `laplacian` over `fixtures/mantis-512`,
//! run at tile 448 / levels 5 (the golden geometry), plus the exact tile
//! invariance comparisons against a 1024/5 single tile and a 480/5 ragged
//! variant.
//!
//! `metrics_reproduce_the_measured_baselines` is the calibration check:
//! every floor below is meaningless unless it passes.

use crate::common;
use common::align::assert_contained;
use std::cmp::Reverse;
use std::collections::HashMap;
use std::path::PathBuf;

use focusforge_core::algorithm::{AlgorithmError, ReadBuf, ReadReq, TileCtx, TileReader};
use focusforge_core::align::{
    FailurePolicy, KERNEL_RADIUS, StackAlignment, Transform, WarpingReader, align_stack, auto_crop,
};
use focusforge_core::fuse::laplacian::score_plane;
use focusforge_core::fuse::{FusionConsumer, FusionGeometry, build, metrics};
use focusforge_core::io::{Rect, TiffStack};
use focusforge_core::params::{self, ParamValue, ParamValues, StackContext};
use focusforge_core::registry;
use focusforge_core::test_algorithms::{MemStack, noisy_ring};
use focusforge_core::tile::{Tile, TileScheduler, TileSchedulerOptions};
use focusforge_core::zmap::NO_SOURCE;
use focusforge_core::zmap::metrics::all_eight_identical_fraction;

/// One fusion run's outputs, read back from disk into plain sample
/// buffers, plus the geometry needed to interpret them. `width`/`height`
/// are the **output** extent: the crop rect's dimensions when `crop` is
/// `Some`, the full frame otherwise.
struct FusionResult {
    composite: Vec<u16>,
    zmap: Vec<u16>,
    width: u32,
    height: u32,
    spp: u32,
    frame_count: usize,
    /// The crop rect this run was declared at, in absolute frame
    /// coordinates -- `None` for an unaligned (full-frame) run.
    crop: Option<Rect>,
}

/// Runs `laplacian` at `(tile_size, levels)` over `fixtures/mantis-512`,
/// reading through `reader` (`&TiffStack` for an unaligned run, a
/// [`WarpingReader`] for an aligned one) and declaring both outputs at
/// `crop.unwrap_or(full_frame)`, into a per-call temporary directory
/// (`<label>.tif` + `-zmap.tif`), then reads both back.
#[allow(clippy::too_many_arguments)]
fn run_fusion(
    label: &str,
    tile_size: u32,
    levels: u32,
    max_bytes_in_flight: u64,
    reader: &dyn TileReader,
    stack_ctx: StackContext,
    crop: Option<Rect>,
) -> FusionResult {
    let (width, height, spp, frame_count) = (
        stack_ctx.width,
        stack_ctx.height,
        stack_ctx.samples_per_pixel,
        stack_ctx.frame_count,
    );

    let algo = registry::find_stack("laplacian").expect("laplacian must be registered");
    let mut explicit = ParamValues::new();
    explicit.insert("levels".to_string(), ParamValue::Int(levels as i64));
    let resolved =
        params::resolve(algo.params(), &explicit, &stack_ctx).expect("resolve must succeed");
    let values = params::resolved_values(&resolved);

    // Unique per call, so concurrent test processes never share an output path.
    let temp = common::target_tmp();
    let composite_path = temp.path().join(format!("{label}.tif"));
    let zmap_path = temp.path().join(format!("{label}-zmap.tif"));

    let scheduler_scratch = temp.path().join("scheduler");
    let mut options = TileSchedulerOptions::explicit_budget(scheduler_scratch, max_bytes_in_flight);
    options.apply_support(algo.tile_support(&values));
    options.tile_size = tile_size;
    let scheduler =
        TileScheduler::new(reader, stack_ctx, spp, &options).expect("scheduler must build");
    let consumer = FusionConsumer::create(
        algo,
        values,
        &composite_path,
        Some(&zmap_path),
        FusionGeometry {
            width,
            height,
            samples_per_pixel: spp,
            frame_count: frame_count as u32,
            crop,
            description: None,
        },
    )
    .expect("consumer must create");
    scheduler.run(&consumer).expect("run must succeed");
    consumer.finish().expect("finish must succeed");

    let out_rect = crop.unwrap_or(Rect::new(0, 0, width, height));
    let full_rect = Rect::new(0, 0, out_rect.width, out_rect.height);
    let composite = TiffStack::open_files(&[composite_path])
        .expect("composite must reopen")
        .read_tile(0, full_rect)
        .expect("composite read")
        .samples;
    let zmap = TiffStack::open_files(&[zmap_path])
        .expect("zmap must reopen")
        .read_tile(0, full_rect)
        .expect("zmap read")
        .samples;

    FusionResult {
        composite,
        zmap,
        width: out_rect.width,
        height: out_rect.height,
        spp,
        frame_count,
        crop,
    }
}

fn open_mantis_512() -> (TiffStack, StackContext) {
    let stack = TiffStack::open(common::mantis_512_dir()).expect("mantis-512 must open");
    let (width, height) = stack.dimensions();
    let spp = stack.header(0).samples_per_pixel;
    let stack_ctx = StackContext::new(stack.len(), width, height, spp);
    (stack, stack_ctx)
}

/// 448/5: the golden geometry (four congruent 256px interiors over the
/// 512px fixture), unaligned, full-frame.
fn golden_result() -> FusionResult {
    let (stack, stack_ctx) = open_mantis_512();
    run_fusion("mantis-512", 448, 5, 1 << 30, &stack, stack_ctx, None)
}

/// 1024/5: one tile covering the whole 512x512 fixture (interior 704) -- the
/// full-image reference every tiled run is compared against.
fn single_tile_result() -> FusionResult {
    let (stack, stack_ctx) = open_mantis_512();
    run_fusion("single-tile", 1024, 5, 1 << 30, &stack, stack_ctx, None)
}

/// 480/5: the ragged variant (interiors of 160, 160 and 192).
fn ragged_result() -> FusionResult {
    let (stack, stack_ctx) = open_mantis_512();
    run_fusion("ragged-480", 480, 5, 1 << 30, &stack, stack_ctx, None)
}

/// `pyramidal-ecc` under its own defaults (`mode=rotation-scale`,
/// `reference-frame=middle`) with `reference-policy=anchor`, and
/// `FailurePolicy::IdentityFallback` (frame 0 diverges against the middle
/// anchor).
fn alignment() -> StackAlignment {
    let (stack, stack_ctx) = open_mantis_512();
    let align_algo =
        registry::find_align("pyramidal-ecc").expect("pyramidal-ecc must be registered");
    let resolved = params::resolve(align_algo.params(), &ParamValues::new(), &stack_ctx)
        .expect("resolve must succeed with align defaults");
    let mut align_values = params::resolved_values(&resolved);
    align_values.insert(
        "reference-policy".to_string(),
        ParamValue::Enum("anchor".to_string()),
    );
    align_stack(
        align_algo,
        stack_ctx,
        &stack,
        &align_values,
        FailurePolicy::IdentityFallback,
    )
    .expect("aligning the fixture must not error (frame 0's divergence is reported, not fatal)")
}

/// 448/5, **aligned**: fused through a [`WarpingReader`] built from
/// `alignment`'s transforms and declared at the stack's own auto-crop rect.
fn aligned_result(alignment: &StackAlignment) -> FusionResult {
    let (stack, stack_ctx) = open_mantis_512();
    let (width, height) = (stack_ctx.width, stack_ctx.height);

    let crop = auto_crop(alignment, (width, height))
        .expect("the fixture's transforms are affine")
        .expect("the fixture's footprints intersect");

    let transforms: Vec<_> = alignment.frames.iter().map(|f| f.transform).collect();
    let reader = WarpingReader::new(
        &stack,
        (width, height),
        stack_ctx.samples_per_pixel,
        transforms,
    );

    run_fusion(
        "aligned-mantis-512",
        448,
        5,
        1 << 30,
        &reader,
        stack_ctx,
        Some(crop),
    )
}

/// Reads one frame's window through any [`TileReader`] -- `&stack` for an
/// unwarped read, [`WarpingReader`] for a warped one -- into a plain
/// buffer the way [`open_frame`] does for a whole file.
fn read_window(reader: &dyn TileReader, frame: usize, rect: Rect, spp: u32) -> Vec<u16> {
    let mut out = vec![0u16; rect.width as usize * rect.height as usize * spp as usize];
    reader
        .read(ReadReq::plain(frame, rect), ReadBuf::U16(&mut out))
        .expect("read must succeed");
    out
}

fn open_frame(path: PathBuf) -> (Vec<u16>, u32, u32, u32) {
    let stack = TiffStack::open_files(&[path]).expect("frame must open");
    let (w, h) = stack.dimensions();
    let spp = stack.header(0).samples_per_pixel;
    let samples = stack
        .read_tile(0, Rect::new(0, 0, w, h))
        .expect("frame read")
        .samples;
    (samples, w, h, spp)
}

#[test]
fn algorithm_is_registered_and_lists_its_schema() {
    let algo = registry::find_stack("laplacian").expect("laplacian must resolve by id");
    assert_eq!(algo.id(), "laplacian");
    assert!(!algo.display_name().is_empty());
    assert!(!algo.params().is_empty());
    assert!(
        algo.params().iter().any(|p| p.id == "levels"),
        "the schema must declare `levels`"
    );
}

#[test]
fn every_parameter_is_declared() {
    let (stack, stack_ctx) = common::align::open_stack_context("mantis-64");
    let (width, height) = stack.dimensions();
    let algo = registry::find_stack("laplacian").expect("laplacian must resolve by id");

    let resolved = params::resolve(algo.params(), &ParamValues::new(), &stack_ctx)
        .expect("resolve must succeed with no explicit overrides");
    let values = params::resolved_values(&resolved);
    assert_eq!(
        values.len(),
        algo.params().len(),
        "the resolved map must carry exactly one value per declared parameter"
    );

    let rect = Rect::new(0, 0, width, height);
    let tiles: Vec<_> = (0..stack.len())
        .map(|f| stack.read_tile(f, rect).expect("frame read"))
        .collect();
    let ctx = TileCtx::new(rect, &tiles);
    algo.fuse(&ctx, &values)
        .expect("fuse must succeed reading exactly the resolved schema values");
}

#[test]
fn metrics_reproduce_the_measured_baselines() {
    let (frame03, w, h, spp) = open_frame(common::mantis_512_dir().join("frames").join("03.tif"));
    let (frame00, ..) = open_frame(common::mantis_512_dir().join("frames").join("00.tif"));
    let (reference, ..) = open_frame(common::mantis_512_dir().join("reference.tif"));

    let lapvar_03 = metrics::laplacian_variance(&frame03, w, h, spp);
    let lapvar_ref = metrics::laplacian_variance(&reference, w, h, spp);
    let ssim_00 = metrics::block_mean_ssim(&frame00, &reference, w, h, spp);
    let psnr_00 = metrics::psnr(&frame00, &reference, w, h, spp);
    let ratio = lapvar_ref / lapvar_03;

    println!(
        "calibration: lapvar(03.tif)={lapvar_03:.1} lapvar(reference)={lapvar_ref:.1} \
         ratio={ratio:.4} ssim(00,reference)={ssim_00:.4} psnr(00,reference)={psnr_00:.4}"
    );

    assert!(
        (lapvar_03 - 285_247.0).abs() <= 1.0,
        "lapvar(03.tif) must reproduce 285,247 (+/- 1): got {lapvar_03}"
    );
    assert!(
        (ratio - 3.24).abs() < 0.005,
        "reference/03.tif lapvar ratio must reproduce 3.24 to two decimals: got {ratio:.4}"
    );
    assert!(
        (ssim_00 - 0.8420).abs() <= 0.0005,
        "block_mean_ssim(00.tif, reference) must reproduce 0.8420 (+/- 0.0005): got {ssim_00:.4}"
    );
    assert!(
        (psnr_00 - 24.70).abs() <= 0.01,
        "psnr(00.tif, reference) must reproduce 24.70 dB (+/- 0.01): got {psnr_00:.4}"
    );
}

#[test]
fn rejects_out_of_range_parameter() {
    let stack = TiffStack::open(common::mantis_512_dir()).expect("mantis-512 must open");
    let (width, height) = stack.dimensions();
    let rect = Rect::new(0, 0, width, height);
    let tiles: Vec<_> = (0..stack.len())
        .map(|f| stack.read_tile(f, rect).expect("frame read"))
        .collect();
    let ctx = TileCtx::new(rect, &tiles);
    let algo = registry::find_stack("laplacian").expect("laplacian must resolve by id");

    let mut cfg = ParamValues::new();
    cfg.insert("levels".to_string(), ParamValue::Int(999));
    match algo.fuse(&ctx, &cfg) {
        Err(AlgorithmError::Params(_)) => {}
        other => panic!("expected AlgorithmError::Params for an out-of-range value, got {other:?}"),
    }
}

/// Extracts the `rect` sub-window (in absolute coordinates of a
/// `full_width`-wide buffer) out of `samples`, chunky, `spp` samples per
/// pixel -- the windowing helper both quality tests below share, since
/// `crate::fuse::metrics` takes only a whole buffer plus its own
/// dimensions, never a rect.
fn extract_window(samples: &[u16], full_width: u32, rect: Rect, spp: u32) -> Vec<u16> {
    let row_len = rect.width as usize * spp as usize;
    let mut out = vec![0u16; rect.height as usize * row_len];
    for row in 0..rect.height as usize {
        let src_row = rect.y as usize + row;
        let src_start = (src_row * full_width as usize + rect.x as usize) * spp as usize;
        let dst_start = row * row_len;
        out[dst_start..dst_start + row_len]
            .copy_from_slice(&samples[src_start..src_start + row_len]);
    }
    out
}

/// **Recorded only; only the fixture dimensions are asserted.**
/// `reference.tif` is another stacker's composite from a different alignment
/// and fusion, so no SSIM/PSNR comparison isolates alignment: even at each
/// composite's best integer shift (up to +/-8 px) the metrics disagree: the
/// aligned composite leads on SSIM, the unaligned one on PSNR. Prints raw and
/// best-shift numbers, then sharpness.
#[test]
#[ignore = "measurement: prints the aligned and unaligned composites' similarity to reference.tif (raw and at the best integer shift) and their sharpness over the crop window"]
fn composite_similarity_to_reference_is_recorded() {
    let alignment = alignment();
    let aligned = aligned_result(&alignment);
    let unaligned = golden_result();
    let crop = aligned
        .crop
        .expect("aligned_result is declared at a crop rect");

    let (reference_full, rw, rh, rspp) = open_frame(common::mantis_512_dir().join("reference.tif"));
    assert_eq!(
        (rw, rh, rspp),
        (unaligned.width, unaligned.height, unaligned.spp)
    );

    let reference_window = extract_window(&reference_full, rw, crop, rspp);
    let unaligned_window =
        extract_window(&unaligned.composite, unaligned.width, crop, unaligned.spp);

    let ssim_aligned = metrics::block_mean_ssim(
        &aligned.composite,
        &reference_window,
        crop.width,
        crop.height,
        aligned.spp,
    );
    let psnr_aligned = metrics::psnr(
        &aligned.composite,
        &reference_window,
        crop.width,
        crop.height,
        aligned.spp,
    );
    let ssim_unaligned = metrics::block_mean_ssim(
        &unaligned_window,
        &reference_window,
        crop.width,
        crop.height,
        unaligned.spp,
    );
    let psnr_unaligned = metrics::psnr(
        &unaligned_window,
        &reference_window,
        crop.width,
        crop.height,
        unaligned.spp,
    );

    // Symmetric: the same +/-8 px search run once per composite, each
    // against its own best-matching reference window.
    // Capped at the real crop margin so shifted windows stay inside the frame.
    let search = [
        crop.x,
        crop.y,
        rw - crop.x - crop.width,
        rh - crop.y - crop.height,
    ]
    .into_iter()
    .min()
    .expect("four margins")
    .min(8) as i32;
    let best_shift_search = |composite: &[u16], spp: u32, unshifted_ssim: f64| {
        let mut best_shift = (0i32, 0i32);
        let mut best_ssim = unshifted_ssim;
        for dy in -search..=search {
            for dx in -search..=search {
                if dx == 0 && dy == 0 {
                    continue;
                }
                let shifted = Rect::new(
                    (crop.x as i32 + dx) as u32,
                    (crop.y as i32 + dy) as u32,
                    crop.width,
                    crop.height,
                );
                let window = extract_window(&reference_full, rw, shifted, rspp);
                let ssim =
                    metrics::block_mean_ssim(composite, &window, crop.width, crop.height, spp);
                if ssim > best_ssim {
                    best_ssim = ssim;
                    best_shift = (dx, dy);
                }
            }
        }
        let best_rect = Rect::new(
            (crop.x as i32 + best_shift.0) as u32,
            (crop.y as i32 + best_shift.1) as u32,
            crop.width,
            crop.height,
        );
        let best_window = extract_window(&reference_full, rw, best_rect, rspp);
        let psnr_best = metrics::psnr(composite, &best_window, crop.width, crop.height, spp);
        (best_shift, best_ssim, psnr_best)
    };

    let (aligned_best_shift, aligned_best_ssim, aligned_psnr_best) =
        best_shift_search(&aligned.composite, aligned.spp, ssim_aligned);
    let (unaligned_best_shift, unaligned_best_ssim, unaligned_psnr_best) =
        best_shift_search(&unaligned_window, unaligned.spp, ssim_unaligned);

    println!(
        "composite_similarity_to_reference_is_recorded: windowed(no shift) aligned ssim={ssim_aligned:.4} \
         psnr={psnr_aligned:.4} unaligned ssim={ssim_unaligned:.4} psnr={psnr_unaligned:.4} -- \
         aligned best-shift=({},{}) ssim={aligned_best_ssim:.4} psnr={aligned_psnr_best:.4} -- \
         unaligned best-shift=({},{}) ssim={unaligned_best_ssim:.4} psnr={unaligned_psnr_best:.4}",
        aligned_best_shift.0, aligned_best_shift.1, unaligned_best_shift.0, unaligned_best_shift.1
    );

    // The aligned path resamples through bicubic Catmull-Rom and the
    // unaligned path never resamples, which could blur the aligned composite.
    // The Laplacian variances below, over the same crop window, show whether it does.
    let frame03_lapvar = sharpest_frame_lapvar(crop);
    let aligned_lapvar =
        metrics::laplacian_variance(&aligned.composite, crop.width, crop.height, aligned.spp);
    let unaligned_lapvar =
        metrics::laplacian_variance(&unaligned_window, crop.width, crop.height, unaligned.spp);
    let aligned_ratio = aligned_lapvar / frame03_lapvar;
    let unaligned_ratio = unaligned_lapvar / frame03_lapvar;
    println!(
        "composite_similarity_to_reference_is_recorded: lapvar(aligned)={aligned_lapvar:.1} \
         lapvar(unaligned)={unaligned_lapvar:.1} lapvar(frame03 window)={frame03_lapvar:.1} \
         ratio(aligned)={aligned_ratio:.4} ratio(unaligned)={unaligned_ratio:.4} -- aligned \
         sharpness relative to unaligned: {:+.2}%",
        (aligned_ratio / unaligned_ratio - 1.0) * 100.0
    );
}

/// Laplacian variance of the sharpest single input frame (`03.tif`) over
/// `crop`.
fn sharpest_frame_lapvar(crop: Rect) -> f64 {
    let (frame03, w, _h, spp) = open_frame(common::mantis_512_dir().join("frames").join("03.tif"));
    let frame03_window = extract_window(&frame03, w, crop, spp);
    metrics::laplacian_variance(&frame03_window, crop.width, crop.height, spp)
}

/// The aligned composite's sharpness ratio over the sharpest single input
/// frame, over the crop window, **asserted** strictly greater than `1.0`,
/// without an absolute floor: fixture-specific magnitudes are recorded, not
/// asserted.
fn assert_aligned_composite_is_sharper_than_the_sharpest_frame(aligned: &FusionResult) {
    let crop = aligned
        .crop
        .expect("the aligned run is declared at a crop rect");
    let lapvar =
        metrics::laplacian_variance(&aligned.composite, crop.width, crop.height, aligned.spp);
    let frame03_lapvar = sharpest_frame_lapvar(crop);
    let ratio = lapvar / frame03_lapvar;
    println!(
        "aligned sharpness: lapvar(aligned)={lapvar:.1} lapvar(frame03 window)={frame03_lapvar:.1} ratio={ratio:.4}"
    );
    assert!(
        ratio > 1.0,
        "aligned sharpness: composite sharpness ratio {ratio} must exceed 1.0 over the crop window (sharper than the sharpest input frame)"
    );
}

/// Self-consistency against the anchor frame, no `reference.tif`. For every
/// non-anchor frame, compares that frame's warped window (through the real
/// [`WarpingReader`] path) against its raw, unwarped window, both measured
/// with [`metrics::block_mean_ssim`] against the anchor's own unwarped
/// window over the crop rect.
///
/// The assertion is directional and structural, never a fitted threshold:
///
/// 1. every frame that received a **non-identity** transform: aligned SSIM
///    strictly exceeds unaligned;
/// 2. every frame that received an **identity** transform (this fixture's
///    `FailurePolicy::IdentityFallback` frames): aligned SSIM equals
///    unaligned SSIM **exactly** -- not approximately, because
///    `WarpingReader`'s identity short-circuit (`crate::align::warp_reader`)
///    delegates straight to the inner reader, so the two windows are
///    bit-identical and the derived SSIM values are bit-identical too. That
///    is what this assertion actually proves: [`WarpingReader`] is applying
///    transforms correctly, not measuring solver noise;
/// 3. no frame degrades.
///
/// "Non-identity" means *received a warp*, not literally
/// `AlignStatus::Converged`: three of this fixture's seven non-anchor
/// frames `HitCap` (warped, but did not converge within the iteration cap)
/// and still receive a real, non-identity transform. Reading it as
/// "`Converged` only" would cover one frame instead of four.
///
/// No magnitude is asserted here: a fitted number would be tuned to this
/// one fixture. Every per-frame delta and the two mean deltas are printed
/// instead.
fn assert_each_frame_agrees_with_the_anchor(alignment: &StackAlignment) {
    let (stack, stack_ctx) = open_mantis_512();
    let (width, height) = (stack_ctx.width, stack_ctx.height);
    let spp = stack_ctx.samples_per_pixel;
    let crop = auto_crop(alignment, (width, height))
        .expect("the fixture's transforms are affine")
        .expect("the fixture's footprints intersect");

    let transforms: Vec<_> = alignment.frames.iter().map(|f| f.transform).collect();
    let reader = WarpingReader::new(&stack, (width, height), spp, transforms);

    let anchor = alignment.reference;
    let anchor_window = read_window(&stack, anchor, crop, spp);

    let mut all_deltas = Vec::new();
    let mut non_identity_deltas = Vec::new();

    for frame in &alignment.frames {
        if frame.frame == anchor {
            continue;
        }
        let unaligned_window = read_window(&stack, frame.frame, crop, spp);
        let aligned_window = read_window(&reader, frame.frame, crop, spp);

        let ssim_unaligned = metrics::block_mean_ssim(
            &unaligned_window,
            &anchor_window,
            crop.width,
            crop.height,
            spp,
        );
        let ssim_aligned = metrics::block_mean_ssim(
            &aligned_window,
            &anchor_window,
            crop.width,
            crop.height,
            spp,
        );
        let delta = ssim_aligned - ssim_unaligned;
        let is_identity = frame.transform == Transform::identity();

        println!(
            "per-frame alignment: frame {} \
             status={:?} identity={is_identity} unaligned_ssim={ssim_unaligned:.6} \
             aligned_ssim={ssim_aligned:.6} delta={delta:+.6}",
            frame.frame, frame.status
        );

        assert!(
            ssim_aligned >= ssim_unaligned,
            "per-frame alignment: frame {} must not degrade: aligned ssim {ssim_aligned} < unaligned {ssim_unaligned}",
            frame.frame
        );

        if is_identity {
            assert_eq!(
                aligned_window, unaligned_window,
                "per-frame alignment: frame {} has an identity transform, so WarpingReader's identity short-circuit \
                 must return bit-identical bytes",
                frame.frame
            );
            assert_eq!(
                ssim_aligned, ssim_unaligned,
                "per-frame alignment: frame {} has an identity transform: aligned and unaligned SSIM must match exactly",
                frame.frame
            );
        } else {
            assert!(
                ssim_aligned > ssim_unaligned,
                "per-frame alignment: frame {} received a non-identity transform: aligned ssim {ssim_aligned} must \
                 strictly exceed unaligned {ssim_unaligned}",
                frame.frame
            );
            non_identity_deltas.push(delta);
        }
        all_deltas.push(delta);
    }

    let mean_all = all_deltas.iter().sum::<f64>() / all_deltas.len() as f64;
    let mean_non_identity =
        non_identity_deltas.iter().sum::<f64>() / non_identity_deltas.len() as f64;
    println!(
        "per-frame alignment: mean delta over \
         {} non-anchor frames = {mean_all:+.6}; mean delta over {} non-identity frames = \
         {mean_non_identity:+.6}",
        all_deltas.len(),
        non_identity_deltas.len()
    );
}

fn assert_zmap_uses_several_sources(result: &FusionResult) {
    let distinct: std::collections::HashSet<u16> = result.zmap.iter().copied().collect();
    assert!(
        distinct.len() > 1,
        "Z-Map sources: the Z-Map must draw on more than one source frame, got {distinct:?}"
    );

    // "Winner varies by region": split the map into quadrants and require
    // that not every quadrant has the same single winner.
    let (w, h) = (result.width, result.height);
    let mut quadrant_winners = std::collections::HashSet::new();
    for (qy, qx) in [(0, 0), (0, 1), (1, 0), (1, 1)] {
        let x0 = qx * (w / 2);
        let y0 = qy * (h / 2);
        let mut counts: HashMap<u16, usize> = HashMap::new();
        for y in y0..(y0 + h / 2) {
            for x in x0..(x0 + w / 2) {
                *counts.entry(result.zmap[(y * w + x) as usize]).or_insert(0) += 1;
            }
        }
        let dominant = *counts.iter().max_by_key(|&(_, &c)| c).unwrap().0;
        quadrant_winners.insert(dominant);
    }
    assert!(
        quadrant_winners.len() > 1,
        "Z-Map sources: the dominant winner must not be identical in every quadrant"
    );
}

fn assert_zmap_indices_are_in_range(result: &FusionResult) {
    for &index in &result.zmap {
        assert_ne!(
            index, NO_SOURCE,
            "Z-Map index range: laplacian must never emit NO_SOURCE"
        );
        assert!(
            (index as usize) < result.frame_count,
            "Z-Map index range: index {index} is out of range for frame_count {}",
            result.frame_count
        );
    }
}

/// The fraction of pixels whose winner agrees with the majority winner of
/// their 8-neighbourhood.
fn spatial_coherence_fraction(zmap: &[u16], width: u32, height: u32) -> f64 {
    let mut agree = 0usize;
    let total = (width * height) as usize;
    for y in 0..height as i64 {
        for x in 0..width as i64 {
            let mut counts: HashMap<u16, usize> = HashMap::new();
            for dy in -1i64..=1 {
                for dx in -1i64..=1 {
                    if dx == 0 && dy == 0 {
                        continue;
                    }
                    let (nx, ny) = (x + dx, y + dy);
                    if nx < 0 || ny < 0 || nx >= width as i64 || ny >= height as i64 {
                        continue;
                    }
                    let idx = ny as u32 * width + nx as u32;
                    *counts.entry(zmap[idx as usize]).or_insert(0) += 1;
                }
            }
            // Keyed by `(count, Reverse(index))` so ties resolve to the lowest index
            // deterministically -- `HashMap` iteration order is not reproducible.
            if let Some((&majority, _)) = counts
                .iter()
                .max_by_key(|&(&index, &c)| (c, Reverse(index)))
            {
                let idx = (y as u32 * width + x as u32) as usize;
                if zmap[idx] == majority {
                    agree += 1;
                }
            }
        }
    }
    agree as f64 / total as f64
}

fn assert_zmap_is_spatially_coherent(result: &FusionResult) {
    let fraction = spatial_coherence_fraction(&result.zmap, result.width, result.height);
    let all8 = all_eight_identical_fraction(&result.zmap, result.width, result.height);
    println!("Z-Map coherence: majority-agreement={fraction:.4} all-8-identical={all8:.4}");
    assert!(
        fraction >= 0.60,
        "Z-Map coherence: 8-neighbourhood majority agreement must be >= 60%, got {:.2}%",
        fraction * 100.0
    );
}

/// The all-8-neighbours-identical fraction is the measure that actually
/// discriminates a structured Z-Map from noise (`spatial_coherence_fraction`'s
/// majority vote does not). Asserted `>= 55%` against a measured 55.95%
/// under this file's border convention and the 12.5% baseline a random
/// 8-way map produces.
fn assert_zmap_neighbourhood_is_uniform_well_above_the_random_baseline(result: &FusionResult) {
    let fraction = all_eight_identical_fraction(&result.zmap, result.width, result.height);
    println!(
        "Z-Map uniform neighbourhood: all-8-identical={:.4} \
         (old golden 0.1273, random baseline 0.125, target >= 0.55)",
        fraction
    );
    assert!(
        fraction >= 0.55,
        "Z-Map uniform neighbourhood: all-8-neighbours-identical fraction must be >= 55%, got {:.2}%",
        fraction * 100.0
    );
}

/// The composite and the Z-Map of the tiled (448/5) run equal the full-image
/// (1024/5) run byte for byte: the 160 px margin covers the composite's whole
/// dependency cone (`crate::fuse::laplacian`'s "Tiling").
fn assert_tiled_composite_and_zmap_are_exact(tiled: &FusionResult, single: &FusionResult) {
    assert_eq!(
        tiled.zmap, single.zmap,
        "tile invariance: the Z-Map at tile 448/5 must equal the single-tile (1024/5) Z-Map element for element"
    );
    assert_eq!(
        tiled.composite, single.composite,
        "tile invariance: the composite at tile 448/5 must equal the single-tile (1024/5) composite sample for sample"
    );
}

/// 480/5 plans interiors of 160, 160 and 192 (the 32 px remainder is
/// absorbed): the ragged last tile is exact too.
fn assert_ragged_tiling_composite_and_zmap_are_exact(ragged: &FusionResult, single: &FusionResult) {
    assert_eq!(
        ragged.zmap, single.zmap,
        "ragged tile invariance: the ragged (480/5) Z-Map must equal the single-tile (1024/5) Z-Map element for element"
    );
    assert_eq!(
        ragged.composite, single.composite,
        "ragged tile invariance: the ragged (480/5) composite must equal the single-tile (1024/5) composite sample for sample"
    );
}

/// Levels 3 and 4 plan their own (40 and 80 px) margins, at tile sizes that
/// leave a ragged last tile of their own (96 and 160 px).
#[test]
fn shallower_pyramids_are_exact_under_tiling() {
    for (levels, tile_size) in [(3u32, 184u32), (4, 340)] {
        let (stack, ctx) = open_mantis_512();
        let tiled = run_fusion(
            &format!("levels-{levels}-tiled"),
            tile_size,
            levels,
            1 << 30,
            &stack,
            ctx,
            None,
        );
        let (stack, ctx) = open_mantis_512();
        let single = run_fusion(
            &format!("levels-{levels}-single"),
            1024,
            levels,
            1 << 30,
            &stack,
            ctx,
            None,
        );
        assert_eq!(tiled.zmap, single.zmap, "levels {levels}: Z-Maps differ");
        assert_eq!(
            tiled.composite, single.composite,
            "levels {levels}: composites differ"
        );
    }
}

/// A run under a 1-byte in-flight budget fuses to the golden pin, which the
/// golden geometry's run under a 1 GiB budget matches too.
#[test]
fn result_is_deterministic() {
    let (stack, stack_ctx) = open_mantis_512();
    let one_byte = run_fusion("determinism-a", 448, 5, 1, &stack, stack_ctx, None);
    assert_golden_pin_matches_byte_for_byte(&one_byte);
}

fn assert_golden_pin_matches_byte_for_byte(result: &FusionResult) {
    let golden_dir = common::fixtures_dir().join("mantis-512").join("golden");
    let (golden_composite, gw, gh, gspp) = open_frame(golden_dir.join("laplacian.tif"));
    assert_eq!(
        (gw, gh, gspp),
        (result.width, result.height, result.spp),
        "golden pin: the golden composite's geometry must match a fresh 448/5 run"
    );
    assert_eq!(
        golden_composite, result.composite,
        "golden pin: the golden composite must be byte-for-byte identical to a fresh 448/5 run"
    );

    let (golden_zmap, zw, zh, zspp) = open_frame(golden_dir.join("laplacian-zmap.tif"));
    assert_eq!(
        (zw, zh, zspp),
        (result.width, result.height, 1),
        "golden pin: the golden Z-Map's geometry must match a fresh 448/5 run"
    );
    assert_eq!(
        golden_zmap, result.zmap,
        "golden pin: the golden Z-Map must be byte-for-byte identical to a fresh 448/5 run"
    );
}

/// The golden, single-tile and ragged runs, each computed once: the golden
/// pin, the Z-Map shape claims on the golden run, and tile invariance of the
/// 448/5 and 480/5 runs against the 1024/5 run.
#[test]
fn tiled_runs_match_the_golden_pin_and_the_single_tile_run() {
    let golden = golden_result();
    let single = single_tile_result();
    let ragged = ragged_result();

    assert_golden_pin_matches_byte_for_byte(&golden);
    assert_zmap_uses_several_sources(&golden);
    assert_zmap_indices_are_in_range(&golden);
    assert_zmap_is_spatially_coherent(&golden);
    assert_zmap_neighbourhood_is_uniform_well_above_the_random_baseline(&golden);
    assert_tiled_composite_and_zmap_are_exact(&golden, &single);
    assert_ragged_tiling_composite_and_zmap_are_exact(&ragged, &single);
}

/// The auto-crop of the fixture's real drift is smaller than the kernel-inset
/// frame on some axis and stays inside every frame's footprint.
fn assert_crop_of_the_real_drift_shrinks_and_is_contained(alignment: &StackAlignment) {
    let (_, stack_ctx) = open_mantis_512();
    let (width, height) = (stack_ctx.width, stack_ctx.height);
    let rect = auto_crop(alignment, (width, height))
        .expect("the fixture's transforms are affine")
        .expect("the fixture's footprints intersect");
    let inset_full = (width - 2 * KERNEL_RADIUS, height - 2 * KERNEL_RADIUS);
    println!("real-drift crop: crop = {rect:?}, inset full frame = {inset_full:?}");
    assert!(
        rect.width < inset_full.0 || rect.height < inset_full.1,
        "real-drift crop: {rect:?} is not smaller than the inset full frame {inset_full:?} \
         on any axis -- real drift did not shrink it"
    );
    let transforms: Vec<Transform> = alignment.frames.iter().map(|f| f.transform).collect();
    assert_contained(rect, &transforms, (width, height));
}

/// One alignment and one aligned run: the aligned composite is sharper than
/// the sharpest input frame, every non-anchor frame agrees with the anchor at
/// least as well once warped, and the auto-crop of that real drift shrinks
/// inside every footprint.
#[test]
fn aligned_run_is_sharper_and_each_frame_agrees_with_the_anchor() {
    let alignment = alignment();
    let aligned = aligned_result(&alignment);

    assert_aligned_composite_is_sharper_than_the_sharpest_frame(&aligned);
    assert_each_frame_agrees_with_the_anchor(&alignment);
    assert_crop_of_the_real_drift_shrinks_and_is_contained(&alignment);
}

/// Seeded 16-bit texture around `base`: every pixel is `base` plus a hashed
/// offset of at most `amplitude`.
fn hashed_texture(x: u32, y: u32, base: u16, amplitude: u16) -> u16 {
    let hash = (x * 7 + y * 13 + 5).wrapping_mul(2654435761u32);
    let unit = f64::from(hash >> 16) / 65535.0 - 0.5;
    (f64::from(base) + 2.0 * unit * f64::from(amplitude)) as u16
}

/// Two frames over one scene whose left half (x < `split`) carries a faint
/// texture and whose right half carries a texture three times stronger. Each
/// frame is in focus on exactly one half and flat on the other, so frame 0 is
/// the true source on the left and frame 1 on the right.
fn fine_detail_frames(width: u32, height: u32, split: u32) -> Vec<Tile> {
    let frame = |sharp_left: bool| {
        let mut samples = Vec::with_capacity((width * height) as usize);
        for y in 0..height {
            for x in 0..width {
                let amplitude = if x < split { 1000 } else { 3000 };
                let in_focus = (x < split) == sharp_left;
                samples.push(if in_focus {
                    hashed_texture(x, y, 30000, amplitude)
                } else {
                    30000
                });
            }
        }
        Tile {
            rect: Rect::new(0, 0, width, height),
            samples_per_pixel: 1,
            samples,
        }
    };
    vec![frame(true), frame(false)]
}

/// Pixels of the interior rows whose Z-Map entry is not the frame in focus
/// there.
fn wrong_source_count(zmap: &[u16], width: u32, height: u32, split: u32) -> usize {
    (8..height - 8)
        .flat_map(|y| (0..width).map(move |x| (x, y)))
        .filter(|&(x, y)| zmap[(y * width + x) as usize] != u16::from(x >= split))
        .count()
}

/// The score window must stay narrow enough that a strong neighbour does not
/// claim the pixels of a faint region next to it: the default window picks
/// the in-focus frame on more of the faint half's pixels than the wider
/// radius 8 window does.
#[test]
fn narrow_score_window_keeps_faint_detail_next_to_strong_detail() {
    let (width, height, split, levels) = (128u32, 64u32, 64u32, 3u32);
    let tiles = fine_detail_frames(width, height, split);

    let algo = registry::find_stack("laplacian").expect("laplacian must be registered");
    let mut values = ParamValues::new();
    values.insert("levels".to_string(), ParamValue::Int(i64::from(levels)));
    let rect = Rect::new(0, 0, width, height);
    let out = algo
        .fuse(&TileCtx::new(rect, &tiles), &values)
        .expect("fusion of the synthetic stack must succeed");
    let narrow = wrong_source_count(&out.zmap, width, height, split);

    // Level-0 winner of the same stack under a radius 8 window.
    let scores: Vec<Vec<f32>> = tiles
        .iter()
        .map(|tile| {
            let pyramid = build(&tile.samples, width, height, 1, levels).expect("pyramid");
            score_plane(&pyramid.levels()[0], 8)
        })
        .collect();
    let wide_zmap: Vec<u16> = scores[0]
        .iter()
        .zip(&scores[1])
        .map(|(a, b)| u16::from(b > a))
        .collect();
    let wide = wrong_source_count(&wide_zmap, width, height, split);

    assert!(
        narrow < wide,
        "the default window must misassign fewer pixels than radius 8: {narrow} against {wide}"
    );
}

const DISC_SIZE: usize = 80;
const DISC_RADIUS: i64 = 12;
const DISC_BLURS: [i64; 3] = [0, 5, 11];

/// Three frames of a disc at the centre of an 80 x 80 image, sharp in frame 0
/// and box-blurred by 5 and 11 px in the others, built with integer
/// arithmetic only: a horizontal then a vertical edge-clamped box pass, each
/// divided by the window size and floored.
fn disc_frames(disc: [i64; 3], ground: [i64; 3]) -> Vec<Vec<u16>> {
    let n = DISC_SIZE as i64;
    let centre = n / 2;
    let blur = |plane: &[i64], radius: i64, horizontal: bool| -> Vec<i64> {
        (0..n * n)
            .map(|p| {
                let (x, y) = (p % n, p / n);
                let sum: i64 = (-radius..=radius)
                    .map(|d| {
                        let (sx, sy) = if horizontal { (x + d, y) } else { (x, y + d) };
                        plane[(sy.clamp(0, n - 1) * n + sx.clamp(0, n - 1)) as usize]
                    })
                    .sum();
                sum / (2 * radius + 1)
            })
            .collect()
    };
    let sharp: Vec<Vec<i64>> = (0..3)
        .map(|c| {
            (0..n * n)
                .map(|p| {
                    let (dx, dy) = (p % n - centre, p / n - centre);
                    if dx * dx + dy * dy <= DISC_RADIUS * DISC_RADIUS {
                        disc[c]
                    } else {
                        ground[c]
                    }
                })
                .collect()
        })
        .collect();
    DISC_BLURS
        .iter()
        .map(|&radius| {
            let planes: Vec<Vec<i64>> = sharp
                .iter()
                .map(|plane| blur(&blur(plane, radius, true), radius, false))
                .collect();
            (0..DISC_SIZE * DISC_SIZE)
                .flat_map(|p| [planes[0][p], planes[1][p], planes[2][p]])
                .map(|v| v as u16)
                .collect()
        })
        .collect()
}

/// FNV-1a over the frames' samples as little-endian bytes.
fn frames_checksum(frames: &[Vec<u16>]) -> u64 {
    frames
        .iter()
        .flatten()
        .flat_map(|v| v.to_le_bytes())
        .fold(0xcbf2_9ce4_8422_2325u64, |h, byte| {
            (h ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
        })
}

/// The values of a checked-in expected image: one row per line after a `#`
/// header line.
fn expected_samples(text: &str) -> Vec<f64> {
    text.lines()
        .filter(|line| !line.starts_with('#'))
        .flat_map(str::split_whitespace)
        .map(|v| v.parse().expect("expected sample must parse"))
        .collect()
}

/// The 3-sample disc `frames` in a channel layout: grey is the Rec.601 luma of
/// each pixel narrowed to `u16`, grey with alpha adds an opaque alpha sample,
/// and RGBA keeps the colour and adds it.
fn layout_frames(frames: &[Vec<u16>], spp: usize) -> Vec<Vec<u16>> {
    const OPAQUE: u16 = 65535;
    frames
        .iter()
        .map(|frame| {
            frame
                .chunks_exact(3)
                .flat_map(|px| {
                    let [r, g, b] = [px[0], px[1], px[2]].map(f32::from);
                    let luma = (r * 0.299 + g * 0.587 + b * 0.114).clamp(0.0, 65535.0);
                    let grey = (luma + 0.5) as u16;
                    match spp {
                        1 => vec![grey],
                        2 => vec![grey, OPAQUE],
                        4 => vec![px[0], px[1], px[2], OPAQUE],
                        _ => px.to_vec(),
                    }
                })
                .collect()
        })
        .collect()
}

/// `laplacian` over the whole disc image as one tile at 3 levels, with range
/// projection `on` or off, in `u16` or in `f32`.
fn fuse_disc(frames: &[Vec<u16>], f32_output: bool, on: bool) -> Vec<f64> {
    let (n, count) = (DISC_SIZE as u32, frames.len());
    let spp = (frames[0].len() / (DISC_SIZE * DISC_SIZE)) as u32;
    let algo = registry::find_stack("laplacian").expect("laplacian must be registered");
    let mut explicit = ParamValues::new();
    explicit.insert("levels".to_string(), ParamValue::Int(3));
    explicit.insert("range-projection".to_string(), ParamValue::Bool(on));
    let resolved = params::resolve(
        algo.params(),
        &explicit,
        &StackContext::new(count, n, n, spp),
    )
    .expect("resolve must succeed");
    let values = params::resolved_values(&resolved);
    let rect = Rect::new(0, 0, n, n);
    if f32_output {
        let wide = frames
            .iter()
            .map(|f| f.iter().map(|&v| f32::from(v)).collect())
            .collect();
        let stack = MemStack::new(n, n, spp, wide);
        let ctx = TileCtx::on_demand(rect, count, spp, &stack);
        let out = algo
            .fuse_f32(&ctx, &values)
            .expect("f32 fusion must succeed");
        out.tile.samples.iter().map(|&v| f64::from(v)).collect()
    } else {
        let stack = MemStack::new(n, n, spp, frames.to_vec());
        let ctx = TileCtx::on_demand(rect, count, spp, &stack);
        let out = algo.fuse(&ctx, &values).expect("fusion must succeed");
        out.tile.samples.iter().map(|&v| f64::from(v)).collect()
    }
}

/// Name, disc colour, ground colour, frames checksum, expected `u16` and `f32` composites.
type DiscScene = (
    &'static str,
    [i64; 3],
    [i64; 3],
    u64,
    &'static str,
    &'static str,
);

/// A disc image of each polarity, so both luma bounds are taken, fused with
/// range projection on and compared sample by sample against expected
/// composites computed independently of this crate: within 1 count in `u16`
/// and within 1.0 count in `f32`. The frames' checksum guards the generator,
/// and the projection must change the composite or the check proves nothing.
#[test]
fn range_projection_matches_the_reference_expectation() {
    let scenes: [DiscScene; 2] = [
        (
            "bright disc on dark ground",
            [60000, 52000, 44000],
            [20000, 16000, 12000],
            0xcf9d_95b1_b303_4f3d,
            include_str!("../data/range-projection-bright-disc.txt"),
            include_str!("../data/range-projection-bright-disc-f32.txt"),
        ),
        (
            "dark disc on bright ground",
            [6000, 5000, 4000],
            [56000, 52000, 48000],
            0xe346_3fe1_9b99_b218,
            include_str!("../data/range-projection-dark-disc.txt"),
            include_str!("../data/range-projection-dark-disc-f32.txt"),
        ),
    ];
    for (scene, disc, ground, checksum, u16_text, f32_text) in scenes {
        let frames = disc_frames(disc, ground);
        assert_eq!(
            frames_checksum(&frames),
            checksum,
            "{scene}: the generated frames differ from the ones the expectation was made from"
        );
        for (format, f32_output, text) in [("u16", false, u16_text), ("f32", true, f32_text)] {
            assert_projects_to_expectation(&format!("{scene} {format}"), &frames, f32_output, text);
        }
    }
}

/// Fuses `frames` with range projection on and off, requires the projection to
/// change the composite, and compares the projected one sample by sample with
/// the expected text: within 1 count in `u16`, 1.0 in `f32`.
fn assert_projects_to_expectation(label: &str, frames: &[Vec<u16>], f32_output: bool, text: &str) {
    let on = fuse_disc(frames, f32_output, true);
    let off = fuse_disc(frames, f32_output, false);
    let expected = expected_samples(text);
    assert_eq!(on.len(), expected.len(), "{label}: sample count");
    assert!(
        on.iter().zip(&off).any(|(a, b)| a != b),
        "{label}: range projection changed nothing"
    );
    let (index, largest) = on
        .iter()
        .zip(&expected)
        .map(|(a, b)| (a - b).abs())
        .enumerate()
        .fold(
            (0, 0.0),
            |best, (i, d)| if d > best.1 { (i, d) } else { best },
        );
    assert!(
        largest <= 1.0,
        "{label}: sample {index} is {largest} counts from the expectation"
    );
}

/// Name, samples per pixel, then per scene (bright disc, dark disc) the frames'
/// checksum and the expected `u16` and `f32` composites.
type LayoutScenes = (&'static str, usize, [(u64, &'static str, &'static str); 2]);

/// The scene colours of the two discs, as in [`range_projection_matches_the_reference_expectation`].
const LAYOUT_DISCS: [([i64; 3], [i64; 3]); 2] = [
    ([60000, 52000, 44000], [20000, 16000, 12000]),
    ([6000, 5000, 4000], [56000, 52000, 48000]),
];

macro_rules! layout_scene {
    ($checksum:expr, $name:literal) => {
        (
            $checksum,
            include_str!(concat!("../data/range-projection-", $name, ".txt")),
            include_str!(concat!("../data/range-projection-", $name, "-f32.txt")),
        )
    };
}

/// Grey, grey with alpha and RGBA stacks derived from the disc scenes project
/// to the expected composites, alpha sample included: the range reads the colour
/// samples only, and the offset leaves alpha alone.
#[test]
fn range_projection_channel_layouts_match_the_prototype() {
    let layouts: [LayoutScenes; 3] = [
        (
            "grey",
            1,
            [
                layout_scene!(0xe7fb_fa39_c51e_bf09, "grey-bright-disc"),
                layout_scene!(0x25ee_7e58_ec6c_5e00, "grey-dark-disc"),
            ],
        ),
        (
            "grey with alpha",
            2,
            [
                layout_scene!(0x1287_c333_b26c_48a1, "grey-alpha-bright-disc"),
                layout_scene!(0x2361_9b65_d9a1_a7c0, "grey-alpha-dark-disc"),
            ],
        ),
        (
            "RGBA",
            4,
            [
                layout_scene!(0xfe96_e716_5d09_a705, "rgba-bright-disc"),
                layout_scene!(0xaaf2_c560_eeea_62d8, "rgba-dark-disc"),
            ],
        ),
    ];
    for (layout, spp, scenes) in layouts {
        for (polarity, ((disc, ground), (checksum, u16_text, f32_text))) in ["bright", "dark"]
            .into_iter()
            .zip(LAYOUT_DISCS.into_iter().zip(scenes))
        {
            let frames = layout_frames(&disc_frames(disc, ground), spp);
            assert_eq!(
                frames_checksum(&frames),
                checksum,
                "{layout} {polarity} disc: the generated frames differ from the ones the expectation was made from"
            );
            for (format, f32_output, text) in [("u16", false, u16_text), ("f32", true, f32_text)] {
                assert_projects_to_expectation(
                    &format!("{layout} {polarity} disc {format}"),
                    &frames,
                    f32_output,
                    text,
                );
            }
        }
    }
}

/// Fewer pixels than this carry no reading.
const RING_FLOOR: usize = 200;

/// Rec.601 luma in 8-bit levels of the difference of two 3-sample pixels.
fn luma8(pixel: &[f64], minus: &[f64]) -> f64 {
    let level = |c: usize| (pixel[c] - minus[c]) / 257.0;
    level(0) * 0.299 + level(1) * 0.587 + level(2) * 0.114
}

fn luma8_plane(image: &[f64]) -> Vec<f64> {
    image
        .chunks_exact(3)
        .map(|px| luma8(px, &[0.0; 3]))
        .collect()
}

/// A Gaussian blur of `sigma` px over one square plane: `8 sigma + 1` taps
/// (made odd), mirrored about the edge pixel.
fn gaussian(plane: &[f64], sigma: f64) -> Vec<f64> {
    let n = noisy_ring::SIZE as isize;
    let r = (((8.0 * sigma + 1.0).round() as isize) | 1) / 2;
    let weights: Vec<f64> = (-r..=r)
        .map(|i| (-0.5 * (i as f64 / sigma).powi(2)).exp())
        .collect();
    let total: f64 = weights.iter().sum();
    let mirror = |i: isize| {
        let i = i.abs();
        if i < n { i } else { 2 * (n - 1) - i }
    };
    let pass = |plane: &[f64], step: (isize, isize)| -> Vec<f64> {
        (0..n * n)
            .map(|p| {
                let sum: f64 = (-r..=r)
                    .zip(&weights)
                    .map(|(d, &w)| {
                        let x = mirror(p % n + d * step.0);
                        let y = mirror(p / n + d * step.1);
                        w * plane[(y * n + x) as usize]
                    })
                    .sum();
                sum / total
            })
            .collect()
    };
    pass(&pass(plane, (1, 0)), (0, 1))
}

/// Gradient magnitude of a square plane: central differences, one-sided at
/// the edges.
fn gradient_magnitude(plane: &[f64]) -> Vec<f64> {
    let n = noisy_ring::SIZE;
    let slope = |at: &dyn Fn(usize) -> f64, i: usize| {
        let (a, b) = (i.saturating_sub(1), (i + 1).min(n - 1));
        (at(b) - at(a)) / (b - a) as f64
    };
    (0..n * n)
        .map(|p| {
            let (x, y) = (p % n, p / n);
            slope(&|x| plane[y * n + x], x).hypot(slope(&|y| plane[y * n + x], y))
        })
        .collect()
}

/// The `q` quantile of `values`, linearly interpolated.
fn quantile(mut values: Vec<f64>, q: f64) -> f64 {
    values.sort_by(f64::total_cmp);
    let at = q * (values.len() - 1) as f64;
    let (lo, hi) = (values[at.floor() as usize], values[at.ceil() as usize]);
    lo + (hi - lo) * (at - at.floor())
}

/// How patchy, hard-edged and grain-changing the correction `on - off` is over
/// the `zone` pixels, with the pixel counts behind the readings.
struct RingReadings {
    texture: f64,
    border: f64,
    grain: f64,
    lifted: usize,
    changed: usize,
}

fn ring_readings(on: &[f64], off: &[f64], zone: &[usize]) -> RingReadings {
    let correction: Vec<f64> = on
        .chunks_exact(3)
        .zip(off.chunks_exact(3))
        .map(|(a, b)| luma8(a, b))
        .collect();
    let changed: Vec<usize> = zone
        .iter()
        .copied()
        .filter(|&p| correction[p].abs() > 4.0 / 257.0)
        .collect();

    let fine = gaussian(&correction, 2.0);
    let mean = gaussian(&fine, 8.0);
    let square = gaussian(&fine.iter().map(|v| v * v).collect::<Vec<_>>(), 8.0);
    let relative: Vec<f64> = zone
        .iter()
        .filter(|&&p| mean[p].abs() > 0.5)
        .map(|&p| (square[p] - mean[p] * mean[p]).max(0.0).sqrt() / mean[p].abs())
        .collect();
    let lifted = relative.len();
    let texture = if lifted >= RING_FLOOR {
        quantile(relative, 0.5)
    } else {
        0.0
    };

    let steepest = |sigma: f64| {
        let gradient = gradient_magnitude(&gaussian(&correction, sigma));
        quantile(zone.iter().map(|&p| gradient[p]).collect(), 0.999)
    };
    let grain_of = |image: &[f64]| {
        let y = luma8_plane(image);
        let smooth = gaussian(&y, 1.0);
        let detail: Vec<f64> = changed.iter().map(|&p| y[p] - smooth[p]).collect();
        let mean = detail.iter().sum::<f64>() / detail.len() as f64;
        (detail.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / detail.len() as f64).sqrt()
    };
    let (border, grain) = if changed.len() >= RING_FLOOR {
        (
            steepest(1.0) / steepest(2.5),
            (grain_of(on) / grain_of(off)).ln().abs(),
        )
    } else {
        (0.0, 0.0)
    };
    RingReadings {
        texture,
        border,
        grain,
        lifted,
        changed: changed.len(),
    }
}

/// `laplacian` over the whole ring stack as one tile at 5 levels, in `u16`.
fn fuse_ring(stack: &MemStack<u16>, projection_radius: Option<i64>) -> Vec<f64> {
    let n = noisy_ring::SIZE as u32;
    let algo = registry::find_stack("laplacian").expect("laplacian must be registered");
    let mut explicit = ParamValues::new();
    explicit.insert("levels".to_string(), ParamValue::Int(5));
    if let Some(radius) = projection_radius {
        explicit.insert("range-projection".to_string(), ParamValue::Bool(true));
        explicit.insert(
            "range-projection-radius".to_string(),
            ParamValue::Int(radius),
        );
    }
    let resolved = params::resolve(
        algo.params(),
        &explicit,
        &StackContext::new(stack.frames.len(), n, n, 3),
    )
    .expect("resolve must succeed");
    let ctx = TileCtx::on_demand(Rect::new(0, 0, n, n), stack.frames.len(), 3, stack);
    let out = algo
        .fuse(&ctx, &params::resolved_values(&resolved))
        .expect("fusion must succeed");
    out.tile.samples.iter().map(|&v| f64::from(v)).collect()
}

/// On a noisy stack with a dark ring, the range projection of every radius
/// lifts the ground 8 to 64 px from the disc towards the sharp scene without
/// round patches, a hard border or a change of grain.
#[test]
fn range_projection_on_noise_leaves_no_discs_border_or_grain_change() {
    let truth = luma8_plane(
        &noisy_ring::scene()
            .iter()
            .flat_map(|&v| [f64::from(v) * 65535.0; 3])
            .collect::<Vec<_>>(),
    );
    let zone: Vec<usize> = (0..noisy_ring::SIZE * noisy_ring::SIZE)
        .filter(|&p| (8.0..=64.0).contains(&noisy_ring::disc_distance(p)))
        .collect();
    let error = |image: &[f64]| {
        let y = luma8_plane(image);
        zone.iter().map(|&p| (y[p] - truth[p]).abs()).sum::<f64>() / zone.len() as f64
    };

    let mut misses = Vec::new();
    for sigma in [0.004, 0.009] {
        let stack = noisy_ring::stack(sigma);
        let off = fuse_ring(&stack, None);
        for radius in 2..=8 {
            let on = fuse_ring(&stack, Some(radius));
            let read = ring_readings(&on, &off, &zone);
            let (on_error, off_error) = (error(&on), error(&off));
            let case = format!(
                "sigma {sigma} radius {radius}: texture {:.4} ({} px), border {:.4} and grain {:.4} ({} px), ring error {on_error:.4} against {off_error:.4} off",
                read.texture, read.lifted, read.border, read.grain, read.changed
            );
            println!("{case}");
            let texture_limit = if radius < 4 { 0.60 } else { 0.5298 };
            if read.lifted < RING_FLOOR
                || read.changed < RING_FLOOR
                || read.texture > texture_limit
                || read.border > 1.50
                || read.grain > 0.0251
                || on_error >= off_error
            {
                misses.push(case);
            }
        }
    }
    assert!(
        misses.is_empty(),
        "outside the limits:\n{}",
        misses.join("\n")
    );
}
