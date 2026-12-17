// SPDX-License-Identifier: GPL-3.0-only

//! Fixture-backed driver tests for `weighted-average` and `depth-map` over
//! `fixtures/mantis-512`. The scheduler's `levels` comes from
//! `algo.tile_support(&values)`, the same bridge the CLI uses; and
//! `levels_override` exists solely for the halo-free comparison
//! (`the_trait_default_would_have_seamed`).

use crate::common;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use common::align::{XorShift32, blurred_scene, similarity_about, stack_context};

use focusforge_core::algorithm::{
    AlgorithmError, AlignContext, AlignStatus, ReadBuf, ReadReq, StackAlgorithm, TileCtx,
    TileOutput, TileReader,
};
use focusforge_core::align::{FailurePolicy, Transform, WarpingReader, align_stack};
use focusforge_core::fuse::live::{FoldAlignment, LiveDepthMap, LiveFold};
use focusforge_core::fuse::weighted_average;
use focusforge_core::fuse::{FusionConsumer, FusionGeometry, Plane, build, metrics};
use focusforge_core::gpu::{AlignBackend, EccMomentSession, EccSessionRequest};
use focusforge_core::io::{FrameDesc, FrameReader, Rect, TiffSpec, TiffStack, TiffWriter};
use focusforge_core::params::{self, ParamValue, ParamValues, StackContext};
use focusforge_core::registry;
use focusforge_core::test_algorithms::MemStack;
use focusforge_core::tile::plan::{TilePlan, TileSupport};
use focusforge_core::tile::{SampleFormat, Tile, TileScheduler, TileSchedulerOptions};
use focusforge_core::zmap::NO_SOURCE;
use focusforge_core::zmap::metrics::all_eight_identical_fraction;

/// One fusion run's outputs, read back from disk into plain sample buffers.
struct FusionResult {
    composite: Vec<u16>,
    zmap: Vec<u16>,
    width: u32,
    height: u32,
    spp: u32,
    frame_count: usize,
}

/// Runs `algo_id` at `(tile_size, levels)` over `fixtures/mantis-512` into a
/// per-call temporary directory (`<label>.tif` + `-zmap.tif`), and reads both
/// back. `levels` comes from `algo.tile_support(&values)` unless
/// `levels_override` is given, which only the seam demonstration uses.
fn run_fusion(
    algo_id: &str,
    label: &str,
    tile_size: u32,
    explicit: &ParamValues,
    levels_override: Option<u32>,
) -> FusionResult {
    let stack = TiffStack::open(common::mantis_512_dir()).expect("mantis-512 must open");
    run_fusion_over(
        stack_context(&stack),
        &stack,
        algo_id,
        label,
        tile_size,
        explicit,
        levels_override,
    )
}

/// [`run_fusion`] over `reader`, which serves the frames `stack_ctx`
/// describes (the same stack, a warping reader wrapped around it, or
/// in-memory frames).
fn run_fusion_over(
    stack_ctx: StackContext,
    reader: &dyn TileReader,
    algo_id: &str,
    label: &str,
    tile_size: u32,
    explicit: &ParamValues,
    levels_override: Option<u32>,
) -> FusionResult {
    let (width, height) = (stack_ctx.width, stack_ctx.height);
    let spp = stack_ctx.samples_per_pixel;
    let frame_count = stack_ctx.frame_count;

    let algo =
        registry::find_stack(algo_id).unwrap_or_else(|e| panic!("{algo_id} must resolve: {e}"));
    let resolved =
        params::resolve(algo.params(), explicit, &stack_ctx).expect("resolve must succeed");
    let values = params::resolved_values(&resolved);

    // The same bridge `crates/cli/src/stack.rs` uses: the algorithm names
    // its own margin requirement, never a number this test supplies
    // separately.
    let support = levels_override
        .map(TileSupport::from)
        .unwrap_or_else(|| algo.tile_support(&values));

    // Unique per call, so concurrent test processes never share an output path.
    let temp = common::target_tmp();
    let composite_path = temp.path().join(format!("{label}.tif"));
    let zmap_path = temp.path().join(format!("{label}-zmap.tif"));

    let scheduler_scratch = temp.path().join("scheduler");
    let mut options = TileSchedulerOptions::explicit_budget(scheduler_scratch, 1 << 30);
    options.apply_support(support);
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
            crop: None,
            description: None,
        },
    )
    .expect("consumer must create");
    scheduler.run(&consumer).expect("run must succeed");
    consumer.finish().expect("finish must succeed");

    let full_rect = Rect::new(0, 0, width, height);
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
        width,
        height,
        spp,
        frame_count,
    }
}

fn no_explicit() -> ParamValues {
    ParamValues::new()
}

/// The [`StackContext`] `frames` describes.
fn context(frames: &MemStack<u16>) -> StackContext {
    StackContext::new(frames.frames.len(), frames.width, frames.height, frames.spp)
}

fn weighted_average_tiled() -> FusionResult {
    run_fusion(
        "weighted-average",
        "weighted-average-256",
        256,
        &no_explicit(),
        None,
    )
}

/// The single-tile run at the declared maximum `weight-exponent`.
fn weighted_average_single_tile_at_exponent_8() -> FusionResult {
    let mut explicit = ParamValues::new();
    explicit.insert("weight-exponent".to_string(), ParamValue::Float(8.0));
    run_fusion(
        "weighted-average",
        "weighted-average-704-exponent-8",
        704,
        &explicit,
        None,
    )
}

fn weighted_average_single_tile() -> FusionResult {
    run_fusion(
        "weighted-average",
        "weighted-average-704",
        704,
        &no_explicit(),
        None,
    )
}

/// The same tiled (256) run, but with the scheduler forced to the trait
/// *default* `tile_support` would answer (`0`, i.e. no halo at all) --
/// the halo-free comparison the rest of this suite checks against.
fn weighted_average_forced_to_the_default_levels() -> FusionResult {
    run_fusion(
        "weighted-average",
        "weighted-average-256-levels0",
        256,
        &no_explicit(),
        Some(0),
    )
}

fn depth_map_tiled() -> FusionResult {
    run_fusion("depth-map", "depth-map-256", 256, &no_explicit(), None)
}

fn depth_map_single_tile() -> FusionResult {
    run_fusion("depth-map", "depth-map-704", 704, &no_explicit(), None)
}

/// `depth-map` at `(score-radius, smoothing-radius) = (0, 0)`, single-tile
/// so the coherence comparison is not confounded by any tiling seam.
fn depth_map_zero_radius() -> FusionResult {
    let mut explicit = ParamValues::new();
    explicit.insert("score-radius".to_string(), ParamValue::Int(0));
    explicit.insert("smoothing-radius".to_string(), ParamValue::Int(0));
    run_fusion(
        "depth-map",
        "depth-map-704-zero-radius",
        704,
        &explicit,
        None,
    )
}

/// Every frame of `fixtures/mantis-512` with its width, height and samples
/// per pixel -- the source data the output checks compare against.
type SourceFrames = (Vec<Vec<u16>>, u32, u32, u32);

fn all_frames() -> SourceFrames {
    let stack = TiffStack::open(common::mantis_512_dir()).expect("mantis-512 must open");
    let (width, height) = stack.dimensions();
    let spp = stack.header(0).samples_per_pixel;
    let rect = Rect::new(0, 0, width, height);
    let frames = (0..stack.len())
        .map(|f| stack.read_tile(f, rect).expect("frame read").samples)
        .collect();
    (frames, width, height, spp)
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

/// Reimplements `crate::fuse::laplacian::score_plane`'s **documented** rule
/// -- a `(2*radius+1)`-square, clamp-to-edge sum of `|L|` over every
/// channel, in the pinned separable two-pass order -- directly against
/// [`Plane`]'s public accessors. This test crate cannot call the
/// crate-internal (`pub(crate)`) implementation, and should not: this is an
/// independent oracle for the published rule, not a second call to the code
/// under test.
fn reference_score_plane(level: &Plane, radius: u32) -> Vec<f32> {
    let width = level.width();
    let height = level.height();
    let spp = level.samples_per_pixel();
    let data = level.data();
    let r = radius as i64;
    let pixel_count = width as usize * height as usize;
    let clamp = |v: i64, dim: u32| v.clamp(0, dim as i64 - 1) as u32;

    let mut row_sums = vec![0.0f32; pixel_count];
    for y in 0..height {
        for x in 0..width {
            let mut acc = 0.0f32;
            for dx in -r..=r {
                let sx = clamp(x as i64 + dx, width);
                for c in 0..spp {
                    acc += data[((y * width + sx) * spp + c) as usize].abs();
                }
            }
            row_sums[(y * width + x) as usize] = acc;
        }
    }
    let mut scores = vec![0.0f32; pixel_count];
    for y in 0..height {
        for x in 0..width {
            let mut acc = 0.0f32;
            for dy in -r..=r {
                let sy = clamp(y as i64 + dy, height);
                acc += row_sums[(sy * width + x) as usize];
            }
            scores[(y * width + x) as usize] = acc;
        }
    }
    scores
}

#[test]
fn both_algorithms_are_registered() {
    for id in ["weighted-average", "depth-map"] {
        let algo = registry::find_stack(id).unwrap_or_else(|e| panic!("{id} must resolve: {e}"));
        assert_eq!(algo.id(), id);
        assert!(!algo.display_name().is_empty());
        assert!(
            !algo.params().is_empty(),
            "{id} must declare a non-empty schema"
        );
    }
}

#[test]
fn every_parameter_is_declared() {
    let (stack, stack_ctx) = common::align::open_stack_context("mantis-64");
    let (width, height) = (stack_ctx.width, stack_ctx.height);
    let rect = Rect::new(0, 0, width, height);
    let tiles: Vec<_> = (0..stack.len())
        .map(|f| stack.read_tile(f, rect).expect("frame read"))
        .collect();
    let ctx = TileCtx::new(rect, &tiles);

    for id in ["weighted-average", "depth-map"] {
        let algo = registry::find_stack(id).unwrap_or_else(|e| panic!("{id} must resolve: {e}"));
        let resolved = params::resolve(algo.params(), &ParamValues::new(), &stack_ctx)
            .expect("resolve must succeed with no explicit overrides");
        let values = params::resolved_values(&resolved);
        assert_eq!(
            values.len(),
            algo.params().len(),
            "{id}: the resolved map must carry exactly one value per declared parameter"
        );
        algo.fuse(&ctx, &values)
            .unwrap_or_else(|e| panic!("{id} must fuse reading exactly the resolved schema: {e}"));
    }
}

fn assert_both_outputs_are_produced(weighted_average: &FusionResult, depth_map: &FusionResult) {
    for (id, result) in [
        ("weighted-average", weighted_average),
        ("depth-map", depth_map),
    ] {
        let pixel_count = (result.width * result.height) as usize;
        assert_eq!(
            result.composite.len(),
            pixel_count * result.spp as usize,
            "{id} outputs: composite length"
        );
        assert_eq!(result.zmap.len(), pixel_count, "{id} outputs: Z-Map length");
        for &index in &result.zmap {
            assert_ne!(
                index, NO_SOURCE,
                "{id} outputs: neither algorithm may emit NO_SOURCE"
            );
            assert!(
                (index as usize) < result.frame_count,
                "{id} outputs: Z-Map index {index} is out of range for frame_count {}",
                result.frame_count
            );
        }
    }
}

/// The default `radius` and `weight-exponent` the weighted-average schema
/// resolves to over `source`.
fn resolved_weight_config(source: &SourceFrames) -> (u32, f32) {
    let (frames, width, height, spp) = source;
    let stack_ctx = StackContext::new(frames.len(), *width, *height, *spp);
    let algo = registry::find_stack("weighted-average").expect("weighted-average must resolve");
    let resolved = params::resolve(algo.params(), &ParamValues::new(), &stack_ctx)
        .expect("resolve must succeed");
    let values = params::resolved_values(&resolved);
    let radius = values
        .get("radius")
        .and_then(ParamValue::as_i64)
        .expect("radius must resolve") as u32;
    let exponent = values
        .get("weight-exponent")
        .and_then(ParamValue::as_f64)
        .expect("weight-exponent must resolve") as f32;
    (radius, exponent)
}

/// Every frame's windowed score plane, from the published rule.
fn reference_scores(source: &SourceFrames, radius: u32) -> Vec<Vec<f32>> {
    let (frames, width, height, spp) = source;
    frames
        .iter()
        .map(|samples| {
            let pyramid = build(samples, *width, *height, *spp, 1).expect("build must succeed");
            reference_score_plane(&pyramid.levels()[0], radius)
        })
        .collect()
}

/// The frame with the largest `key(score)` at each pixel, the lowest index on
/// a tie.
fn argmax_frames(scores: &[Vec<f32>], key: impl Fn(f32) -> f64) -> Vec<u16> {
    let mut best = vec![f64::NEG_INFINITY; scores[0].len()];
    let mut winner = vec![0u16; scores[0].len()];
    for (f, plane) in scores.iter().enumerate() {
        for (p, &score) in plane.iter().enumerate() {
            let weight = key(score);
            if weight > best[p] {
                best[p] = weight;
                winner[p] = f as u16;
            }
        }
    }
    winner
}

/// The Z-Map is the argmax of the published `f32` weight over the reference
/// scores (strictly greater, lowest index on a tie).
fn assert_weighted_average_zmap_follows_its_rule(
    spp: u32,
    scores: &[Vec<f32>],
    exponent: f32,
    radius: u32,
    result: &FusionResult,
) {
    let scale = weighted_average::weight_scale(spp, radius, exponent);
    let expected = argmax_frames(scores, |score| {
        f64::from(weighted_average::blend_weight(score, exponent, scale))
    });
    assert_eq!(
        result.zmap, expected,
        "weighted-average Z-Map rule at exponent {exponent}: the recorded index must be the \
         lowest-indexed frame attaining the maximum published f32 weight"
    );
}

/// The blend with `f64` weights `score ^ exponent` and `f64` sums in ascending
/// frame order, narrowed the way the output is (`floor(clamp(v, 0, 65535) + 0.5)`).
fn f64_weight_composite(source: &SourceFrames, scores: &[Vec<f32>], exponent: f32) -> Vec<u16> {
    let (frames, width, height, spp) = source;
    let spp = *spp as usize;
    let mut out = vec![0u16; (*width * *height) as usize * spp];
    for p in 0..(*width * *height) as usize {
        let weights: Vec<f64> = scores
            .iter()
            .map(|plane| f64::from(plane[p]).powf(f64::from(exponent)))
            .collect();
        let den: f64 = weights.iter().sum();
        for c in 0..spp {
            let value = if den > 0.0 {
                let num: f64 = weights
                    .iter()
                    .zip(frames)
                    .map(|(w, frame)| w * f64::from(frame[p * spp + c]))
                    .sum();
                num / den
            } else {
                frames
                    .iter()
                    .map(|f| f64::from(f[p * spp + c]))
                    .sum::<f64>()
                    / frames.len() as f64
            };
            out[p * spp + c] = (value.clamp(0.0, 65535.0) + 0.5).floor() as u16;
        }
    }
    out
}

/// Largest and mean absolute 16-bit difference between two composites.
fn composite_deviation(a: &[u16], b: &[u16]) -> (u32, f64) {
    let max = a
        .iter()
        .zip(b)
        .map(|(x, y)| u32::from(x.abs_diff(*y)))
        .max();
    let sum: u64 = a
        .iter()
        .zip(b)
        .map(|(x, y)| u64::from(x.abs_diff(*y)))
        .sum();
    (max.unwrap_or(0), sum as f64 / a.len() as f64)
}

/// The `f32` weight against an `f64`-weight oracle, at the default exponent and
/// at the declared maximum of 8.0: the composites differ by at most
/// [`MAX_COMPOSITE_DEVIATION`] 16-bit steps, and the Z-Map names the raw-score
/// argmax on at least [`MIN_ZMAP_AGREEMENT`] of the pixels.
fn assert_f32_weight_stays_within_its_bound(
    source: &SourceFrames,
    scores: &[Vec<f32>],
    radius: u32,
    runs: [(f32, &FusionResult); 2],
) {
    let raw_argmax = argmax_frames(scores, f64::from);
    for (exponent, result) in runs {
        let (max, mean) = composite_deviation(
            &result.composite,
            &f64_weight_composite(source, scores, exponent),
        );
        let agreeing = result
            .zmap
            .iter()
            .zip(&raw_argmax)
            .filter(|(a, b)| a == b)
            .count();
        let agreement = agreeing as f64 / raw_argmax.len() as f64;
        println!(
            "f32 weight, radius {radius}, exponent {exponent}: composite vs f64 weight max {max} mean {mean:.5} LSB, \
             Z-Map agrees with the raw-score argmax on {agreement:.6}"
        );
        assert!(
            max <= MAX_COMPOSITE_DEVIATION,
            "exponent {exponent}: composite deviates from the f64 weight by {max} LSB"
        );
        assert!(
            agreement >= MIN_ZMAP_AGREEMENT,
            "exponent {exponent}: Z-Map agrees with the raw-score argmax on only {agreement}"
        );
    }
}

const MAX_COMPOSITE_DEVIATION: u32 = 1;
const MIN_ZMAP_AGREEMENT: f64 = 0.9999;

fn assert_depth_map_composite_is_its_zmap(source: &SourceFrames, result: &FusionResult) {
    let (frames, width, height, spp) = source;
    let spp_usize = *spp as usize;

    for p in 0..(*width as usize * *height as usize) {
        let f = result.zmap[p] as usize;
        let base = p * spp_usize;
        for c in 0..spp_usize {
            assert_eq!(
                result.composite[base + c],
                frames[f][base + c],
                "depth-map composite: pixel {p} channel {c}: composite must equal frames[zmap[p]][p]"
            );
        }
    }
}

fn assert_tiled_matches_single_tile_for_each(
    wa_tiled: &FusionResult,
    wa_single: &FusionResult,
    dm_tiled: &FusionResult,
    dm_single: &FusionResult,
) {
    assert_eq!(
        wa_tiled.zmap, wa_single.zmap,
        "weighted-average: tiled (256) and single-tile (704) Z-Maps must be exactly equal"
    );
    assert_eq!(
        wa_tiled.composite, wa_single.composite,
        "weighted-average: tiled (256) and single-tile (704) composites must be exactly equal \
         -- the margin covers the whole reach and no `collapse` follows it"
    );

    assert_eq!(
        dm_tiled.zmap, dm_single.zmap,
        "depth-map: tiled (256) and single-tile (704) Z-Maps must be exactly equal"
    );
    assert_eq!(
        dm_tiled.composite, dm_single.composite,
        "depth-map: tiled (256) and single-tile (704) composites must be exactly equal -- the \
         composite is a copy of the winning frame's own samples, so an exact Z-Map gives an \
         exact composite"
    );
}

fn assert_the_trait_default_would_have_seamed(
    forced: &FusionResult,
    single: &FusionResult,
    own_answer: &FusionResult,
) {
    assert_eq!(
        own_answer.composite, single.composite,
        "weighted-average seam: its own tile_support answer must still match the single-tile reference"
    );

    let differs = forced.composite != single.composite || forced.zmap != single.zmap;
    assert!(
        differs,
        "weighted-average seam: forcing the scheduler to the trait default's answer (levels = 0, no halo) must \
         produce a composite or Z-Map that differs from the single-tile reference -- if it does \
         not, this is not evidence that the override is needed"
    );
}

fn assert_depth_map_zmap_is_coherent(default_run: &FusionResult, zero_radius_run: &FusionResult) {
    let default_fraction =
        all_eight_identical_fraction(&default_run.zmap, default_run.width, default_run.height);
    let zero_fraction = all_eight_identical_fraction(
        &zero_radius_run.zmap,
        zero_radius_run.width,
        zero_radius_run.height,
    );
    println!(
        "depth-map coherence: all-8-identical default(4,8)={default_fraction:.4} \
         (0,0)={zero_fraction:.4}"
    );
    assert!(
        default_fraction > zero_fraction,
        "depth-map coherence: the default (score-radius 4, smoothing-radius 8) must be strictly more spatially \
         coherent than (0, 0) over the same input: default={default_fraction:.4}, \
         zero={zero_fraction:.4}"
    );
}

fn assert_sharpness_is_recorded_for_each(wa: &FusionResult, dm: &FusionResult) {
    let (frame03, w, h, spp) = open_frame(common::mantis_512_dir().join("frames").join("03.tif"));
    let golden_dir = common::fixtures_dir().join("mantis-512").join("golden");
    let (laplacian_golden, ..) = open_frame(golden_dir.join("laplacian.tif"));

    let lapvar_wa = metrics::laplacian_variance(&wa.composite, wa.width, wa.height, wa.spp);
    let lapvar_dm = metrics::laplacian_variance(&dm.composite, dm.width, dm.height, dm.spp);
    let lapvar_laplacian = metrics::laplacian_variance(&laplacian_golden, w, h, spp);
    let lapvar_03 = metrics::laplacian_variance(&frame03, w, h, spp);

    println!(
        "sharpness: weighted-average={lapvar_wa:.1} depth-map={lapvar_dm:.1} \
         laplacian={lapvar_laplacian:.1} 03.tif={lapvar_03:.1}"
    );

    // Assert only the alignment-independent ordering. Both absolutes, and
    // laplacian's, are recorded above and nowhere asserted against a floor.
    assert!(
        lapvar_dm > lapvar_wa,
        "sharpness: depth-map's composite must be strictly sharper than weighted-average's: \
         depth-map={lapvar_dm:.1}, weighted-average={lapvar_wa:.1}"
    );
}

/// The six weighted-average and depth-map runs and the source frames, each
/// computed once: both outputs exist, each Z-Map follows its algorithm's
/// rule, tiling matches the single-tile run, the halo-free run seams, depth-map
/// is more coherent at its default radii, and depth-map is sharper than
/// weighted-average.
#[test]
fn weighted_average_and_depth_map_outputs_follow_their_rules() {
    let source = all_frames();
    let wa_tiled = weighted_average_tiled();
    let wa_single = weighted_average_single_tile();
    let wa_forced = weighted_average_forced_to_the_default_levels();
    let wa_exponent_8 = weighted_average_single_tile_at_exponent_8();
    let dm_tiled = depth_map_tiled();
    let dm_single = depth_map_single_tile();
    let dm_zero_radius = depth_map_zero_radius();

    assert_both_outputs_are_produced(&wa_tiled, &dm_tiled);
    let (radius, exponent) = resolved_weight_config(&source);
    let scores = reference_scores(&source, radius);
    assert_weighted_average_zmap_follows_its_rule(source.3, &scores, exponent, radius, &wa_tiled);
    assert_weighted_average_zmap_follows_its_rule(source.3, &scores, 8.0, radius, &wa_exponent_8);
    assert_f32_weight_stays_within_its_bound(
        &source,
        &scores,
        radius,
        [(exponent, &wa_single), (8.0, &wa_exponent_8)],
    );
    assert_depth_map_composite_is_its_zmap(&source, &dm_tiled);
    assert_tiled_matches_single_tile_for_each(&wa_tiled, &wa_single, &dm_tiled, &dm_single);
    assert_the_trait_default_would_have_seamed(&wa_forced, &wa_single, &wa_tiled);
    assert_depth_map_zmap_is_coherent(&dm_single, &dm_zero_radius);
    assert_sharpness_is_recorded_for_each(&wa_tiled, &dm_tiled);
}

/// Frame 3 of `fixtures/mantis-512` translated by `(-12.5, 0)` through a
/// [`WarpingReader`], no crop: the frame's left columns have no source.
const SHIFTED_FRAME: usize = 3;

fn shifted_transforms(frame_count: usize) -> Vec<Transform> {
    let mut transforms = vec![Transform::identity(); frame_count];
    transforms[SHIFTED_FRAME] = Transform::translation(-12.5, 0.0);
    transforms
}

fn run_shifted(algo_id: &str, label: &str, tile_size: u32) -> FusionResult {
    let stack = TiffStack::open(common::mantis_512_dir()).expect("mantis-512 must open");
    let (width, height) = stack.dimensions();
    let spp = stack.header(0).samples_per_pixel;
    let reader = WarpingReader::new(
        &stack,
        (width, height),
        spp,
        shifted_transforms(stack.len()),
    );
    run_fusion_over(
        stack_context(&stack),
        &reader,
        algo_id,
        label,
        tile_size,
        &no_explicit(),
        None,
    )
}

/// Every frame as the warping reader serves it, with its coverage mask
/// (`None`: covered everywhere).
fn warped_frames() -> (Vec<Vec<u16>>, Vec<Option<Vec<bool>>>) {
    let stack = TiffStack::open(common::mantis_512_dir()).expect("mantis-512 must open");
    let (width, height) = stack.dimensions();
    let spp = stack.header(0).samples_per_pixel;
    let reader = WarpingReader::new(
        &stack,
        (width, height),
        spp,
        shifted_transforms(stack.len()),
    );
    let rect = Rect::new(0, 0, width, height);
    let mut frames = Vec::new();
    let mut coverage = Vec::new();
    for f in 0..stack.len() {
        let mut samples = vec![0u16; (width * height * spp) as usize];
        coverage.push(
            reader
                .read(
                    ReadReq::plain(f, rect).covered(),
                    ReadBuf::U16(&mut samples),
                )
                .expect("warped read"),
        );
        frames.push(samples);
    }
    (frames, coverage)
}

/// Mean over pixels with an uncovered source of how far the composite's
/// luma (channel mean) falls below the darkest covered source's.
fn border_pull(result: &FusionResult, frames: &[Vec<u16>], coverage: &[Option<Vec<bool>>]) -> f64 {
    let spp = result.spp as usize;
    let luma = |samples: &[u16], p: usize| {
        samples[p * spp..(p + 1) * spp]
            .iter()
            .map(|&s| f64::from(s))
            .sum::<f64>()
            / spp as f64
    };
    let (mut total, mut count) = (0.0, 0u64);
    for p in 0..(result.width * result.height) as usize {
        let covered = |f: usize| coverage[f].as_ref().is_none_or(|c| c[p]);
        if (0..frames.len()).all(covered) {
            continue;
        }
        let darkest = (0..frames.len())
            .filter(|&f| covered(f))
            .map(|f| luma(&frames[f], p))
            .fold(f64::INFINITY, f64::min);
        total += (darkest - luma(&result.composite, p)).max(0.0);
        count += 1;
    }
    assert!(count > 0, "the shifted frame must leave pixels uncovered");
    total / count as f64
}

/// Tiled runs through the warping reader equal the single-tile run, and in that
/// single-tile run the uncovered border never wins or darkens.
#[test]
fn masked_tiled_matches_single_tile() {
    let (frames, coverage) = warped_frames();
    for algo_id in ["laplacian", "weighted-average", "depth-map"] {
        let large = run_shifted(algo_id, &format!("{algo_id}-shifted-1024"), 1024);
        for (p, &f) in large.zmap.iter().enumerate() {
            assert!(
                f != NO_SOURCE && coverage[f as usize].as_ref().is_none_or(|c| c[p]),
                "uncovered border, {algo_id}: pixel {p} names frame {f}, which has no source there"
            );
        }
        let pull = border_pull(&large, &frames, &coverage);
        println!("masked_tiled_matches_single_tile: {algo_id} border_pull={pull:.1}");
        assert!(
            pull <= 200.0,
            "uncovered border, {algo_id}: border_pull {pull:.1} counts"
        );
        if algo_id == "depth-map" {
            let spp = large.spp as usize;
            for (p, &f) in large.zmap.iter().enumerate() {
                assert_eq!(
                    large.composite[p * spp..(p + 1) * spp],
                    frames[f as usize][p * spp..(p + 1) * spp],
                    "uncovered border, depth-map: pixel {p} must copy its winner"
                );
            }
        }
        for tile_size in [448, 480] {
            let small = run_shifted(
                algo_id,
                &format!("{algo_id}-shifted-{tile_size}"),
                tile_size,
            );
            assert_eq!(
                small.zmap, large.zmap,
                "{algo_id} at {tile_size}: Z-Maps differ"
            );
            assert_eq!(
                small.composite, large.composite,
                "{algo_id} at {tile_size}: composites differ"
            );
        }
    }
}

/// Every frame but the first through its own similarity transform (a scale
/// within 1 % and a rotation within 0.6 degrees about the frame centre), so
/// each warped tile has a cone strictly inside its read rect and frames
/// whose borders have no source.
fn similarity_transforms(frame_count: usize, side: u32) -> Vec<Transform> {
    let centre = f64::from(side) / 2.0;
    (0..frame_count)
        .map(|f| {
            if f == 0 {
                return Transform::identity();
            }
            let sign = if f % 2 == 0 { 1.0 } else { -1.0 };
            let (k, shift) = (f as f64, 0.37 * f as f64);
            Transform::translation(sign * shift, -0.5 * shift).compose(&similarity_about(
                1.0 + sign * 0.0011 * k,
                -sign * 0.0017 * k,
                centre,
                centre,
            ))
        })
        .collect()
}

/// The tiled run over frames warped by a similarity transform each equals
/// the single-tile run, whose cone is the whole read rect, for the three
/// methods: the cone trim leaves no sample of the composite or the Z-Map
/// different.
#[test]
fn aligned_cone_warp_matches_full_read_warp() {
    let stack = TiffStack::open(common::mantis_512_dir()).expect("mantis-512 must open");
    let (width, height) = stack.dimensions();
    let spp = stack.header(0).samples_per_pixel;
    let reader = WarpingReader::new(
        &stack,
        (width, height),
        spp,
        similarity_transforms(stack.len(), width),
    );
    for algo_id in ["laplacian", "weighted-average", "depth-map"] {
        let run = |tile_size: u32| {
            run_fusion_over(
                stack_context(&stack),
                &reader,
                algo_id,
                &format!("{algo_id}-similarity-{tile_size}"),
                tile_size,
                &no_explicit(),
                None,
            )
        };
        let single = run(1024);
        for tile_size in [448, 480] {
            let tiled = run(tile_size);
            assert_eq!(
                tiled.zmap, single.zmap,
                "{algo_id} at {tile_size}: Z-Maps differ"
            );
            assert_eq!(
                tiled.composite, single.composite,
                "{algo_id} at {tile_size}: composites differ"
            );
        }
    }
}

const WINDOW: Rect = Rect::new(1, 3, 509, 437);

/// The mantis-512 frames cut to [`WINDOW`].
fn mantis_window() -> MemStack<u16> {
    mantis_cut(WINDOW)
}

/// The mantis-512 frames cut to `window`.
fn mantis_cut(window: Rect) -> MemStack<u16> {
    let stack = TiffStack::open(common::mantis_512_dir()).expect("mantis-512 must open");
    let spp = stack.header(0).samples_per_pixel;
    MemStack::new(
        window.width,
        window.height,
        spp,
        (0..stack.len())
            .map(|f| stack.read_tile(f, window).expect("window read").samples)
            .collect(),
    )
}

/// Sets a 16x16 block of one channel of frame 2 to full scale, ending at the
/// bottom-right pixel of tile 0's read rect for `support` at `tile_size`: an
/// interior read-rect edge, where the neighbouring tiles' interiors begin.
fn put_impulse_at_the_first_read_corner(
    frames: &mut MemStack<u16>,
    support: TileSupport,
    tile_size: u32,
) {
    let spp = frames.spp;
    let plan = TilePlan::new(WINDOW.width, WINDOW.height, tile_size, support)
        .expect("the window must plan");
    let read = plan.tiles()[0].read();
    let (right, bottom) = (read.x + read.width, read.y + read.height);
    assert!(
        right < WINDOW.width && bottom < WINDOW.height,
        "the edge must be interior"
    );
    for y in bottom - 16..bottom {
        for x in right - 16..right {
            frames.frames[2][((y * WINDOW.width + x) * spp + 1) as usize] = u16::MAX;
        }
    }
}

#[test]
fn odd_window_with_a_boundary_impulse_is_tile_invariant() {
    for (source, make_frames) in [
        ("mantis", mantis_window as fn() -> MemStack<u16>),
        ("synthetic", || {
            synthetic_frames(WINDOW.width, WINDOW.height, 4)
        }),
    ] {
        for algo_id in ["laplacian", "weighted-average", "depth-map"] {
            let mut frames = make_frames();
            let algo = registry::find_stack(algo_id).expect("method is registered");
            let resolved = params::resolve(algo.params(), &no_explicit(), &context(&frames))
                .expect("resolve must succeed");
            let support = algo.tile_support(&params::resolved_values(&resolved));
            if source == "mantis" {
                put_impulse_at_the_first_read_corner(&mut frames, support, 448);
            }
            let run = |tile_size: u32| {
                run_fusion_over(
                    context(&frames),
                    &frames,
                    algo_id,
                    &format!("{algo_id}-odd-window-{source}-{tile_size}"),
                    tile_size,
                    &no_explicit(),
                    None,
                )
            };
            let tiled = run(448);
            let single = run(1024);
            assert_eq!(tiled.zmap, single.zmap, "{source} {algo_id}: Z-Maps differ");
            assert_eq!(
                tiled.composite, single.composite,
                "{source} {algo_id}: composites differ"
            );
        }
    }
}

/// Deterministic noise in `-32768..32768`, independent per position, frame and
/// channel.
fn hash_noise(x: u32, y: u32, f: u32, c: u32) -> i64 {
    let mut h = x
        .wrapping_mul(0x9E37_79B1)
        .wrapping_add(y.wrapping_mul(0x85EB_CA77))
        .wrapping_add(f.wrapping_mul(0xC2B2_AE3D))
        .wrapping_add(c.wrapping_mul(0x27D4_EB2F));
    h ^= h >> 15;
    h = h.wrapping_mul(0x2C1B_3C6D);
    h ^= h >> 12;
    h = h.wrapping_mul(0x297A_2D39);
    h ^= h >> 15;
    (h & 0xFFFF) as i64 - 32768
}

/// Deterministic textured frames: every frame carries noise of a similar
/// amplitude, a little stronger in staggered blocks, so scores are near-tied
/// almost everywhere and selections change hands across every tile edge.
fn synthetic_frames(width: u32, height: u32, frame_count: usize) -> MemStack<u16> {
    let spp = 3u32;
    let frames = (0..frame_count as u32)
        .map(|f| {
            let mut samples = Vec::with_capacity((width * height * spp) as usize);
            for y in 0..height {
                for x in 0..width {
                    let sharp = (x / 97 + y / 89 + f) % frame_count as u32 == 0;
                    let amplitude = if sharp { 4000 } else { 3200 };
                    for c in 0..spp {
                        let base = 20000 + (x + 2 * y) as i64 + 3000 * c as i64;
                        let value = base + hash_noise(x, y, f, c) * amplitude / 32768;
                        samples.push(value.clamp(0, 65535) as u16);
                    }
                }
            }
            samples
        })
        .collect();
    MemStack::new(width, height, spp, frames)
}

/// A bright disc (60000) of radius 100 on dark textured ground (4000), its
/// left edge at `edge_x`. Frame 0 holds the disc's edge sharp and the ground's
/// texture faint; every later frame blurs the disc's edge by a growing width and
/// keeps the ground sharp, so the selection changes hands across a 56000-count
/// step.
fn strong_edge_frames(width: u32, height: u32, frame_count: usize, edge_x: u32) -> MemStack<u16> {
    let spp = 3u32;
    let radius = 100.0f64;
    let (cx, cy) = (f64::from(edge_x) + radius, f64::from(height) / 2.0);
    let hash = |x: u32, y: u32, c: u32| {
        let mut h = x
            .wrapping_mul(0x9E37_79B1)
            .wrapping_add(y.wrapping_mul(0x85EB_CA77))
            .wrapping_add(c.wrapping_mul(0x27D4_EB2F));
        h ^= h >> 15;
        h = h.wrapping_mul(0x2C1B_3C6D);
        h ^= h >> 12;
        (h & 0xFFFF) as f64 / 65535.0 - 0.5
    };
    let frames = (0..frame_count as u32)
        .map(|f| {
            let edge_width = if f == 0 { 1.0 } else { 8.0 * f64::from(f) };
            let texture = if f == 0 { 400.0 } else { 3000.0 };
            let mut samples = Vec::with_capacity((width * height * spp) as usize);
            for y in 0..height {
                for x in 0..width {
                    let distance = (f64::from(x) - cx).hypot(f64::from(y) - cy) - radius;
                    let inside = (0.5 - distance / (2.0 * edge_width)).clamp(0.0, 1.0);
                    let disc_texture = if f == 0 { 3000.0 } else { 400.0 };
                    for c in 0..spp {
                        let noise = hash(x, y, c);
                        let ground = 4000.0 + texture * noise;
                        let disc = 60000.0 + disc_texture * noise;
                        samples.push((ground + (disc - ground) * inside).round() as u16);
                    }
                }
            }
            samples
        })
        .collect();
    MemStack::new(width, height, spp, frames)
}

/// With the disc's edge 120 px past the interior of the first 448 px tile
/// planned at the pyramid-only margin (96 px), tiles at the planner's margin
/// fuse to the bytes of one tile covering the frame, with range projection off
/// and on; tiles at the pyramid-only margin do not.
#[test]
fn strong_edge_tiles_equal_one_tile() {
    let (width, height) = (640u32, 576u32);
    let ctx = StackContext::new(4, width, height, 3);
    let algo = registry::find_stack("laplacian").expect("laplacian is registered");
    let one_tile = width.max(height) + 320;

    for projection in [false, true] {
        let mut explicit = ParamValues::new();
        if projection {
            explicit.insert("range-projection".to_string(), ParamValue::Bool(true));
        }
        let resolved = params::resolve(algo.params(), &explicit, &ctx).expect("resolve");
        let values = params::resolved_values(&resolved);
        assert_eq!(values["levels"], ParamValue::Int(5), "levels");
        let support = algo.tile_support(&values);
        assert_eq!(support.margin(), 160, "projection {projection}: margin");

        let plan = TilePlan::new(width, height, 448, TileSupport::from(5)).expect("448 plans");
        let first = plan.tiles()[0].interior();
        let frames = strong_edge_frames(width, height, 4, first.x + first.width + 120);
        let run = |tile_size: u32, levels_override: Option<u32>| {
            run_fusion_over(
                context(&frames),
                &frames,
                "laplacian",
                &format!("strong-edge-{projection}-{tile_size}-{levels_override:?}"),
                tile_size,
                &explicit,
                levels_override,
            )
        };
        let single = run(one_tile, None);
        for tile_size in [448, support.default_tile_size()] {
            let tiled = run(tile_size, None);
            assert_eq!(
                tiled.zmap, single.zmap,
                "projection {projection}, tile {tile_size}: Z-Maps differ"
            );
            assert_eq!(
                tiled.composite, single.composite,
                "projection {projection}, tile {tile_size}: composites differ"
            );
        }

        let cut_back = run(448, Some(5));
        assert!(
            cut_back.composite != single.composite,
            "projection {projection}: the fixture must reach past the 96 px pyramid margin"
        );
    }
}

/// The size a run derives over a 1500x1600 frame, with two threads and a
/// generous budget so it exceeds the default on a many-core host too, fuses
/// to the bytes of the 704 px run for every method. Laplacian's shipped default
/// geometry (5 levels: tile 704, margin 160) leaves a ragged last tile of its
/// own across the width and absorbs the height's remainder into the previous
/// tile; it also fuses to the bytes of a single 2048 px tile.
#[test]
fn derived_tile_size_is_byte_identical_to_704() {
    let frames = synthetic_frames(1500, 1600, 4);
    let frame = (1500, 1600);

    for algo_id in ["laplacian", "weighted-average", "depth-map"] {
        let algo = registry::find_stack(algo_id).expect("method is registered");
        let resolved = params::resolve(algo.params(), &no_explicit(), &context(&frames))
            .expect("resolve must succeed");
        let support = algo.tile_support(&params::resolved_values(&resolved));
        let mut options = TileSchedulerOptions::explicit_budget(".scratch", 20 << 30);
        options.apply_support(support);
        let default = support.default_tile_size();
        let derived = options.derived_tile_size(
            frame,
            2,
            u32::MAX,
            |size| {
                let mut at = options.clone();
                at.tile_size = size;
                at.tile_bytes(&frames, frame, 3)
            },
            |_| true,
        );
        let plan = TilePlan::new(1500, 1600, derived, support).expect("derived size plans");
        assert!(derived > default, "{algo_id}: derived {derived} px");
        assert!(plan.len() >= 4, "{algo_id}: the frame plans several tiles");

        let run = |tile_size: u32| {
            run_fusion_over(
                context(&frames),
                &frames,
                algo_id,
                &format!("{algo_id}-{tile_size}"),
                tile_size,
                &no_explicit(),
                None,
            )
        };
        let (base, larger) = (run(default), run(derived));
        assert_eq!(base.zmap, larger.zmap, "{algo_id}: Z-Maps differ");
        assert_eq!(
            base.composite, larger.composite,
            "{algo_id}: composites differ"
        );

        if algo_id == "laplacian" {
            assert_eq!(support.margin(), 160, "laplacian default geometry: margin");
            assert_eq!(default, 704, "laplacian default geometry: tile size");
            let plan = TilePlan::new(1500, 1600, default, support).expect("default tile plans");
            assert!(
                plan.len() > 9,
                "laplacian default geometry: the frame must plan several tiles"
            );
            let single = run(2048);
            assert_eq!(
                base.zmap, single.zmap,
                "laplacian default geometry against one tile: Z-Maps differ"
            );
            assert_eq!(
                base.composite, single.composite,
                "laplacian default geometry against one tile: composites differ"
            );
        }
    }
}

/// An on-demand context over a warping reader fuses a non-square rect at an
/// odd origin, which reaches the uncovered band, to the same bytes as a
/// resident context over the same tiles and masks.
#[test]
fn streamed_context_matches_the_resident_context() {
    let stack = TiffStack::open(common::mantis_512_dir()).expect("mantis-512 must open");
    let (width, height) = stack.dimensions();
    let spp = stack.header(0).samples_per_pixel;
    let frame_count = stack.len();
    let reader = WarpingReader::new(
        &stack,
        (width, height),
        spp,
        shifted_transforms(frame_count),
    );
    let rect = Rect::new(1, 3, 301, 187);
    let len = (rect.width * rect.height * spp) as usize;

    let mut tiles = Vec::new();
    let mut coverage = Vec::new();
    for f in 0..frame_count {
        let mut samples = vec![0u16; len];
        coverage.push(
            reader
                .read(
                    ReadReq::plain(f, rect).covered(),
                    ReadBuf::U16(&mut samples),
                )
                .expect("warped read"),
        );
        tiles.push(Tile {
            rect,
            samples_per_pixel: spp,
            samples,
        });
    }
    assert!(
        coverage[SHIFTED_FRAME]
            .as_ref()
            .is_some_and(|mask| mask.contains(&false)),
        "the rect must reach the uncovered band"
    );

    let stack_ctx = stack_context(&stack);
    for algo_id in ["laplacian", "weighted-average", "depth-map"] {
        let algo = registry::find_stack(algo_id).expect("method must resolve");
        let mut explicit = ParamValues::new();
        if algo_id == "laplacian" {
            explicit.insert("levels".to_string(), ParamValue::Int(3));
        }
        let resolved = params::resolve(algo.params(), &explicit, &stack_ctx).expect("resolve");
        let values = params::resolved_values(&resolved);

        let resident = TileCtx::new(rect, &tiles).with_coverage(&coverage);
        let streamed = TileCtx::on_demand(rect, frame_count, spp, &reader);
        let expected = algo.fuse(&resident, &values).expect("resident fuse");
        let actual = algo.fuse(&streamed, &values).expect("streamed fuse");

        assert_eq!(streamed.frames_read(), frame_count, "{algo_id}");
        assert!(
            actual.zmap == expected.zmap,
            "{algo_id}: Z-Maps differ between streamed and resident contexts"
        );
        assert!(
            actual.tile == expected.tile,
            "{algo_id}: composites differ between streamed and resident contexts"
        );
    }
}

fn depth_map_values(score_radius: i64, smoothing_radius: i64) -> ParamValues {
    let mut values = ParamValues::new();
    values.insert("score-radius".to_string(), ParamValue::Int(score_radius));
    values.insert(
        "smoothing-radius".to_string(),
        ParamValue::Int(smoothing_radius),
    );
    values
}

fn read_back(path: &std::path::Path, width: u32, height: u32) -> Vec<u16> {
    TiffStack::open_files(&[path.to_path_buf()])
        .expect("output must reopen")
        .read_tile(0, Rect::new(0, 0, width, height))
        .expect("output read")
        .samples
}

#[test]
fn live_depth_map_matches_batch_for_every_prefix() {
    let stack = TiffStack::open(common::mantis_512_dir()).expect("mantis-512 must open");
    let (width, height) = stack.dimensions();
    let spp = stack.header(0).samples_per_pixel;
    let full = Rect::new(0, 0, width, height);
    let frames: Vec<Vec<u16>> = (0..stack.len())
        .map(|f| stack.read_tile(f, full).expect("frame read").samples)
        .collect();
    let out_dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("live_depth_map_prefix");
    std::fs::create_dir_all(&out_dir).expect("output dir");

    // Every prefix at the tiled default radii; the whole stack for the others.
    for (tile_size, score_radius, smoothing_radius) in [(704, 4, 8), (128, 4, 8), (128, 2, 3)] {
        let every_prefix = (tile_size, score_radius, smoothing_radius) == (128, 4, 8);
        let values = depth_map_values(score_radius, smoothing_radius);
        let mut live = LiveDepthMap::new(width, height, spp, &values, tile_size)
            .expect("live stack must plan");
        for n in 1..=frames.len() {
            live.fold(&stack, n - 1).expect("fold");
            assert_eq!(live.frame_count(), n);
            if !every_prefix && n < frames.len() {
                continue;
            }
            let composite = out_dir.join("live.tif");
            let zmap = out_dir.join("live-zmap.tif");
            live.write(&composite, Some(&zmap)).expect("write");

            let label = format!("live-ref-{tile_size}-{score_radius}-{smoothing_radius}-{n}");
            let batch = run_fusion_over(
                StackContext::new(n, width, height, spp),
                &MemStack::new(width, height, spp, frames[..n].to_vec()),
                "depth-map",
                &label,
                tile_size,
                &values,
                None,
            );
            let case =
                format!("tile {tile_size}, radii {score_radius}/{smoothing_radius}, {n} frames");
            assert!(
                read_back(&zmap, width, height) == batch.zmap,
                "{case}: Z-Maps differ"
            );
            assert!(
                read_back(&composite, width, height) == batch.composite,
                "{case}: composites differ"
            );
        }
    }
}

/// Frames served as `f32` only; the `u16` read fails, so a fusion that
/// still reads `u16` cannot pass.
struct WideFrames<'a> {
    inner: &'a dyn TileReader,
}

impl TileReader for WideFrames<'_> {
    fn sample_format(&self) -> focusforge_core::tile::SampleFormat {
        focusforge_core::tile::SampleFormat::F32
    }

    fn read_plain(&self, _: usize, _: Rect, _: &mut [u16]) -> Result<(), AlgorithmError> {
        Err(AlgorithmError::Failed {
            algorithm: "wide-frames".to_string(),
            detail: "serves f32 only".to_string(),
        })
    }

    fn read_plain_f32(
        &self,
        frame: usize,
        rect: Rect,
        out: &mut [f32],
    ) -> Result<(), AlgorithmError> {
        let mut narrow = vec![0u16; out.len()];
        self.inner
            .read(ReadReq::plain(frame, rect), ReadBuf::U16(&mut narrow))?;
        for (wide, narrow) in out.iter_mut().zip(narrow) {
            *wide = f32::from(narrow);
        }
        Ok(())
    }
}

/// Flat `f32` frames, one value per frame.
struct FlatWide(Vec<f32>);

impl TileReader for FlatWide {
    fn sample_format(&self) -> focusforge_core::tile::SampleFormat {
        focusforge_core::tile::SampleFormat::F32
    }

    fn read_plain(&self, _: usize, _: Rect, _: &mut [u16]) -> Result<(), AlgorithmError> {
        Err(AlgorithmError::Failed {
            algorithm: "flat-wide".to_string(),
            detail: "serves f32 only".to_string(),
        })
    }

    fn read_plain_f32(&self, frame: usize, _: Rect, out: &mut [f32]) -> Result<(), AlgorithmError> {
        out.fill(self.0[frame]);
        Ok(())
    }
}

#[test]
fn live_depth_map_cell_scores_ignore_tile_size() {
    let stack = TiffStack::open(common::mantis_512_dir()).expect("mantis-512 must open");
    let (width, height) = stack.dimensions();
    let spp = stack.header(0).samples_per_pixel;

    let mut reference: Option<Vec<f32>> = None;
    for tile_size in [128, 704] {
        for smoothing_radius in [8, 3] {
            let values = depth_map_values(4, smoothing_radius);
            let mut live = LiveDepthMap::new(width, height, spp, &values, tile_size)
                .expect("live stack must plan");
            let report = live.fold(&stack, 0).expect("fold");
            assert_eq!(live.cells().len(), 64);
            assert_eq!(report.cell_scores.len(), 64);
            match &reference {
                None => reference = Some(report.cell_scores),
                Some(expected) => {
                    for (cell, (a, b)) in expected.iter().zip(&report.cell_scores).enumerate() {
                        let tolerance = 1e-6 * a.abs().max(b.abs());
                        assert!(
                            (a - b).abs() <= tolerance,
                            "cell {cell} at tile {tile_size}, smoothing {smoothing_radius}: {a} vs {b}"
                        );
                    }
                }
            }
        }
    }
}

/// Each method fuses a 512x160 band of mantis-512 at its smallest tile, so the
/// run crosses tile edges and reads tiles at an offset.
#[test]
fn f32_fusion_matches_the_u16_run_on_widened_frames() {
    let frames = mantis_cut(Rect {
        x: 0,
        y: 176,
        width: 512,
        height: 160,
    });
    let wide = WideFrames { inner: &frames };
    for algo_id in ["laplacian", "depth-map", "weighted-average"] {
        let algo = registry::find_stack(algo_id).expect("method is registered");
        let resolved = params::resolve(algo.params(), &no_explicit(), &context(&frames))
            .expect("resolve must succeed");
        let support = algo.tile_support(&params::resolved_values(&resolved));
        let tile_size = support.min_tile_size();
        let plan = TilePlan::new(512, 160, tile_size, support).expect("the cut must plan");
        assert!(plan.len() > 1, "{algo_id}: the cut must plan several tiles");
        let run = |reader: &dyn TileReader, label: &str| {
            run_fusion_over(
                context(&frames),
                reader,
                algo_id,
                &format!("{algo_id}-{label}-{tile_size}"),
                tile_size,
                &no_explicit(),
                None,
            )
        };
        let narrow = run(&frames, "u16");
        let widened = run(&wide, "f32");
        assert_eq!(widened.zmap, narrow.zmap, "{algo_id}: Z-Maps differ");
        assert_eq!(
            widened.composite, narrow.composite,
            "{algo_id}: composites differ"
        );
    }
}

#[test]
fn f32_fusion_clips_once_at_the_output() {
    let mut explicit = ParamValues::new();
    explicit.insert("levels".to_string(), ParamValue::Int(2));
    let flat = FlatWide(vec![70_000.0, 50_000.0]);
    let context = StackContext::new(2, 128, 128, 3);
    // Averaging methods mean the unclipped values (60000, not the 57768 of
    // a mean of clipped reads); selection copies frame 0 and clips it.
    for (algo_id, expected) in [
        ("weighted-average", 60_000),
        ("laplacian", 60_000),
        ("depth-map", 65_535),
    ] {
        let result = run_fusion_over(
            context,
            &flat,
            algo_id,
            &format!("{algo_id}-f32-flat"),
            112,
            &explicit,
            None,
        );
        assert!(
            result.composite.iter().all(|v| v.abs_diff(expected) <= 1),
            "{algo_id}: expected {expected}, got {:?}",
            &result.composite[..3]
        );
    }
}

/// A `side`-square view of [`blurred_scene`] moved by `offset`, sharp in the
/// vertical band `focus` thirds from the left.
fn drifted_frame(side: u32, spp: u32, offset: (f64, f64), focus: f64) -> Vec<u16> {
    let mut samples = Vec::with_capacity((side * side * spp) as usize);
    for y in 0..side {
        for x in 0..side {
            let sigma = (f64::from(x) / f64::from(side) * 3.0 - focus).abs();
            let value = blurred_scene(f64::from(x) - offset.0, f64::from(y) - offset.1, sigma);
            for channel in 0..spp {
                let gain = 1.0 - 0.1 * f64::from(channel);
                samples.push(((0.5 + 0.45 * value) * gain * 60_000.0) as u16);
            }
        }
    }
    samples
}

/// `samples` written as a one-frame TIFF.
fn frame_file(dir: &Path, name: &str, size: (u32, u32, u32), samples: &[u16]) -> PathBuf {
    let path = dir.join(name);
    let (width, height, samples_per_pixel) = size;
    let spec = TiffSpec {
        width,
        height,
        samples_per_pixel,
        description: None,
    };
    let mut writer = TiffWriter::create(&path, spec).expect("frame create");
    let whole = Rect::new(0, 0, width, height);
    writer.write_tile(whole, samples).expect("frame write");
    writer.finish().expect("frame finish");
    path
}

fn open_one(path: &PathBuf) -> Box<dyn FrameReader> {
    Box::new(TiffStack::open_files(std::slice::from_ref(path)).expect("frame opens"))
}

/// The composite and Z-Map `live` writes.
fn written(live: &LiveDepthMap, dir: &Path) -> (Vec<u16>, Vec<u16>) {
    let (composite, zmap) = (dir.join("written.tif"), dir.join("written-zmap.tif"));
    live.write(&composite, Some(&zmap)).expect("write");
    let (width, height) = live.dimensions();
    (
        read_back(&composite, width, height),
        read_back(&zmap, width, height),
    )
}

/// The default aligner's parameters, anchored at the first frame.
fn anchored_at_first(ctx: &StackContext) -> ParamValues {
    let aligner = registry::default_align().expect("an aligner is registered");
    let explicit = [("reference-policy", "anchor"), ("reference-frame", "first")]
        .map(|(id, value)| (id.to_string(), ParamValue::Enum(value.to_string())))
        .into_iter()
        .collect();
    params::resolved_values(&params::resolve(aligner.params(), &explicit, ctx).expect("resolve"))
}

#[test]
fn live_aligned_fold_equals_a_warped_fold_of_anchor_registrations() {
    let (side, spp, tile_size) = (256, 3, 96);
    let drift = [(0.0, 0.0), (3.4, -2.2), (-5.7, 4.1), (7.3, 6.6)];
    let dir = common::target_tmp();
    let paths: Vec<PathBuf> = drift
        .iter()
        .enumerate()
        .map(|(k, &offset)| {
            let samples = drifted_frame(side, spp, offset, k as f64);
            frame_file(dir.path(), &format!("{k}.tif"), (side, side, spp), &samples)
        })
        .collect();
    let values = depth_map_values(4, 8);
    let new_live =
        || LiveDepthMap::new(side, side, spp, &values, tile_size).expect("live stack must plan");
    let aligner = registry::default_align().expect("an aligner is registered");

    let mut aligned = LiveFold::new(new_live(), true);
    let mut unaligned = LiveFold::new(new_live(), false);
    let mut plain = new_live();
    for n in 1..=paths.len() {
        aligned.fold(open_one(&paths[n - 1])).expect("aligned fold");
        let off = unaligned.fold(open_one(&paths[n - 1])).expect("fold");
        let stack = TiffStack::open_files(&paths[..n]).expect("prefix opens");
        let direct = plain.fold(&stack, n - 1).expect("direct fold");
        assert_eq!(
            (off.tiles_updated, off.cell_scores),
            (direct.tiles_updated, direct.cell_scores),
            "{n} frames, alignment off: reports differ"
        );
        assert!(
            written(unaligned.live(), dir.path()) == written(&plain, dir.path()),
            "{n} frames: alignment off differs from LiveDepthMap::fold"
        );

        let ctx = StackContext::new(n, side, side, spp);
        let alignment = align_stack(
            aligner,
            ctx,
            &stack,
            &anchored_at_first(&ctx),
            FailurePolicy::IdentityFallback,
        )
        .expect("align");
        assert_eq!(alignment.failure_count(), 0, "{n} frames");
        let transforms: Vec<Transform> = alignment.frames.iter().map(|f| f.transform).collect();
        assert_eq!(transforms[0], Transform::identity());
        for (transform, offset) in transforms.iter().zip(drift) {
            let (x, y) = transform.map_point(128.0, 128.0).expect("in domain");
            let error = (x - 128.0 - offset.0).hypot(y - 128.0 - offset.1);
            assert!(error < 0.5, "offset {offset:?} missed by {error} px");
        }
        let warped = WarpingReader::new(&stack, (side, side), spp, transforms);
        let mut reference = new_live();
        for frame in 0..n {
            reference.fold(&warped, frame).expect("warped fold");
        }
        let got = written(aligned.live(), dir.path());
        assert!(
            got == written(&reference, dir.path()),
            "{n} frames: differs from the warped fold of the registrations"
        );
        // The batch fusion honours the warp's coverage mask, so the live one
        // must too.
        let batch = run_fusion_over(
            ctx,
            &warped,
            "depth-map",
            &format!("live-aligned-{n}"),
            tile_size,
            &values,
            None,
        );
        assert!(got.1 == batch.zmap, "{n} frames: Z-Map differs from batch");
        assert!(
            got.0 == batch.composite,
            "{n} frames: composite differs from batch"
        );
    }
    assert!(
        written(aligned.live(), dir.path()).0 != written(unaligned.live(), dir.path()).0,
        "the translated frames fold the same aligned and not"
    );
}

/// `drift.len()` frames of `side` x `side` with `spp` samples, each moved by
/// its offset and sharp in a band that moves from frame to frame.
fn drifted_files(dir: &Path, side: u32, spp: u32, drift: &[(f64, f64)]) -> Vec<PathBuf> {
    drift
        .iter()
        .enumerate()
        .map(|(k, &offset)| {
            let samples = drifted_frame(side, spp, offset, k as f64);
            frame_file(dir, &format!("{k}.tif"), (side, side, spp), &samples)
        })
        .collect()
}

/// An align backend that counts the levels offered to it and either declines
/// them or, once `lose` is set, reports a lost device.
struct CountingBackend {
    offered: AtomicUsize,
    lose: AtomicBool,
}

impl CountingBackend {
    fn leak() -> &'static Self {
        Box::leak(Box::new(CountingBackend {
            offered: AtomicUsize::new(0),
            lose: AtomicBool::new(false),
        }))
    }

    fn offered(&self) -> usize {
        self.offered.load(Ordering::SeqCst)
    }
}

impl AlignBackend for CountingBackend {
    fn min_ecc_region_px(&self) -> u64 {
        1
    }

    fn open_ecc(
        &self,
        _request: &EccSessionRequest<'_>,
    ) -> Result<Option<Box<dyn EccMomentSession>>, AlgorithmError> {
        self.offered.fetch_add(1, Ordering::SeqCst);
        if self.lose.load(Ordering::SeqCst) {
            return Err(AlgorithmError::BackendLost {
                detail: "the device was lost".to_string(),
            });
        }
        Ok(None)
    }
}

#[test]
fn live_aligned_offers_solves_to_a_declining_backend_and_equals_the_cpu_fold() {
    let (side, spp, tile_size) = (256, 3, 96);
    let drift = [(0.0, 0.0), (3.4, -2.2), (-5.7, 4.1), (7.3, 6.6)];
    let dir = common::target_tmp();
    let paths = drifted_files(dir.path(), side, spp, &drift);
    let values = depth_map_values(4, 8);
    let new_live =
        || LiveDepthMap::new(side, side, spp, &values, tile_size).expect("live stack must plan");
    let backend = CountingBackend::leak();

    let mut offered_fold = LiveFold::new(new_live(), true).with_align_backend(Some(backend));
    let mut cpu_fold = LiveFold::new(new_live(), true);
    for (k, path) in paths.iter().enumerate() {
        let before = backend.offered();
        offered_fold.fold(open_one(path)).expect("offered fold");
        cpu_fold.fold(open_one(path)).expect("cpu fold");
        if k == 0 {
            assert_eq!(backend.offered(), 0, "the first frame registers nothing");
        } else {
            assert!(backend.offered() > before, "frame {k} offered no solve");
        }
    }
    assert!(
        written(offered_fold.live(), dir.path()) == written(cpu_fold.live(), dir.path()),
        "a backend that declines every level changed the fold"
    );
}

#[test]
fn live_fold_reports_its_alignment_outcome() {
    let (side, tile_size) = (256, 96);
    let drift = [
        (0.0, 0.0),
        (2.6, -1.8),
        (-4.3, 3.2),
        (5.1, 4.4),
        (-2.2, -3.7),
    ];
    let dir = common::target_tmp();
    for spp in [1, 3] {
        let paths = drifted_files(dir.path(), side, spp, &drift);
        let values = depth_map_values(3, 6);
        let new_live = || {
            LiveDepthMap::new(side, side, spp, &values, tile_size).expect("live stack must plan")
        };
        let mut off = LiveFold::new(new_live(), false);
        let mut aligned = LiveFold::new(new_live(), true);
        for (k, path) in paths.iter().enumerate() {
            let report = off.fold(open_one(path)).expect("fold");
            assert_eq!(
                report.alignment,
                FoldAlignment::NotAligned,
                "spp {spp}, frame {k}"
            );
            assert_eq!(report.device_lost, None, "spp {spp}, frame {k}");
            let report = aligned.fold(open_one(path)).expect("aligned fold");
            match (k, report.alignment) {
                (0, FoldAlignment::Reference) => {}
                (1.., FoldAlignment::Solved(status)) => assert!(
                    !matches!(status, AlignStatus::Diverged(_)),
                    "spp {spp}, frame {k}: {status:?}"
                ),
                (_, other) => panic!("spp {spp}, frame {k}: {other:?}"),
            }
            assert_eq!(report.device_lost, None, "spp {spp}, frame {k}");
        }
    }
}

#[test]
fn live_aligned_falls_back_to_the_cpu_when_the_device_is_lost() {
    let (side, spp, tile_size) = (256, 1, 96);
    let drift = [
        (0.0, 0.0),
        (2.6, -1.8),
        (-4.3, 3.2),
        (5.1, 4.4),
        (-2.2, -3.7),
    ];
    let dir = common::target_tmp();
    let paths = drifted_files(dir.path(), side, spp, &drift);
    let values = depth_map_values(3, 6);
    let new_live =
        || LiveDepthMap::new(side, side, spp, &values, tile_size).expect("live stack must plan");
    let backend = CountingBackend::leak();

    let mut fold = LiveFold::new(new_live(), true).with_align_backend(Some(backend));
    let mut cpu_fold = LiveFold::new(new_live(), true);
    let mut offered_at_loss = 0;
    for (k, path) in paths.iter().enumerate() {
        if k == 2 {
            backend.lose.store(true, Ordering::SeqCst);
        }
        let report = fold
            .fold(open_one(path))
            .unwrap_or_else(|err| panic!("frame {k}: {err}"));
        assert_eq!(
            report.device_lost.as_deref(),
            (k == 2).then_some("the device was lost"),
            "frame {k}"
        );
        cpu_fold.fold(open_one(path)).expect("cpu fold");
        assert_eq!(fold.live().frame_count(), k + 1, "a frame was skipped");
        if k == 2 {
            offered_at_loss = backend.offered();
            assert!(offered_at_loss > 0, "the loss was never offered a solve");
        }
    }
    assert_eq!(
        backend.offered(),
        offered_at_loss,
        "a solve was offered after the loss"
    );
    assert!(
        written(fold.live(), dir.path()) == written(cpu_fold.live(), dir.path()),
        "the fold after a lost device differs from the CPU-only fold"
    );
}

/// Frames that open but cannot be read.
struct Unreadable(Box<dyn FrameReader>);

impl TileReader for Unreadable {
    fn read_plain(&self, _: usize, _: Rect, _: &mut [u16]) -> Result<(), AlgorithmError> {
        Err(AlgorithmError::Failed {
            algorithm: "unreadable".to_string(),
            detail: "no sample can be read".to_string(),
        })
    }
}

impl FrameReader for Unreadable {
    fn len(&self) -> usize {
        self.0.len()
    }

    fn dimensions(&self) -> (u32, u32) {
        self.0.dimensions()
    }

    fn frame(&self, index: usize) -> &FrameDesc {
        self.0.frame(index)
    }
}

#[test]
fn live_aligned_reports_a_diverged_registration() {
    let side = 256;
    let dir = common::target_tmp();
    let size = (side, side, 1);
    // A frame that is mostly noise: its solve settles on a wrong fit, which
    // the validation rejects.
    let mut rng = XorShift32(0xBEEF_0042);
    let noisy: Vec<u16> = drifted_frame(side, 1, (6.0, -4.0), 0.0)
        .iter()
        .map(|&s| (0.2 * f64::from(s) + 0.8 * f64::from(rng.next() % 60_000)) as u16)
        .collect();
    let paths = [
        frame_file(
            dir.path(),
            "0.tif",
            size,
            &drifted_frame(side, 1, (0.0, 0.0), 0.0),
        ),
        frame_file(dir.path(), "1.tif", size, &noisy),
        frame_file(
            dir.path(),
            "2.tif",
            size,
            &drifted_frame(side, 1, (3.4, -2.2), 2.0),
        ),
    ];
    let stack = TiffStack::open_files(&paths).expect("stack opens");
    let ctx = StackContext::new(3, side, side, 1);
    let aligner = registry::default_align().expect("an aligner is registered");
    let cfg = anchored_at_first(&ctx);
    let solve = |frame| {
        aligner
            .align_frame(&AlignContext::new(ctx, 0, &stack), frame, &cfg)
            .expect("a failed solve is an outcome")
    };
    let (failed, good) = (solve(1), solve(2));
    assert!(
        matches!(failed.status, AlignStatus::Diverged(_)),
        "{:?}",
        failed.status
    );
    assert_ne!(
        failed.transform,
        Transform::identity(),
        "the fallback would not show"
    );
    assert!(!matches!(good.status, AlignStatus::Diverged(_)));
    assert_ne!(good.transform, Transform::identity());

    let values = depth_map_values(4, 8);
    let new_live = || LiveDepthMap::new(side, side, 1, &values, 96).expect("live stack must plan");
    let mut fold = LiveFold::new(new_live(), true);
    let reports: Vec<_> = paths
        .iter()
        .map(|path| fold.fold(open_one(path)).expect("fold"))
        .collect();
    assert_eq!(reports[0].alignment, FoldAlignment::Reference);
    assert_eq!(reports[1].alignment, FoldAlignment::Solved(failed.status));
    assert_eq!(reports[1].transform, Transform::identity());
    assert!(matches!(
        reports[2].alignment,
        FoldAlignment::Solved(status) if !matches!(status, AlignStatus::Diverged(_))
    ));
    let transforms = vec![Transform::identity(), Transform::identity(), good.transform];
    let warped = WarpingReader::new(&stack, (side, side), 1, transforms);
    let mut reference = new_live();
    for frame in 0..3 {
        reference.fold(&warped, frame).expect("warped fold");
    }
    assert!(written(fold.live(), dir.path()) == written(&reference, dir.path()));

    // An error from the aligner is no failed solve: the fold ends with it,
    // before any tile takes the frame.
    let err = fold
        .fold(Box::new(Unreadable(open_one(&paths[2]))))
        .expect_err("an unreadable frame");
    assert!(err.to_string().contains("no sample can be read"), "{err}");
    assert_eq!(fold.live().frame_count(), 3);
    fold.fold(open_one(&paths[2]))
        .expect("no tile took the unreadable frame");
}

#[test]
fn live_aligned_refuses_a_frame_of_another_size() {
    let dir = common::target_tmp();
    let file = |name: &str, (width, height, spp): (u32, u32, u32)| {
        let samples: Vec<u16> = (0..width * height * spp)
            .map(|at| (at.wrapping_mul(7919) % 60_000) as u16)
            .collect();
        frame_file(dir.path(), name, (width, height, spp), &samples)
    };
    let good = file("good.tif", (64, 48, 1));
    let others = [
        (file("wider.tif", (80, 48, 1)), "80 x 48 with 1"),
        (file("taller.tif", (64, 56, 1)), "64 x 56 with 1"),
        (file("colour.tif", (64, 48, 3)), "64 x 48 with 3"),
    ];
    for align in [false, true] {
        let live = LiveDepthMap::new(64, 48, 1, &depth_map_values(4, 8), 96).expect("plan");
        let mut fold = LiveFold::new(live, align);
        for taken in 0..2 {
            for (path, size) in &others {
                let err = fold.fold(open_one(path)).expect_err("another size");
                let text = err.to_string();
                assert!(
                    text.contains(size) && text.contains("stack of 64 x 48 with 1"),
                    "align {align}, after {taken}: {text}"
                );
                assert_eq!(fold.live().frame_count(), taken);
            }
            fold.fold(open_one(&good)).expect("the stack's own size");
        }
    }
}

// ---------------------------------------------------------------------
// The `featureless-smoothing` parameter of `laplacian` and `depth-map`.
// ---------------------------------------------------------------------

const SMOOTHING_METHODS: [&str; 2] = ["laplacian", "depth-map"];

fn featureless_smoothing(t: f64) -> ParamValues {
    ParamValues::from([("featureless-smoothing".to_string(), ParamValue::Float(t))])
}

/// `algo_id` and its values over `frames`: the defaults with `explicit` on top.
fn resolved_over(
    algo_id: &str,
    frames: &MemStack<u16>,
    explicit: &ParamValues,
) -> (&'static dyn StackAlgorithm, ParamValues) {
    let algo = registry::find_stack(algo_id).expect("method is registered");
    let resolved =
        params::resolve(algo.params(), explicit, &context(frames)).expect("resolve must succeed");
    (algo, params::resolved_values(&resolved))
}

fn whole(frames: &MemStack<u16>) -> (Rect, Vec<Tile>) {
    let rect = Rect::new(0, 0, frames.width, frames.height);
    let tiles = frames
        .frames
        .iter()
        .map(|samples| Tile {
            rect,
            samples_per_pixel: frames.spp,
            samples: samples.clone(),
        })
        .collect();
    (rect, tiles)
}

/// `algo_id` with `featureless-smoothing = t` over `frames` in one untiled call.
fn fuse_whole(algo_id: &str, frames: &MemStack<u16>, t: f64) -> TileOutput {
    let (algo, values) = resolved_over(algo_id, frames, &featureless_smoothing(t));
    let (rect, tiles) = whole(frames);
    algo.fuse(&TileCtx::new(rect, &tiles), &values)
        .expect("fuse")
}

/// Mean `|4 p - neighbours|` of the channel mean over the interior pixels.
fn mean_abs_laplacian(samples: &[u16], width: u32, height: u32, spp: u32) -> f64 {
    let (width, height, spp) = (width as usize, height as usize, spp as usize);
    let mean: Vec<f64> = samples
        .chunks(spp)
        .map(|c| c.iter().map(|&v| f64::from(v)).sum::<f64>() / spp as f64)
        .collect();
    let mut total = 0.0;
    for y in 1..height - 1 {
        for x in 1..width - 1 {
            let p = y * width + x;
            let around = mean[p - 1] + mean[p + 1] + mean[p - width] + mean[p + width];
            total += (4.0 * mean[p] - around).abs();
        }
    }
    total / ((width - 2) * (height - 2)) as f64
}

fn changed_pixels(a: &[u16], b: &[u16], spp: u32) -> usize {
    a.chunks(spp as usize)
        .zip(b.chunks(spp as usize))
        .filter(|(a, b)| a != b)
        .count()
}

/// One-channel frames of a flat field, each with its own noise of the same
/// amplitude.
fn flat_noise_frames(width: u32, height: u32, frame_count: u32) -> MemStack<u16> {
    let frames = (0..frame_count)
        .map(|f| {
            (0..height)
                .flat_map(|y| (0..width).map(move |x| (x, y)))
                .map(|(x, y)| (30000 + hash_noise(x, y, f, 0) * 2000 / 32768) as u16)
                .collect()
        })
        .collect();
    MemStack::new(width, height, 1, frames)
}

#[test]
fn featureless_smoothing_off_is_byte_identical() {
    let frames = flat_noise_frames(320, 192, 4);
    let (rect, tiles) = whole(&frames);
    let ctx = TileCtx::new(rect, &tiles);
    for algo_id in SMOOTHING_METHODS {
        let mut explicit = featureless_smoothing(0.0);
        if algo_id == "laplacian" {
            explicit.insert("levels".to_string(), ParamValue::Int(3));
        }
        let (algo, zero) = resolved_over(algo_id, &frames, &explicit);
        let mut absent = zero.clone();
        assert_eq!(
            absent.remove("featureless-smoothing"),
            Some(ParamValue::Float(0.0)),
            "{algo_id}: the gate is declared"
        );

        let (a, b) = (
            algo.fuse(&ctx, &zero).expect("fuse"),
            algo.fuse(&ctx, &absent).expect("fuse"),
        );
        assert_eq!(a.tile.samples, b.tile.samples, "{algo_id}: u16 composite");
        assert_eq!(a.zmap, b.zmap, "{algo_id}: u16 Z-Map");
        let (a32, b32) = (
            algo.fuse_f32(&ctx, &zero).expect("fuse f32"),
            algo.fuse_f32(&ctx, &absent).expect("fuse f32"),
        );
        let bits = |v: &[f32]| v.iter().map(|v| v.to_bits()).collect::<Vec<_>>();
        assert_eq!(
            bits(&a32.tile.samples),
            bits(&b32.tile.samples),
            "{algo_id}: f32 composite"
        );
        assert_eq!(a32.zmap, b32.zmap, "{algo_id}: f32 Z-Map");

        for format in [SampleFormat::U16, SampleFormat::F32] {
            assert_eq!(
                algo.working_bytes_per_pixel(&zero, 1, format),
                algo.working_bytes_per_pixel(&absent, 1, format),
                "{algo_id}: working bytes"
            );
        }
        assert_eq!(
            algo.tile_support(&zero).margin(),
            algo.tile_support(&absent).margin(),
            "{algo_id}: margin"
        );

        let mut defaults = explicit.clone();
        defaults.remove("featureless-smoothing");
        let tiled = |explicit: &ParamValues, label: &str| {
            run_fusion_over(
                context(&frames),
                &frames,
                algo_id,
                label,
                160,
                explicit,
                None,
            )
        };
        let (zero_tiled, absent_tiled) = (
            tiled(&explicit, &format!("{algo_id}-gate-zero")),
            tiled(&defaults, &format!("{algo_id}-gate-absent")),
        );
        assert_eq!(zero_tiled.composite, a.tile.samples, "{algo_id}: tiled");
        assert_eq!(absent_tiled.composite, a.tile.samples, "{algo_id}: tiled");
        assert_eq!(zero_tiled.zmap, a.zmap, "{algo_id}: tiled Z-Map");
        assert_eq!(absent_tiled.zmap, a.zmap, "{algo_id}: tiled Z-Map");
    }
}

#[test]
fn featureless_smoothing_flattens_a_flat_noise_stack() {
    let frames = flat_noise_frames(128, 96, 6);
    let noise = |samples: &[u16]| mean_abs_laplacian(samples, 128, 96, 1);
    let quietest = frames
        .frames
        .iter()
        .map(|f| noise(f))
        .fold(f64::INFINITY, f64::min);

    for algo_id in SMOOTHING_METHODS {
        let off = noise(&fuse_whole(algo_id, &frames, 0.0).tile.samples);
        let on = noise(&fuse_whole(algo_id, &frames, 1.0).tile.samples);
        println!("{algo_id}: quietest frame {quietest:.1}, gate off {off:.1}, on {on:.1}");
        assert!(
            on < quietest,
            "{algo_id}: gate on {on:.1} is not below the quietest frame {quietest:.1}"
        );
        if algo_id == "laplacian" {
            assert!(off > quietest, "gate off {off:.1} against {quietest:.1}");
        } else {
            assert!(off > on, "{algo_id}: gate off {off:.1}, on {on:.1}");
        }

        // The gate's sums are part of the planned tile memory.
        let (algo, off) = resolved_over(algo_id, &frames, &featureless_smoothing(0.0));
        let (_, on) = resolved_over(algo_id, &frames, &featureless_smoothing(1.0));
        let added = algo.working_bytes_per_pixel(&on, 3, SampleFormat::U16)
            - algo.working_bytes_per_pixel(&off, 3, SampleFormat::U16);
        // Three `f64` sample sums, one `f64` score sum and a `u32` count.
        assert_eq!(added, 8 * 3 + 12, "{algo_id}: working bytes");
    }
}

/// `(left column, width)` of the vertical lines of [`thin_line_frames`]; line
/// `i` is sharp in frame `i`.
const LINES: [(u32, u32); 4] = [(20, 1), (44, 2), (76, 1), (100, 2)];

/// One-channel frames of bright vertical lines on a flat noisy field: each line
/// is sharp in one frame and 7 px box-blurred in the others.
fn thin_line_frames(width: u32, height: u32) -> MemStack<u16> {
    let frames = (0..LINES.len() as u32)
        .map(|f| {
            let line_at = |x: u32| -> i64 {
                LINES
                    .iter()
                    .enumerate()
                    .map(|(i, &(left, w))| {
                        let inside = |x: i64| (i64::from(left)..i64::from(left + w)).contains(&x);
                        if i as u32 == f {
                            20000 * i64::from(inside(i64::from(x)))
                        } else {
                            let under = (-3..=3).filter(|d| inside(i64::from(x) + d)).count();
                            20000 * under as i64 / 7
                        }
                    })
                    .sum()
            };
            (0..height)
                .flat_map(|y| (0..width).map(move |x| (x, y)))
                .map(|(x, y)| (20000 + line_at(x) + hash_noise(x, y, f, 0) * 500 / 32768) as u16)
                .collect()
        })
        .collect();
    MemStack::new(width, height, 1, frames)
}

#[test]
fn featureless_smoothing_keeps_thin_lines() {
    let frames = thin_line_frames(128, 96);
    for algo_id in SMOOTHING_METHODS {
        let off = fuse_whole(algo_id, &frames, 0.0);
        let on = fuse_whole(algo_id, &frames, 0.3);
        assert_eq!(on.zmap, off.zmap, "{algo_id}: the Z-Map is the argmax");

        let on_line = |p: usize| {
            let x = p as u32 % 128;
            LINES.iter().any(|&(left, w)| (left..left + w).contains(&x))
        };
        let deviation = (0..on.tile.samples.len())
            .filter(|&p| on_line(p))
            .map(|p| on.tile.samples[p].abs_diff(off.tile.samples[p]))
            .max()
            .expect("the frame holds line pixels");
        let background = (0..on.tile.samples.len())
            .filter(|&p| !on_line(p) && on.tile.samples[p] != off.tile.samples[p])
            .count();
        println!("{algo_id}: line deviation {deviation}, background pixels changed {background}");
        assert!(background > 0, "{algo_id}: the gate never fired");
        assert!(
            deviation <= 1,
            "{algo_id}: line pixels moved by {deviation} LSB"
        );
    }
}

#[test]
fn featureless_smoothing_tiled_matches_single_tile() {
    // 70 px checker blocks: flat noise of one amplitude in every frame, or
    // texture that one frame holds far more strongly than the others.
    let (width, height) = (320u32, 256u32);
    let frames = (0..4u32)
        .map(|f| {
            let mut samples = Vec::new();
            for y in 0..height {
                for x in 0..width {
                    let textured = (x / 70 + y / 70) % 2 == 0;
                    let amplitude = match textured {
                        false => 1500,
                        true if (x / 70) % 4 == f => 8000,
                        true => 500,
                    };
                    for c in 0..3 {
                        let value = 30000 + hash_noise(x, y, f, c) * amplitude / 32768;
                        samples.push(value as u16);
                    }
                }
            }
            samples
        })
        .collect();
    let frames = MemStack::new(width, height, 3, frames);

    for algo_id in SMOOTHING_METHODS {
        let run = |t: f64, tile_size: u32| {
            let mut explicit = featureless_smoothing(t);
            if algo_id == "laplacian" {
                explicit.insert("levels".to_string(), ParamValue::Int(3));
            }
            run_fusion_over(
                context(&frames),
                &frames,
                algo_id,
                &format!("{algo_id}-gate-{t}-{tile_size}"),
                tile_size,
                &explicit,
                None,
            )
        };
        let (tiled, single) = (run(0.5, 192), run(0.5, 1024));
        assert_eq!(tiled.zmap, single.zmap, "{algo_id}: Z-Maps differ");
        assert_eq!(
            tiled.composite, single.composite,
            "{algo_id}: composites differ"
        );
        let changed = changed_pixels(&single.composite, &run(0.0, 1024).composite, 3);
        assert!(
            changed > 0 && changed < (width * height) as usize,
            "{algo_id}: the gate must fire on some pixels and not all, changed {changed}"
        );
    }
}

/// `depth-map`'s gate at its default radii over fully covered frames, from the
/// published score rule: the pixels it fires on and the mean of the frames.
fn depth_map_gate_oracle(source: &SourceFrames, t: f64) -> (Vec<bool>, Vec<u16>) {
    let (frames, width, height, spp) = source;
    let pixels = (*width * *height) as usize;
    let mut best = vec![f32::NEG_INFINITY; pixels];
    let mut sum = vec![0.0f64; pixels];
    let mut samples_sum = vec![0.0f64; pixels * *spp as usize];
    for samples in frames {
        let pyramid = build(samples, *width, *height, *spp, 1).expect("build must succeed");
        let raw = reference_score_plane(&pyramid.levels()[0], 4);
        let raw = Plane::from_f32(&raw, *width, *height, 1).expect("score plane");
        for (p, score) in reference_score_plane(&raw, 8).into_iter().enumerate() {
            best[p] = best[p].max(score);
            sum[p] += f64::from(score);
        }
        for (acc, &v) in samples_sum.iter_mut().zip(samples) {
            *acc += f64::from(v);
        }
    }
    let count = frames.len() as f64;
    let gated = (0..pixels)
        .map(|p| f64::from(best[p]) <= (1.0 + t) * sum[p] / count)
        .collect();
    let mean = samples_sum
        .iter()
        .map(|&v| ((v / count) as f32 + 0.5) as u16)
        .collect();
    (gated, mean)
}

#[test]
fn featureless_smoothing_on_mantis_512() {
    let source = all_frames();
    for algo_id in SMOOTHING_METHODS {
        let off = run_fusion(
            algo_id,
            &format!("{algo_id}-gate-off"),
            448,
            &no_explicit(),
            None,
        );
        let on = run_fusion(
            algo_id,
            &format!("{algo_id}-gate-on"),
            448,
            &featureless_smoothing(0.3),
            None,
        );
        assert_eq!(on.zmap, off.zmap, "{algo_id}: the Z-Map is the argmax");
        let changed = changed_pixels(&on.composite, &off.composite, off.spp);
        let noise = |r: &FusionResult| mean_abs_laplacian(&r.composite, r.width, r.height, r.spp);
        println!(
            "featureless-smoothing 0.3 on mantis-512, {algo_id}: {changed} of {} pixels changed, \
             mean |Laplacian| off {:.1} on {:.1}",
            off.zmap.len(),
            noise(&off),
            noise(&on)
        );
        assert!(changed > 0, "{algo_id}: the gate never fired");

        if algo_id == "depth-map" {
            let (gated, mean) = depth_map_gate_oracle(&source, 0.3);
            let spp = off.spp as usize;
            for (p, &gated) in gated.iter().enumerate() {
                let range = p * spp..(p + 1) * spp;
                let expected = if gated { &mean } else { &off.composite };
                assert_eq!(
                    on.composite[range.clone()],
                    expected[range],
                    "depth-map: pixel {p}, gated: {gated}"
                );
            }
        }
    }
}

#[test]
fn live_depth_map_refuses_featureless_smoothing() {
    let Err(err) = LiveDepthMap::new(64, 48, 1, &featureless_smoothing(0.5), 96) else {
        panic!("a live stack must refuse featureless smoothing");
    };
    assert!(
        err.to_string().contains("smoothing featureless areas"),
        "{err}"
    );
    LiveDepthMap::new(64, 48, 1, &featureless_smoothing(0.0), 96).expect("the gate at 0 must plan");
}
