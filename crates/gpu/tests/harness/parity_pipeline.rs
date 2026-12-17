// SPDX-License-Identifier: GPL-3.0-only

//! Whole-pipeline parity over `fixtures/mantis-512` (8 frames, 512x512, 2x2
//! tiles at `tile_size = 512, levels = 5`, 160 px margin): CPU
//! (`FusionConsumer` + `WarpingReader`) against GPU (`BackendFusionConsumer`),
//! with non-identity transforms so the warp stage is compared. A differing pixel is exempt only
//! when proven: a ±1 LSB-reachable near-tie at some pyramid level, or the
//! warp's ±1 LSB tolerance propagated through `collapse` (one or two sources).

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Once};
use std::time::{Duration, Instant};

use focusforge_core::algorithm::{
    AlgorithmError, AlignAlgorithm, AlignContext, AlignOutcome, AlignStatus, ReadBuf, ReadReq,
    StackAlgorithm, TileCtx, TileReader,
};
use focusforge_core::align::{Transform, TransformSlots, WarpingReader};
use focusforge_core::equalize::GainReader;
use focusforge_core::fuse::laplacian::{Laplacian, score_plane, score_radius};
use focusforge_core::fuse::pyramid;
use focusforge_core::fuse::{BackendFusionConsumer, FusionConsumer, FusionGeometry};
use focusforge_core::gpu::{FuseMethod, TileBackend};
use focusforge_core::io::{StripCompression, StripSpec, StripWriter, TiffStack};
use focusforge_core::job::{JobControl, StageCache};
use focusforge_core::params::{ParamDesc, ParamValue, ParamValues, StackContext};
use focusforge_core::pipeline::{
    AlignRequest, FuseOutcome, FuseOutput, FuseProduct, FuseReport, FuseRequest, StageObserver,
};
use focusforge_core::project::Project;
use focusforge_core::registry;
use focusforge_core::test_algorithms::Renamed;
use focusforge_core::tile::{Rect, SampleFormat, Tile, TileScheduler, TileSchedulerOptions};
use focusforge_core::timing::{enable_trace_accounting, timing_snapshot};
use focusforge_core::zmap::ZMapReader;
use focusforge_gpu::budget::{VramBudget, device_bytes_per_tile};
use focusforge_gpu::fuse::{FusionPipelines, TileBatch, fuse_tile_gpu, select};
use focusforge_gpu::harness::{GpuBackend, gpu_backend};
use focusforge_gpu::pack::packed_len;
use focusforge_gpu::stack_tile::warp_fuse_tile_gpu;
use focusforge_gpu::transfer::{download_f32, readback_count, upload_f32};
use focusforge_gpu::warp::{WarpPipelines, warp_tile_gpu};

use crate::common::{
    MantisF32, NEAR_TIE_REL, assert_matches_cpu_outside_near_ties, derived_tile_size,
    non_identity_transforms, open_stack, repeating_mantis, worst_delta,
};
use crate::full_frame_render_identity::core_common;

const LEVELS: u32 = 5;

fn laplacian_cfg() -> ParamValues {
    levels_cfg(LEVELS)
}

fn levels_cfg(levels: u32) -> ParamValues {
    let mut cfg = ParamValues::new();
    cfg.insert("levels".to_string(), ParamValue::Int(levels as i64));
    cfg
}

/// Scheduler options planning the Laplacian's own support (reach and depth)
/// at the default tile size.
pub(crate) fn laplacian_options(scratch: PathBuf) -> TileSchedulerOptions {
    let support = Laplacian.tile_support(&laplacian_cfg());
    let mut options = TileSchedulerOptions::new(scratch);
    options.levels = support.decimation_levels;
    options.reach_px = support.reach_px;
    options
}

/// Canvas `(width, height, spp)` as one `Copy` value.
#[derive(Clone, Copy)]
struct CanvasGeom {
    width: u32,
    height: u32,
    spp: u32,
}

/// A destination pixel at one pyramid level: `raw_pixel` is the level-0
/// index (and the raw sample a probe perturbs, since the ±1 LSB warp
/// tolerance is a raw-sample property); `mapped_pixel` is its index in level
/// `level`'s `score_plane` (`x0 >> level`, `y0 >> level`, row `width >> level`).
#[derive(Clone, Copy)]
struct LevelPixel {
    level: u32,
    raw_pixel: usize,
    mapped_pixel: usize,
}

/// Which two frames a [`combined_warp_noise_reachable`] probe perturbs
/// together: `winner` (the recorded composite winner, always one of the two
/// perturbed sources) and `runner_up` (that pixel's own second-best score at
/// level 0, from [`runner_up_frame`], only used by the two-frame
/// combination). Grouped into one `Copy` value for the same
/// too_many_arguments reason as [`CanvasGeom`]/[`LevelPixel`].
#[derive(Clone, Copy)]
struct WinnerRunnerUp {
    winner: usize,
    runner_up: usize,
}

/// Builds a [`LevelPixel`] for level-0 destination `pixel` of a `width`-wide
/// plane at pyramid level `level`. Level widths follow `pyramid::build`'s
/// `div_ceil(2)` reduce chain, which equals one `div_ceil(2^level)`.
fn level_pixel(pixel: usize, width: u32, level: u32) -> LevelPixel {
    let x0 = pixel as u32 % width;
    let y0 = pixel as u32 / width;
    let width_k = width.div_ceil(1 << level);
    let mapped_pixel = ((y0 >> level) * width_k + (x0 >> level)) as usize;
    LevelPixel {
        level,
        raw_pixel: pixel,
        mapped_pixel,
    }
}

/// Every frame's warped plane over `rect` (frame coordinates, origin on the
/// `2^levels` grid) with its coverage, read through the `WarpingReader` once
/// per comparison. The near-tie proof perturbs copies of these planes and
/// never re-runs the bicubic resample for a probe.
struct WarpedPlanes {
    geom: CanvasGeom,
    rect: Rect,
    levels: u32,
    frames: Vec<Vec<u16>>,
    coverage: Vec<Option<Vec<bool>>>,
}

impl WarpedPlanes {
    fn read(reader: &WarpingReader, frame_count: usize, rect: Rect, spp: u32, levels: u32) -> Self {
        let mut coverage = Vec::with_capacity(frame_count);
        let frames = (0..frame_count)
            .map(|frame| {
                let mut samples = vec![0u16; (rect.width * rect.height * spp) as usize];
                coverage.push(
                    reader
                        .read(
                            ReadReq::plain(frame, rect).covered(),
                            ReadBuf::U16(&mut samples),
                        )
                        .expect("read warped frame for the near-tie proof"),
                );
                samples
            })
            .collect();
        Self {
            geom: CanvasGeom {
                width: rect.width,
                height: rect.height,
                spp,
            },
            rect,
            levels,
            frames,
            coverage,
        }
    }

    /// Plane pixel `pixel`'s dependency cone in plane coordinates: the
    /// composite reach on every side, both ends on the `2^levels` grid,
    /// clamped to the plane.
    fn cone(&self, pixel: usize) -> Rect {
        let CanvasGeom { width, height, .. } = self.geom;
        let (x, cone_width) = grid_span(pixel as u32 % width, 1, width, self.levels);
        let (y, cone_height) = grid_span(pixel as u32 / width, 1, height, self.levels);
        Rect::new(x, y, cone_width, cone_height)
    }

    /// Frame `frame`'s samples over `cone` with every `(pixel, delta)` of
    /// `deltas` applied to each channel, clamped to `0..=65535`. A pixel
    /// outside the cone lies beyond its reach and is skipped.
    fn cone_samples(&self, frame: usize, cone: Rect, deltas: &[(usize, i32)]) -> Vec<u16> {
        let CanvasGeom { width, spp, .. } = self.geom;
        let mut samples = crop_samples(&self.frames[frame], width, spp, cone);
        let spp = spp as usize;
        for &(pixel, delta) in deltas {
            let Some(local) = cone_pixel(cone, width as usize, pixel) else {
                continue;
            };
            for sample in &mut samples[local * spp..(local + 1) * spp] {
                *sample = (i32::from(*sample) + delta).clamp(0, 65535) as u16;
            }
        }
        samples
    }

    fn cone_coverage(&self, frame: usize, cone: Rect) -> Option<Vec<bool>> {
        self.coverage[frame]
            .as_ref()
            .map(|covered| crop_samples(covered, self.geom.width, 1, cone))
    }
}

/// `at..at + len` grown by the composite reach on each side, both ends on
/// the `2^levels` grid, clamped to `end`: `(start, length)`.
fn grid_span(at: u32, len: u32, end: u32, levels: u32) -> (u32, u32) {
    let reach = Laplacian.tile_support(&levels_cfg(levels)).reach_px;
    let grid = 1u32 << levels;
    let start = at.saturating_sub(reach) / grid * grid;
    (
        start,
        (at + len + reach).next_multiple_of(grid).min(end) - start,
    )
}

/// Pixel `pixel` of a `width`-wide plane as an index into `cone`, `None`
/// outside it.
fn cone_pixel(cone: Rect, width: usize, pixel: usize) -> Option<usize> {
    let (x, y) = ((pixel % width) as u32, (pixel / width) as u32);
    let inside =
        (cone.x..cone.x + cone.width).contains(&x) && (cone.y..cone.y + cone.height).contains(&y);
    inside.then(|| ((y - cone.y) * cone.width + x - cone.x) as usize)
}

fn scratch_base(label: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("parity_pipeline_scratch_{label}"))
}

fn tmp_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(name)
}

struct RunOutputs {
    composite_path: PathBuf,
    zmap_path: PathBuf,
}

/// The CPU twin over `frames`, described by `stack_ctx`, planned at `tile_size`.
fn run_cpu(
    label: &str,
    frames: &dyn TileReader,
    stack_ctx: StackContext,
    tile_size: u32,
    transforms: Vec<Transform>,
) -> RunOutputs {
    let (width, height, spp) = (
        stack_ctx.width,
        stack_ctx.height,
        stack_ctx.samples_per_pixel,
    );
    let frame_count = stack_ctx.frame_count;

    let reader = WarpingReader::new(frames, (width, height), spp, transforms);
    let mut options = laplacian_options(scratch_base(&format!("{label}_cpu")));
    options.tile_size = tile_size;
    let scheduler =
        TileScheduler::new(&reader, stack_ctx, spp, &options).expect("scheduler must build");

    let composite_path = tmp_path(&format!("parity_pipeline_{label}_cpu_composite.tif"));
    let zmap_path = tmp_path(&format!("parity_pipeline_{label}_cpu_zmap.tif"));

    let cfg = laplacian_cfg();
    let consumer = FusionConsumer::create(
        &Laplacian,
        cfg,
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
    .expect("create must succeed");
    scheduler.run(&consumer).expect("cpu run must succeed");
    consumer.finish().expect("finish must succeed");

    RunOutputs {
        composite_path,
        zmap_path,
    }
}

/// `None` when there is no usable adapter -- callers `return` early on
/// `None`, printing the skip reason themselves via [`focusforge_gpu::device::shared_device_or_skip`].
/// A run in which any tile fell back to the host path fails: the GPU is then
/// not what was compared.
fn run_gpu(
    label: &str,
    frames: &dyn TileReader,
    stack_ctx: StackContext,
    tile_size: u32,
    transforms: Vec<Transform>,
) -> Option<RunOutputs> {
    focusforge_gpu::device::shared_device_or_skip()?;
    let backend = gpu_backend().expect("gpu backend");

    let (width, height, spp) = (
        stack_ctx.width,
        stack_ctx.height,
        stack_ctx.samples_per_pixel,
    );
    let frame_count = stack_ctx.frame_count;

    let mut options = laplacian_options(scratch_base(&format!("{label}_gpu")));
    options.tile_size = tile_size;
    let scheduler =
        TileScheduler::new(frames, stack_ctx, spp, &options).expect("scheduler must build");

    let composite_path = tmp_path(&format!("parity_pipeline_{label}_gpu_composite.tif"));
    let zmap_path = tmp_path(&format!("parity_pipeline_{label}_gpu_zmap.tif"));

    let cfg = laplacian_cfg();
    let sink = FusionConsumer::create(
        &Laplacian,
        cfg,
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
    .expect("create must succeed");
    let slots = TransformSlots::from(transforms);
    let consumer = BackendFusionConsumer::new(
        backend,
        frames,
        (width, height),
        &slots,
        spp,
        FuseMethod::Laplacian {
            levels: LEVELS,
            range_projection: None,
        },
        &sink,
    );
    scheduler.run(&consumer).expect("gpu run must succeed");
    let fallback_tiles = consumer.fallback_tiles();
    assert_eq!(
        fallback_tiles, 0,
        "{label}: {fallback_tiles} tile(s) fell back to the host path, so the GPU did not \
         produce this result"
    );
    sink.finish().expect("finish must succeed");

    Some(RunOutputs {
        composite_path,
        zmap_path,
    })
}

fn read_composite(path: &Path) -> (Vec<u16>, u32, u32, u32) {
    let owned = path.to_path_buf();
    let stack = TiffStack::open_files(std::slice::from_ref(&owned)).expect("reopen composite");
    let (w, h) = stack.dimensions();
    let spp = stack.header(0).samples_per_pixel;
    let samples = stack
        .read_tile(0, Rect::new(0, 0, w, h))
        .expect("read composite")
        .samples;
    (samples, w, h, spp)
}

fn read_zmap(path: &Path) -> Vec<u16> {
    let reader = ZMapReader::open(path).expect("reopen zmap");
    let (w, h) = reader.dimensions();
    let mut out = vec![0u16; (w * h) as usize];
    reader
        .read_tile_into(Rect::new(0, 0, w, h), &mut out)
        .expect("read zmap");
    out
}

/// Every frame's level-`level` windowed score over the whole plane, from the
/// frames' warped planes, so a pixel's near-tie margin is a lookup. Builds
/// the planes' full `levels`-deep pyramid; runs once per level via
/// [`level_scores_cached`].
fn whole_canvas_level_scores(planes: &WarpedPlanes, level: u32) -> Vec<Vec<f32>> {
    let CanvasGeom { width, height, spp } = planes.geom;
    let radius = score_radius(planes.levels, level);
    planes
        .frames
        .iter()
        .map(|samples| {
            let pyr =
                pyramid::build(samples, width, height, spp, planes.levels).expect("build pyramid");
            score_plane(&pyr.levels()[level as usize], radius)
        })
        .collect()
}

/// Lazily fills and reads `cache[level]` via [`whole_canvas_level_scores`]:
/// probing every disputed composite pixel level-by-level would otherwise
/// recompute an all-frame, whole-canvas pyramid build once per pixel per
/// level; this keeps one `Vec<Vec<f32>>` per level index around across the
/// whole per-pixel loop, built at most once per level actually needed.
fn level_scores_cached<'a>(
    cache: &'a mut [Option<Vec<Vec<f32>>>],
    planes: &WarpedPlanes,
    level: u32,
) -> &'a [Vec<f32>] {
    cache[level as usize]
        .get_or_insert_with(|| whole_canvas_level_scores(planes, level))
        .as_slice()
}

/// Frame `frame`'s level-`lp.level` score at `lp.mapped_pixel` after the
/// single raw-sample perturbation `delta` at `lp.raw_pixel`, via
/// [`score_from_samples`]: the ±1 LSB tolerance is a raw-sample property, and
/// `lp.raw_pixel` feeds level `lp.level`'s mapped pixel most directly.
fn perturbed_frame_score_at(
    planes: &WarpedPlanes,
    frame: usize,
    lp: LevelPixel,
    delta: i32,
) -> f32 {
    score_from_samples(planes, frame, lp, &[(lp.raw_pixel, delta)])
}

/// Which way a full-window worst-case search pushes a frame's score: helping
/// the challenger/runner-up frame's score go up, or helping the current
/// winner's score go down.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ScoreDirection {
    Maximize,
    Minimize,
}

/// A fast, single-pixel-only stand-in for `score_plane`'s box sum at
/// `pixel` -- mathematically the same clamp-to-edge window sum
/// `score_plane` computes (only the accumulation order differs, row-major
/// direct double loop here instead of `score_plane`'s separable two-pass),
/// used only for the *ranking* phase below, where hundreds of isolated
/// single-tap probes only need to compare relative effect sizes, never a
/// bit-exact match to the production function. Every score this module
/// actually reports goes through the real `score_plane` via
/// [`score_from_samples`], never this shortcut.
fn score_at_pixel_fast(level: &pyramid::Plane, radius: u32, pixel: usize) -> f32 {
    let width = level.width();
    let height = level.height();
    let spp = level.samples_per_pixel();
    let data = level.data();
    let px = (pixel as u32 % width) as i64;
    let py = (pixel as u32 / width) as i64;
    let r = radius as i64;
    let mut acc = 0.0f32;
    for dy in -r..=r {
        let sy = (py + dy).clamp(0, height as i64 - 1) as u32;
        for dx in -r..=r {
            let sx = (px + dx).clamp(0, width as i64 - 1) as u32;
            for c in 0..spp {
                let idx = ((sy * width + sx) * spp + c) as usize;
                acc += data[idx].abs();
            }
        }
    }
    acc
}

/// `score` of frame `frame`'s level `lp.level` at `lp.raw_pixel`, after
/// applying `deltas` to the frame's plane over the pixel's cone
/// ([`WarpedPlanes::cone`]) and rebuilding a `lp.level + 1`-level pyramid of
/// it (level `k`'s Laplacian needs only `G_k` and `G_{k+1}`).
fn probe_score(
    planes: &WarpedPlanes,
    frame: usize,
    lp: LevelPixel,
    deltas: &[(usize, i32)],
    score: impl Fn(&pyramid::Plane, u32, usize) -> f32,
) -> f32 {
    let cone = planes.cone(lp.raw_pixel);
    let samples = planes.cone_samples(frame, cone, deltas);
    let pyr = pyramid::build(
        &samples,
        cone.width,
        cone.height,
        planes.geom.spp,
        lp.level + 1,
    )
    .expect("build pyramid for probe");
    let local = cone_pixel(cone, planes.geom.width as usize, lp.raw_pixel)
        .expect("a pixel lies in its own cone");
    let mapped = level_pixel(local, cone.width, lp.level).mapped_pixel;
    let radius = score_radius(planes.levels, lp.level);
    score(&pyr.levels()[lp.level as usize], radius, mapped)
}

/// The real `score_plane` value at `lp` after applying `deltas` to frame
/// `frame` ([`probe_score`]). Every number the full-window search reports
/// goes through this, never [`score_from_samples_fast`].
fn score_from_samples(
    planes: &WarpedPlanes,
    frame: usize,
    lp: LevelPixel,
    deltas: &[(usize, i32)],
) -> f32 {
    probe_score(planes, frame, lp, deltas, |level, radius, pixel| {
        score_plane(level, radius)[pixel]
    })
}

/// [`score_at_pixel_fast`] at `lp` after applying `deltas` to frame `frame`
/// ([`probe_score`]) -- the ranking phase's inner probe (hundreds of calls
/// per frame), never used for a number this module actually reports.
fn score_from_samples_fast(
    planes: &WarpedPlanes,
    frame: usize,
    lp: LevelPixel,
    deltas: &[(usize, i32)],
) -> f32 {
    probe_score(planes, frame, lp, deltas, score_at_pixel_fast)
}

/// Every raw position `score_plane`'s `(2*radius+1)`-square window at
/// `pixel` reads from, clamp-to-edge exactly as `score_plane`/its own
/// `clamp_edge` clamp -- up to `(2*radius+1)^2` positions (289 at
/// `radius = 8`), deduped (edge clamping can repeat a position more than
/// once for a pixel near the frame boundary). Always defined in raw
/// (level-0) source-pixel coordinates, at level 0's own window radius,
/// regardless of which level's score the caller ultimately optimizes: the
/// ±1 LSB tolerance this search perturbs is a raw-sample property, so the
/// search space of candidate taps never changes with the pyramid level
/// being read back.
fn window_taps(planes: &WarpedPlanes, pixel: usize) -> Vec<usize> {
    let CanvasGeom { width, height, .. } = planes.geom;
    let radius = score_radius(planes.levels, 0) as i64;
    let px = (pixel as u32 % width) as i64;
    let py = (pixel as u32 / width) as i64;
    let mut taps = Vec::new();
    for dy in -radius..=radius {
        let y = (py + dy).clamp(0, height as i64 - 1) as u32;
        for dx in -radius..=radius {
            let x = (px + dx).clamp(0, width as i64 - 1) as u32;
            taps.push((y * width + x) as usize);
        }
    }
    taps.sort_unstable();
    taps.dedup();
    taps
}

/// The four axis-aligned neighbours of a raw pixel (offset ±1 on one axis).
/// Under `pyramid::KERNEL` (`[1,4,6,4,1]/16`) an axis offset-1 tap has the
/// largest non-centre 2D weight, `4/16 * 6/16`, ahead of a diagonal
/// (`4/16 * 4/16`) or an axis offset-2 tap (`1/16 * 6/16`).
const NEIGHBOR_OFFSETS: [(i32, i32); 4] = [(1, 0), (-1, 0), (0, 1), (0, -1)];

/// Raw pixel index at `pixel`'s own `(dx, dy)` axis-aligned neighbor,
/// clamped to the canvas edge exactly like [`window_taps`]'s own
/// clamp-to-edge rule -- never wraps or reads outside the canvas near a
/// boundary.
fn neighbor_pixel(width: u32, height: u32, pixel: usize, dx: i32, dy: i32) -> usize {
    let px = (pixel as u32 % width) as i64;
    let py = (pixel as u32 / width) as i64;
    let nx = (px + dx as i64).clamp(0, width as i64 - 1) as u32;
    let ny = (py + dy as i64).clamp(0, height as i64 - 1) as u32;
    (ny * width + nx) as usize
}

/// For each raw tap in the raw-coordinate window around `lp.raw_pixel`, the
/// isolated `{-1, +1}` LSB perturbation (tried alone, one rebuild each via
/// [`score_from_samples_fast`]) that moves frame `frame`'s score at
/// `lp.mapped_pixel` (level `lp.level`) furthest in `direction`'s sense --
/// kept only if it actually helps (a tap whose best isolated delta doesn't
/// move the score the wanted way is dropped, never forced), sorted by the
/// size of that isolated move, largest first. A heuristic for *which* raw
/// samples to touch and in which direction; [`score_from_samples`] on the
/// resulting list is what reads the real, combined effect (`score_plane`
/// sums `|L0|`, not `L0`, so isolated deltas don't superpose exactly).
fn ranked_tap_deltas(
    planes: &WarpedPlanes,
    frame: usize,
    lp: LevelPixel,
    baseline: f32,
    direction: ScoreDirection,
) -> Vec<(usize, i32, f32)> {
    let mut ranked: Vec<(usize, i32, f32)> = window_taps(planes, lp.raw_pixel)
        .into_iter()
        .filter_map(|tap| {
            let plus = score_from_samples_fast(planes, frame, lp, &[(tap, 1)]);
            let minus = score_from_samples_fast(planes, frame, lp, &[(tap, -1)]);
            let (delta, score) = match direction {
                ScoreDirection::Maximize if plus >= minus => (1, plus),
                ScoreDirection::Maximize => (-1, minus),
                ScoreDirection::Minimize if plus <= minus => (1, plus),
                ScoreDirection::Minimize => (-1, minus),
            };
            let helps = match direction {
                ScoreDirection::Maximize => score > baseline,
                ScoreDirection::Minimize => score < baseline,
            };
            helps.then_some((tap, delta, (score - baseline).abs()))
        })
        .collect();
    ranked.sort_by(|a, b| b.2.partial_cmp(&a.2).expect("effects are always finite"));
    ranked
}

/// The full-window worst-case reachable score for frame `frame` at
/// `lp.mapped_pixel` (level `lp.level`): every window tap's own best
/// `{-1, +1}` LSB direction ([`ranked_tap_deltas`]), applied all at once and
/// the pyramid rebuilt once more with the real `score_plane`
/// ([`score_from_samples`]) -- the actual worst/best score this frame can
/// reach at this level's mapped pixel under the warp stage's own already-
/// verified per-sample tolerance, applied everywhere the score window
/// reads, not only at the destination pixel. Returns `(score,
/// ranked_taps)`; the caller reports `ranked_taps.len()` against
/// `window_taps(..).len()` as the "how much of the window actually moved"
/// fraction.
fn full_window_worst_case(
    planes: &WarpedPlanes,
    frame: usize,
    lp: LevelPixel,
    direction: ScoreDirection,
) -> (f32, Vec<(usize, i32, f32)>) {
    let baseline = score_from_samples(planes, frame, lp, &[]);
    let ranked = ranked_tap_deltas(planes, frame, lp, baseline, direction);
    let deltas: Vec<(usize, i32)> = ranked.iter().map(|&(t, d, _)| (t, d)).collect();
    let score = score_from_samples(planes, frame, lp, &deltas);
    (score, ranked)
}

/// The smallest prefix length of `ranked` (already sorted by isolated
/// impact, descending, and applied symmetrically to `winner_ranked` /
/// `challenger_ranked` at the same `k` on both sides) at which the
/// challenger's real, combined score first exceeds the winner's -- the
/// "how many of the window's taps did it actually take" figure the
/// reachability report is judged on. `None` if no prefix up to the full
/// list reaches it (the full worst case in [`full_window_worst_case`]
/// already didn't flip, so this is never called in that case).
fn minimal_symmetric_taps(
    planes: &WarpedPlanes,
    frames: WinnerRunnerUp,
    lp: LevelPixel,
    winner_ranked: &[(usize, i32, f32)],
    challenger_ranked: &[(usize, i32, f32)],
) -> Option<usize> {
    let max_k = winner_ranked.len().max(challenger_ranked.len());
    (1..=max_k).find(|&k| {
        let w_deltas: Vec<(usize, i32)> = winner_ranked
            .iter()
            .take(k)
            .map(|&(t, d, _)| (t, d))
            .collect();
        let c_deltas: Vec<(usize, i32)> = challenger_ranked
            .iter()
            .take(k)
            .map(|&(t, d, _)| (t, d))
            .collect();
        let w_score = score_from_samples(planes, frames.winner, lp, &w_deltas);
        let c_score = score_from_samples(planes, frames.runner_up, lp, &c_deltas);
        c_score > w_score
    })
}

/// The full-window reachability fallback for a pixel the single-/double-
/// frame check ([`reachable_near_tie`]'s first pass) could not resolve: the
/// current winner pushed toward its full-window worst score, the disputed
/// winner pushed toward its full-window best, both via
/// [`full_window_worst_case`], at level `lp.level`'s own mapped pixel. If
/// the disputed winner's best exceeds the recorded winner's worst, the
/// pixel is a proven near-tie under the full score window, and the minimal
/// symmetric tap count ([`minimal_symmetric_taps`]) against the window's
/// total is printed as the "how much of the window actually moved" figure.
fn full_window_reachable_near_tie(
    planes: &WarpedPlanes,
    lp: LevelPixel,
    recorded_winner: usize,
    disputed_winner: usize,
) -> bool {
    let raw_pixel = lp.raw_pixel;
    let level = lp.level;
    let window_size = window_taps(planes, raw_pixel).len();
    let (winner_worst, winner_ranked) =
        full_window_worst_case(planes, recorded_winner, lp, ScoreDirection::Minimize);
    let (challenger_best, challenger_ranked) =
        full_window_worst_case(planes, disputed_winner, lp, ScoreDirection::Maximize);
    let flip_reached = challenger_best > winner_worst;
    println!(
        "pixel {raw_pixel} level {level} full-window search: winner(frame {recorded_winner}) \
         worst={winner_worst} ({}/{window_size} taps moved); challenger(frame {disputed_winner}) \
         best={challenger_best} ({}/{window_size} taps moved); flip_reached={flip_reached}",
        winner_ranked.len(),
        challenger_ranked.len()
    );
    if flip_reached {
        let minimal_k = minimal_symmetric_taps(
            planes,
            WinnerRunnerUp {
                winner: recorded_winner,
                runner_up: disputed_winner,
            },
            lp,
            &winner_ranked,
            &challenger_ranked,
        );
        println!(
            "pixel {raw_pixel} level {level} full-window search: minimal symmetric taps to first \
             cross = {minimal_k:?} of {window_size} per side"
        );
    }
    flip_reached
}

/// The argmax over `scores[.][mapped_pixel]`, with
/// `scores[replaced_frame][mapped_pixel]` substituted by `replaced_score` --
/// first-frame-wins on an exact tie, which only matters for detecting
/// whether the winner *changed*, not for reproducing the real algorithm's
/// own tie-break.
fn argmax_with_override(
    scores: &[Vec<f32>],
    mapped_pixel: usize,
    replaced_frame: usize,
    replaced_score: f32,
) -> usize {
    let value_of = |f: usize| -> f32 {
        if f == replaced_frame {
            replaced_score
        } else {
            scores[f][mapped_pixel]
        }
    };
    let mut best_frame = 0usize;
    let mut best_value = value_of(0);
    for f in 1..scores.len() {
        let v = value_of(f);
        if v > best_value {
            best_value = v;
            best_frame = f;
        }
    }
    best_frame
}

/// `(winner, runner_up)` by score at `mapped_pixel`, first frame winning an
/// exact tie like [`argmax_with_override`]. Stands in for the recorded
/// winner at levels above 0, where the GPU reads back no winner buffer, so
/// a tight CPU margin is the only signal of an unstable selection.
fn top_two_frames(scores: &[Vec<f32>], mapped_pixel: usize) -> (usize, usize) {
    let mut frames: Vec<usize> = (0..scores.len()).collect();
    frames.sort_by(|&a, &b| {
        scores[b][mapped_pixel]
            .partial_cmp(&scores[a][mapped_pixel])
            .expect("scores are always finite")
    });
    (frames[0], frames[1])
}

/// Proven-near-tie by ±1 LSB perturbation *reachability* at level
/// `lp.level`'s own mapped pixel: for every contributing frame, try both
/// perturbation directions of that frame's own warped pixel value at
/// `lp.raw_pixel` (the warp kernel's own tolerance, not a new constant)
/// and recompute the argmax with only that frame's score replaced. The
/// pixel is a proven near-tie iff some frame/direction moves the argmax
/// away from `recorded_winner` -- this level's own actual winner selection,
/// never a value this function invents.
///
/// If no single-frame, destination-pixel probe flips the argmax,
/// [`full_window_reachable_near_tie`] pushes `recorded_winner` to its worst
/// and `disputed_winner` to its best over the whole 17x17 score window.
fn reachable_near_tie(
    planes: &WarpedPlanes,
    scores: &[Vec<f32>],
    lp: LevelPixel,
    recorded_winner: usize,
    disputed_winner: usize,
) -> bool {
    for frame in 0..scores.len() {
        for delta in [1i32, -1i32] {
            let perturbed = perturbed_frame_score_at(planes, frame, lp, delta);
            let new_winner = argmax_with_override(scores, lp.mapped_pixel, frame, perturbed);
            if new_winner != recorded_winner {
                return true;
            }
        }
    }
    full_window_reachable_near_tie(planes, lp, recorded_winner, disputed_winner)
}

/// Whether `lp` is a proven near-tie (±1 LSB reachability via
/// [`reachable_near_tie`], not `NEAR_TIE_REL`), plus `(best, runner_up)` for
/// the diagnostic. Used by the level-0 Z-Map check and by the composite
/// check at every level: a flipped near-tie picks a different, equally valid
/// frame whose value can differ by hundreds of LSBs.
fn near_tie_status(
    planes: &WarpedPlanes,
    scores: &[Vec<f32>],
    lp: LevelPixel,
    recorded_winner: usize,
    disputed_winner: usize,
) -> (bool, f32, f32) {
    let mut pixel_scores: Vec<f32> = scores.iter().map(|s| s[lp.mapped_pixel]).collect();
    pixel_scores.sort_by(|a, b| b.partial_cmp(a).expect("scores are always finite"));
    let (best, runner_up) = (pixel_scores[0], pixel_scores[1]);
    let is_near_tie = reachable_near_tie(planes, scores, lp, recorded_winner, disputed_winner);
    (is_near_tie, best, runner_up)
}

/// Rebuilds the real CPU composite at `pixel` (every channel) after applying
/// each `(frame, tap, delta)` in `perturbations` to that frame's warped raw
/// samples ([`WarpedPlanes::cone_samples`]'s clamp), through the actual
/// [`Laplacian::fuse`] with coverage over the pixel's cone
/// ([`WarpedPlanes::cone`]); other frames stay unperturbed.
fn rebuild_composite_pixel_with_perturbations(
    planes: &WarpedPlanes,
    perturbations: &[(usize, usize, i32)],
    pixel: usize,
) -> Vec<u16> {
    let cone = planes.cone(pixel);
    let rect = Rect {
        x: planes.rect.x + cone.x,
        y: planes.rect.y + cone.y,
        ..cone
    };
    let spp = planes.geom.spp;
    let (tiles, coverage): (Vec<Tile>, Vec<Option<Vec<bool>>>) = (0..planes.frames.len())
        .map(|f| {
            let deltas: Vec<(usize, i32)> = perturbations
                .iter()
                .filter(|&&(frame, _, _)| frame == f)
                .map(|&(_, tap, delta)| (tap, delta))
                .collect();
            let tile = Tile {
                rect,
                samples_per_pixel: spp,
                samples: planes.cone_samples(f, cone, &deltas),
            };
            (tile, planes.cone_coverage(f, cone))
        })
        .unzip();
    let ctx = TileCtx::new(rect, &tiles).with_coverage(&coverage);
    let output = Laplacian
        .fuse(&ctx, &levels_cfg(planes.levels))
        .expect("cpu fuse must succeed for the warp-noise-propagation probe");
    let local =
        cone_pixel(cone, planes.geom.width as usize, pixel).expect("a pixel lies in its own cone");
    let spp = spp as usize;
    output.tile.samples[local * spp..(local + 1) * spp].to_vec()
}

/// [`rebuild_composite_pixel_with_perturbations`] for a single source.
fn rebuild_composite_pixel_with_perturbation(
    planes: &WarpedPlanes,
    winner: usize,
    pixel: usize,
    delta: i32,
) -> Vec<u16> {
    rebuild_composite_pixel_with_perturbations(planes, &[(winner, pixel, delta)], pixel)
}

/// Whether a lone ±1 LSB perturbation of the recorded winner's raw sample
/// at `pixel`, rebuilt through the real `Laplacian::fuse`
/// ([`rebuild_composite_pixel_with_perturbation`]), moves the composite by
/// at least `observed_delta`. Selection never changes: this is the warp
/// tolerance amplified by `collapse`'s clamp-to-edge taps at a boundary.
/// Returns `(exempted, best_reachable_delta)`.
fn warp_noise_propagation_reachable(
    planes: &WarpedPlanes,
    winner: usize,
    pixel: usize,
    baseline: &[u16],
    observed_delta: i32,
) -> (bool, i32) {
    let spp = planes.geom.spp as usize;
    let mut best_reachable = 0i32;
    for delta in [1i32, -1i32] {
        let perturbed = rebuild_composite_pixel_with_perturbation(planes, winner, pixel, delta);
        let reach = (0..spp)
            .map(|c| (i32::from(perturbed[c]) - i32::from(baseline[c])).abs())
            .max()
            .unwrap_or(0);
        best_reachable = best_reachable.max(reach);
    }
    (best_reachable >= observed_delta, best_reachable)
}

/// The frame with the highest level-0 score at `mapped_pixel` among every
/// frame other than `winner` -- the "second contending frame" the two-frame
/// combination in [`combined_warp_noise_reachable`] perturbs alongside
/// `winner`. Unlike [`top_two_frames`] (which derives *both* ends of a pair
/// from `scores` alone, for levels with no independently known winner),
/// `winner` here is already the real, recorded winner
/// (`cpu_zmap[pixel]`), so only the runner-up side needs deriving.
fn runner_up_frame(scores: &[Vec<f32>], mapped_pixel: usize, winner: usize) -> usize {
    (0..scores.len())
        .filter(|&f| f != winner)
        .max_by(|&a, &b| {
            scores[a][mapped_pixel]
                .partial_cmp(&scores[b][mapped_pixel])
                .expect("scores are always finite")
        })
        .expect("frame_count > 1")
}

/// The two-source fallback tried only after
/// [`warp_noise_propagation_reachable`]'s own single-source check fails:
/// whether combining **two**
/// independently ±1 LSB perturbed sources -- still each individually
/// bounded by the same already-verified per-sample warp tolerance -- moves
/// the composite at `pixel` by at least `observed_delta`. Two combinations,
/// both via [`rebuild_composite_pixel_with_perturbations`], each tried at
/// all four sign combinations (`++`, `+-`, `-+`, `--`):
///
/// 1. `frames.winner`'s own destination tap plus one axis-aligned immediate
///    neighbor tap of the *same* frame, for each offset in
///    [`NEIGHBOR_OFFSETS`] (stops at the first offset that reaches
///    `observed_delta`).
/// 2. `frames.winner`'s own destination tap plus `frames.runner_up`'s own
///    destination tap -- two different frames, not two taps of one frame.
///
/// Bounded: at most `4 neighbors * 4 signs + 4 signs = 20` composite
/// rebuilds per disputed pixel, never a full-window-style search. Returns
/// `(exempted, best_reachable_delta, mechanism)`; `mechanism` is
/// `"same-frame-neighbor"` or `"two-frame"`, whichever produced
/// `best_reachable_delta`, meaningful only when `exempted` is true.
fn combined_warp_noise_reachable(
    planes: &WarpedPlanes,
    frames: WinnerRunnerUp,
    pixel: usize,
    baseline: &[u16],
    observed_delta: i32,
) -> (bool, i32, &'static str) {
    let CanvasGeom { width, height, spp } = planes.geom;
    let spp = spp as usize;
    let reach_of = |perturbed: &[u16]| -> i32 {
        (0..spp)
            .map(|c| (i32::from(perturbed[c]) - i32::from(baseline[c])).abs())
            .max()
            .unwrap_or(0)
    };

    let mut best_reachable = 0i32;
    let mut best_mechanism = "";

    for &(dx, dy) in &NEIGHBOR_OFFSETS {
        let neighbor = neighbor_pixel(width, height, pixel, dx, dy);
        for winner_delta in [1i32, -1i32] {
            for neighbor_delta in [1i32, -1i32] {
                let perturbed = rebuild_composite_pixel_with_perturbations(
                    planes,
                    &[
                        (frames.winner, pixel, winner_delta),
                        (frames.winner, neighbor, neighbor_delta),
                    ],
                    pixel,
                );
                let reach = reach_of(&perturbed);
                if reach > best_reachable {
                    best_reachable = reach;
                    best_mechanism = "same-frame-neighbor";
                }
            }
        }
        if best_reachable >= observed_delta {
            return (true, best_reachable, best_mechanism);
        }
    }

    if frames.runner_up != frames.winner {
        for winner_delta in [1i32, -1i32] {
            for runner_up_delta in [1i32, -1i32] {
                let perturbed = rebuild_composite_pixel_with_perturbations(
                    planes,
                    &[
                        (frames.winner, pixel, winner_delta),
                        (frames.runner_up, pixel, runner_up_delta),
                    ],
                    pixel,
                );
                let reach = reach_of(&perturbed);
                if reach > best_reachable {
                    best_reachable = reach;
                    best_mechanism = "two-frame";
                }
            }
        }
    }

    (
        best_reachable >= observed_delta,
        best_reachable,
        best_mechanism,
    )
}

/// Pixels and worst `|delta|` of one divergence class; `worst_at` is the
/// worst sample's index in the compared region.
#[derive(Clone, Copy, Debug, Default)]
struct ClassFigure {
    pixels: usize,
    worst: i32,
    worst_at: usize,
}

impl ClassFigure {
    /// Counts one pixel whose channel deltas are `deltas`, its first sample
    /// at `first_sample`.
    fn count(&mut self, deltas: &[i32], first_sample: usize) {
        self.pixels += 1;
        for (channel, &delta) in deltas.iter().enumerate() {
            if delta > self.worst {
                self.worst = delta;
                self.worst_at = first_sample + channel;
            }
        }
    }
}

/// Every composite pixel more than 1 LSB apart, in exactly one class: a
/// ±1 LSB-reachable near-tie at the first level that explains it, the warp's
/// ±1 LSB tolerance carried through `collapse` from one or from two sources,
/// reproduced by the CPU fuse of the GPU warp's samples, or unexplained.
#[derive(Debug, Default)]
struct DivergenceClasses {
    near_tie: Vec<ClassFigure>,
    warp_noise_single: ClassFigure,
    warp_noise_two_source: ClassFigure,
    gpu_warp_samples: ClassFigure,
    unexplained: ClassFigure,
    /// Z-Map pixels that differ with no reachable near-tie at level 0.
    zmap_unproven: usize,
}

impl std::fmt::Display for DivergenceClasses {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let figure = |class: &ClassFigure| {
            format!(
                "{} px, worst {} at sample {}",
                class.pixels, class.worst, class.worst_at
            )
        };
        for (level, class) in self.near_tie.iter().enumerate() {
            write!(f, "near-tie level {level}: {}; ", figure(class))?;
        }
        write!(
            f,
            "single-source warp noise: {}; two-source warp noise: {}; GPU warp samples: {}; \
             unexplained: {}; Z-Map pixels with no reachable near-tie: {}",
            figure(&self.warp_noise_single),
            figure(&self.warp_noise_two_source),
            figure(&self.gpu_warp_samples),
            figure(&self.unexplained),
            self.zmap_unproven
        )
    }
}

/// Both twins' composites and Z-Maps over `rect`, a rect of the planes the
/// classifier probes.
struct ComparedRegion<'a> {
    rect: Rect,
    cpu: &'a [u16],
    gpu: &'a [u16],
    cpu_zmap: &'a [u16],
    gpu_zmap: &'a [u16],
    /// The CPU fuse of the GPU warp's samples, given only where every one of
    /// them is within 1 LSB of the CPU warp's.
    from_gpu_warp: Option<&'a [u16]>,
}

/// Classifies every pixel of `region` more than 1 LSB apart. Level 0 uses
/// the GPU Z-Map; levels `1..levels` have no GPU winner read back, so they
/// use the CPU's own winner/runner-up margin ([`top_two_frames`]). A pixel
/// no level explains is tried as warp noise from one source, then two, then
/// against [`ComparedRegion::from_gpu_warp`].
fn classify_composite_divergence(
    planes: &WarpedPlanes,
    region: &ComparedRegion,
) -> DivergenceClasses {
    let width = planes.geom.width;
    let spp = planes.geom.spp as usize;
    let levels = planes.levels;
    let rect = region.rect;
    let plane_pixel = |i: usize| -> usize {
        let (x, y) = (i as u32 % rect.width, i as u32 / rect.width);
        ((rect.y + y) * width + rect.x + x) as usize
    };
    let mut level_scores: Vec<Option<Vec<Vec<f32>>>> = (0..levels).map(|_| None).collect();
    let mut classes = DivergenceClasses {
        near_tie: vec![ClassFigure::default(); levels as usize],
        ..DivergenceClasses::default()
    };

    let mut zmap_near_ties = HashSet::new();
    for (i, (&g, &c)) in region.gpu_zmap.iter().zip(region.cpu_zmap).enumerate() {
        if g == c {
            continue;
        }
        let pixel = plane_pixel(i);
        let lp = level_pixel(pixel, width, 0);
        let scores = level_scores_cached(&mut level_scores, planes, 0);
        let (is_near_tie, best, runner_up) =
            near_tie_status(planes, scores, lp, c as usize, g as usize);
        println!(
            "whole-pipeline zmap parity: pixel {pixel} differs (gpu={g}, cpu={c}), cpu margin={} \
             static_bound={} reachable_near_tie={is_near_tie}",
            best - runner_up,
            NEAR_TIE_REL * best
        );
        if is_near_tie {
            zmap_near_ties.insert(i);
        } else {
            classes.zmap_unproven += 1;
        }
    }

    for i in 0..region.cpu_zmap.len() {
        let samples = i * spp..(i + 1) * spp;
        let deltas: Vec<i32> = region.gpu[samples.clone()]
            .iter()
            .zip(&region.cpu[samples.clone()])
            .map(|(&g, &c)| (i32::from(g) - i32::from(c)).abs())
            .collect();
        let pixel_worst_delta = deltas.iter().copied().max().unwrap_or(0);
        if pixel_worst_delta <= 1 {
            continue;
        }
        let pixel = plane_pixel(i);

        let mut explaining_level = None;
        if zmap_near_ties.contains(&i) {
            println!(
                "pixel {pixel} level 0: cpu_zmap={} gpu_zmap={} reachable_near_tie=true",
                region.cpu_zmap[i], region.gpu_zmap[i]
            );
            explaining_level = Some(0);
        }
        // A tight CPU margin at a coarser level means the selection there is
        // unstable under the warp's ±1 LSB tolerance, so a float-reassociation
        // difference at that level can explain a delta the level-0 Z-Map
        // never showed.
        if explaining_level.is_none() {
            for level in 1..levels {
                let lp = level_pixel(pixel, width, level);
                let scores = level_scores_cached(&mut level_scores, planes, level);
                let (recorded_winner, disputed_winner) = top_two_frames(scores, lp.mapped_pixel);
                let (found, best, runner_up) =
                    near_tie_status(planes, scores, lp, recorded_winner, disputed_winner);
                println!(
                    "pixel {pixel} level {level}: cpu winner={recorded_winner} \
                     runner_up={disputed_winner} margin={} reachable_near_tie={found}",
                    best - runner_up
                );
                if found {
                    explaining_level = Some(level);
                    break;
                }
            }
        }

        let class = match explaining_level {
            Some(level) => &mut classes.near_tie[level as usize],
            None => {
                // No level flips here, so the recorded winner is the one
                // relevant frame.
                let winner = region.cpu_zmap[i] as usize;
                let baseline = &region.cpu[samples];
                let (found, reach) = warp_noise_propagation_reachable(
                    planes,
                    winner,
                    pixel,
                    baseline,
                    pixel_worst_delta,
                );
                println!(
                    "pixel {pixel}: warp-noise-propagation probe (winner frame {winner}) observed \
                     delta={pixel_worst_delta} reachable_delta={reach} explained={found}"
                );
                if found {
                    &mut classes.warp_noise_single
                } else {
                    let level0_scores = level_scores_cached(&mut level_scores, planes, 0);
                    let runner_up = runner_up_frame(level0_scores, pixel, winner);
                    let (combined_found, combined_reach, mechanism) = combined_warp_noise_reachable(
                        planes,
                        WinnerRunnerUp { winner, runner_up },
                        pixel,
                        baseline,
                        pixel_worst_delta,
                    );
                    println!(
                        "pixel {pixel}: combined two-source warp-noise probe (winner frame \
                         {winner}, runner-up frame {runner_up}) observed delta={pixel_worst_delta} \
                         reachable_delta={combined_reach} mechanism={mechanism:?} \
                         explained={combined_found}"
                    );
                    let reproduced = region.from_gpu_warp.is_some_and(|fused| {
                        region.gpu[i * spp..(i + 1) * spp]
                            .iter()
                            .zip(&fused[i * spp..(i + 1) * spp])
                            .all(|(&g, &f)| g.abs_diff(f) <= 1)
                    });
                    if combined_found {
                        &mut classes.warp_noise_two_source
                    } else if reproduced {
                        &mut classes.gpu_warp_samples
                    } else {
                        &mut classes.unexplained
                    }
                }
            }
        };
        class.count(&deltas, i * spp);
    }
    classes
}

/// The one whole-pipeline CPU/GPU comparison over the whole canvas: every
/// differing Z-Map pixel is a reachable near-tie, and every composite pixel
/// more than 1 LSB apart is a near-tie or warp noise
/// ([`classify_composite_divergence`]). Returns the GPU Z-Map.
fn assert_gpu_matches_cpu_stack(label: &str, transforms: Vec<Transform>) -> Vec<u16> {
    let stack = open_stack();
    let (width, height) = stack.dimensions();
    let spp = stack.header(0).samples_per_pixel;
    let frame_count = stack.len();

    let stack_ctx = StackContext::new(frame_count, width, height, spp);
    let cpu = run_cpu(
        &format!("{label}_composite"),
        &stack,
        stack_ctx,
        512,
        transforms.clone(),
    );
    let Some(gpu) = run_gpu(
        &format!("{label}_composite"),
        &stack,
        stack_ctx,
        512,
        transforms.clone(),
    ) else {
        return Vec::new();
    };

    let (cpu_samples, cw, ch, cspp) = read_composite(&cpu.composite_path);
    let (gpu_samples, gw, gh, gspp) = read_composite(&gpu.composite_path);
    assert_eq!((cw, ch, cspp), (gw, gh, gspp), "geometry must match");

    let cpu_zmap = read_zmap(&cpu.zmap_path);
    let gpu_zmap = read_zmap(&gpu.zmap_path);
    assert_eq!(cpu_zmap.len(), gpu_zmap.len());

    let canvas = Rect::new(0, 0, width, height);
    let reader = WarpingReader::new(&stack, (width, height), spp, transforms);
    let planes = WarpedPlanes::read(&reader, frame_count, canvas, cspp, LEVELS);
    let classes = classify_composite_divergence(
        &planes,
        &ComparedRegion {
            rect: canvas,
            cpu: &cpu_samples,
            gpu: &gpu_samples,
            cpu_zmap: &cpu_zmap,
            gpu_zmap: &gpu_zmap,
            from_gpu_warp: None,
        },
    );
    println!("whole-pipeline composite parity: {classes}");
    assert_eq!(
        classes.zmap_unproven, 0,
        "{label}: Z-Map pixels differ where no ±1 LSB perturbation on any contributing frame \
         reaches the flip"
    );
    let unexplained = classes.unexplained;
    assert!(
        unexplained.worst <= 1,
        "whole-pipeline composite parity exceeded 1 LSB at a pixel that is neither a proven \
         near-tie nor explained by warp-noise propagation: worst={} at index {}",
        unexplained.worst,
        unexplained.worst_at
    );
    gpu_zmap
}

/// A translation of frame 3 by `(-12.5, 0)` leaves a wide uncovered band at
/// its right edge, and the similarity leaves thin uncovered rims; in both
/// the GPU stack matches the CPU stack and never names a frame at a pixel
/// that frame's warp does not cover.
#[test]
fn gpu_stack_matches_cpu_stack_with_uncovered_borders() {
    if focusforge_gpu::device::shared_device_or_skip().is_none() {
        return;
    }
    let stack = open_stack();
    let (width, height) = stack.dimensions();
    let spp = stack.header(0).samples_per_pixel;
    let frame_count = stack.len();
    let mut shifted = vec![Transform::identity(); frame_count];
    shifted[3] = Transform::translation(-12.5, 0.0);
    for (label, transforms) in [
        ("uncovered_translation", shifted),
        ("uncovered_similarity", non_identity_transforms(frame_count)),
    ] {
        let zmap = assert_gpu_matches_cpu_stack(label, transforms.clone());
        let reader = WarpingReader::new(&stack, (width, height), spp, transforms);
        let canvas = Rect::new(0, 0, width, height);
        let mut scratch = vec![0u16; (width * height * spp) as usize];
        let mut uncovered_pixels = 0usize;
        for frame in 0..frame_count {
            let Some(covered) = reader
                .read(
                    ReadReq::plain(frame, canvas).covered(),
                    ReadBuf::U16(&mut scratch),
                )
                .expect("read coverage")
            else {
                continue;
            };
            uncovered_pixels += covered.iter().filter(|&&c| !c).count();
            let named = zmap
                .iter()
                .zip(&covered)
                .filter(|&(&z, &c)| usize::from(z) == frame && !c)
                .count();
            assert_eq!(
                named, 0,
                "{label}: the GPU Z-Map names frame {frame} at {named} pixel(s) its warp does \
                 not cover"
            );
        }
        assert!(
            uncovered_pixels > 0,
            "{label}: the transforms must leave pixels uncovered"
        );
        println!("{label}: {uncovered_pixels} uncovered frame pixels, none named by the Z-Map");
    }
}

const CONE_LEVELS: u32 = 3;

/// `(label, read rect, cone, transforms)`: a tile inside the frame, one at the
/// top-left corner whose shift leaves an uncovered rim, one at the
/// bottom-right corner whose cone touches the frame edges, each with a frame
/// whose footprint lies outside the frame. Whole-pixel shifts, which both
/// warps reproduce bit for bit, so the fused tiles differ only by the
/// fusion's own parity.
fn cone_tiles() -> [(&'static str, Rect, Rect, Vec<Transform>); 3] {
    let transforms = |first: (f64, f64), second: (f64, f64)| {
        vec![
            Transform::identity(),
            Transform::translation(first.0, first.1),
            Transform::translation(second.0, second.1),
            Transform::translation(2000.0, 0.0),
        ]
    };
    [
        (
            "interior",
            Rect::new(96, 96, 200, 200),
            Rect::new(112, 112, 168, 168),
            transforms((3.0, -2.0), (-5.0, 4.0)),
        ),
        (
            "top-left corner",
            Rect::new(0, 0, 200, 168),
            Rect::new(0, 0, 184, 152),
            transforms((-6.0, -4.0), (2.0, 3.0)),
        ),
        (
            "bottom-right corner",
            Rect::new(312, 344, 200, 168),
            Rect::new(320, 352, 192, 160),
            transforms((12.0, 3.0), (-4.0, -2.0)),
        ),
    ]
}

/// A warp-and-fuse tile whose frames are warped over a cone inside the read
/// rect equals the CPU twin (`Laplacian` over a `WarpingReader` context that
/// warps the same cone) for `u16` and `f32` frames, including cones that touch
/// the frame edge, frames with uncovered borders and a frame wholly outside.
#[test]
fn gpu_cone_warp_matches_cpu_twin() {
    if focusforge_gpu::device::shared_device_or_skip().is_none() {
        return;
    }
    let backend = gpu_backend().expect("gpu backend");
    let stack = open_stack();
    let reader_f32 = MantisF32::open(30_000.0);
    let (width, height) = stack.dimensions();
    let spp = stack.header(0).samples_per_pixel;
    let cfg = levels_cfg(CONE_LEVELS);
    let samples = |rect: Rect| rect.width as usize * rect.height as usize * spp as usize;

    for (label, rect, cone, transforms) in cone_tiles() {
        let frame = (width, height);

        let warping = WarpingReader::new(&stack, frame, spp, transforms.clone());
        let ctx = TileCtx::on_demand(rect, transforms.len(), spp, &warping).warp_within(cone);
        let cpu = Laplacian.fuse(&ctx, &cfg).expect("cpu fuse");
        let gpu = backend
            .warp_fuse_tile(
                &stack,
                frame,
                &TransformSlots::from(transforms.as_slice()),
                rect,
                cone,
                spp,
                FuseMethod::Laplacian {
                    levels: CONE_LEVELS,
                    range_projection: None,
                },
            )
            .expect("gpu fuse");
        let frames: Vec<Vec<u16>> = (0..transforms.len())
            .map(|f| {
                let mut out = vec![0u16; samples(rect)];
                let req = ReadReq::plain(f, rect).warp_within(cone);
                warping.read(req, ReadBuf::U16(&mut out)).expect("read");
                out
            })
            .collect();
        let frames: Vec<&[u16]> = frames.iter().map(Vec::as_slice).collect();
        assert_matches_cpu_outside_near_ties(
            &format!("{label} u16"),
            &cpu,
            &gpu,
            &frames,
            rect,
            spp,
            CONE_LEVELS,
        );
        let whole = backend
            .warp_fuse_tile(
                &stack,
                frame,
                &TransformSlots::from(transforms.as_slice()),
                rect,
                rect,
                spp,
                FuseMethod::Laplacian {
                    levels: CONE_LEVELS,
                    range_projection: None,
                },
            )
            .expect("gpu fuse of the whole rect");
        assert_ne!(
            gpu.tile.samples, whole.tile.samples,
            "{label}: the ring is not warped"
        );

        let warping = WarpingReader::new(&reader_f32, frame, spp, transforms.clone());
        let ctx = TileCtx::on_demand(rect, transforms.len(), spp, &warping).warp_within(cone);
        let cpu = Laplacian.fuse_f32(&ctx, &cfg).expect("cpu f32 fuse");
        let gpu = backend
            .warp_fuse_tile_f32(
                &reader_f32,
                frame,
                &TransformSlots::from(transforms.as_slice()),
                rect,
                cone,
                spp,
                FuseMethod::Laplacian {
                    levels: CONE_LEVELS,
                    range_projection: None,
                },
            )
            .expect("gpu f32 fuse");
        let frames: Vec<Vec<f32>> = (0..transforms.len())
            .map(|f| {
                let mut out = vec![0f32; samples(rect)];
                let req = ReadReq::plain(f, rect).warp_within(cone);
                warping.read(req, ReadBuf::F32(&mut out)).expect("read");
                out
            })
            .collect();
        let frames: Vec<&[f32]> = frames.iter().map(Vec::as_slice).collect();
        assert_matches_cpu_outside_near_ties(
            &format!("{label} f32"),
            &cpu,
            &gpu,
            &frames,
            rect,
            spp,
            CONE_LEVELS,
        );
    }
}

#[test]
fn warp_to_fusion_never_reads_back() {
    let Some(_shared) = focusforge_gpu::device::shared_device_or_skip() else {
        return;
    };
    let backend = gpu_backend().expect("gpu backend");
    let stack = open_stack();
    let (width, height) = stack.dimensions();
    let spp = stack.header(0).samples_per_pixel;
    let frame_count = stack.len();

    // Every one of the 8 frames is genuinely warped (no identity
    // short-circuit anywhere), so a per-frame readback would show up as 8
    // extra reads on top of the 1-readback fusion tail -- 9 total.
    let t = Transform::similarity(1.02, 0.03, 1.5, -1.0);
    let transforms = vec![t; frame_count];
    let rect = Rect::new(128, 128, 200, 200);

    let before = readback_count();
    let _out = backend
        .warp_fuse_tile(
            &stack,
            (width, height),
            &TransformSlots::from(transforms.as_slice()),
            rect,
            rect,
            spp,
            FuseMethod::Laplacian {
                levels: 3,
                range_projection: None,
            },
        )
        .expect("warp_fuse_tile must succeed");
    let after = readback_count();

    assert_eq!(
        after - before,
        1,
        "an 8-frame warped tile must cost exactly 1 readback (composite + Z-Map together), not one per frame"
    );
}

/// CPU-only self-check of [`warp_noise_propagation_reachable`] (no GPU
/// device). Pixel 68615 (x=7, y=134, the fixture's left edge) is a known
/// boundary residual; its CPU Z-Map winner is deterministic, so the pixel
/// and its winning frame reproduce without a GPU.
#[test]
fn warp_noise_propagation_reachable_bounds_a_boundary_pixel() {
    let stack = open_stack();
    let (width, height) = stack.dimensions();
    let spp = stack.header(0).samples_per_pixel;
    let frame_count = stack.len();
    let transforms = non_identity_transforms(frame_count);

    let stack_ctx = StackContext::new(frame_count, width, height, spp);
    let cpu = run_cpu(
        "warp_noise_unit",
        &stack,
        stack_ctx,
        512,
        transforms.clone(),
    );
    let (cpu_samples, _, _, cspp) = read_composite(&cpu.composite_path);
    let cpu_zmap = read_zmap(&cpu.zmap_path);

    let reader = WarpingReader::new(&stack, (width, height), spp, transforms);
    let planes = WarpedPlanes::read(
        &reader,
        frame_count,
        Rect::new(0, 0, width, height),
        cspp,
        LEVELS,
    );

    let pixel = 68615usize;
    let winner = cpu_zmap[pixel] as usize;
    let spp_usize = cspp as usize;
    let baseline: Vec<u16> = (0..spp_usize)
        .map(|c| cpu_samples[pixel * spp_usize + c])
        .collect();

    // A 1 LSB observed delta must always be reachable: a real ±1 LSB
    // perturbation of the winner's own raw sample, propagated through the
    // real `Laplacian::fuse` reconstruction, moves the composite by at
    // least 1 LSB at a boundary pixel -- that is the whole mechanism this
    // check exists to recognise.
    let (small_found, small_reach) =
        warp_noise_propagation_reachable(&planes, winner, pixel, &baseline, 1);
    assert!(
        small_found,
        "a 1 LSB observed delta must be reachable (reached {small_reach})"
    );

    // An implausibly large observed delta must never be reachable from a
    // single ±1 LSB sample perturbation -- this is the bound that keeps the
    // mechanism from silently explaining away a real correctness bug.
    let (large_found, large_reach) =
        warp_noise_propagation_reachable(&planes, winner, pixel, &baseline, 60000);
    assert!(
        !large_found,
        "a 60000 LSB observed delta must not be reachable from a single ±1 LSB perturbation \
         (reached {large_reach})"
    );
}

/// A pixel no near-tie and no ±1 LSB probe explains counts as the GPU warp's
/// own samples only where the CPU fuse of those samples reproduces the GPU
/// value; anywhere else it stays unexplained.
#[test]
fn gpu_warp_samples_explain_only_the_pixels_they_reproduce() {
    const SIDE: u32 = 64;
    let pixels = (SIDE * SIDE) as usize;
    // A textured frame against a flat one: no selection is near a tie.
    let textured = (0..pixels)
        .map(|p| 1000 + (p * 2654435761 % 40000) as u16)
        .collect();
    let planes = WarpedPlanes {
        geom: CanvasGeom {
            width: SIDE,
            height: SIDE,
            spp: 1,
        },
        rect: Rect::new(0, 0, SIDE, SIDE),
        levels: 2,
        frames: vec![textured, vec![20000; pixels]],
        coverage: vec![None, None],
    };
    let cpu = vec![30000u16; pixels];
    let zmap = vec![0u16; pixels];
    let (reproduced, other) = (20 * SIDE as usize + 20, 40 * SIDE as usize + 40);
    let mut gpu = cpu.clone();
    gpu[reproduced] += 30000;
    gpu[other] += 30000;
    let mut from_gpu_warp = cpu.clone();
    from_gpu_warp[reproduced] = gpu[reproduced] - 1;

    let classes = classify_composite_divergence(
        &planes,
        &ComparedRegion {
            rect: planes.rect,
            cpu: &cpu,
            gpu: &gpu,
            cpu_zmap: &zmap,
            gpu_zmap: &zmap,
            from_gpu_warp: Some(&from_gpu_warp),
        },
    );
    assert_eq!(classes.gpu_warp_samples.pixels, 1, "{classes}");
    assert_eq!(classes.unexplained.pixels, 1, "{classes}");
    assert_eq!(classes.unexplained.worst_at, other, "{classes}");
}

/// The near-tie and warp-noise probes rebuild one pixel at a time; each
/// rebuild equals the whole-canvas fuse with every frame's coverage, at the
/// corners, an edge pixel off the decimation grid, an uncovered rim and the
/// centre, and each probe score equals the whole-canvas score at every level.
#[test]
fn pixel_rebuild_matches_the_whole_canvas_fuse() {
    let stack = open_stack();
    let (width, height) = stack.dimensions();
    let spp = stack.header(0).samples_per_pixel;
    let frame_count = stack.len();
    let reader = WarpingReader::new(
        &stack,
        (width, height),
        spp,
        non_identity_transforms(frame_count),
    );
    let rect = Rect::new(0, 0, width, height);
    let planes = WarpedPlanes::read(&reader, frame_count, rect, spp, LEVELS);
    let mut coverage = Vec::new();
    let tiles: Vec<Tile> = (0..frame_count)
        .map(|frame| {
            let mut samples = vec![0u16; (width * height * spp) as usize];
            coverage.push(
                reader
                    .read(
                        ReadReq::plain(frame, rect).covered(),
                        ReadBuf::U16(&mut samples),
                    )
                    .expect("read warped frame with coverage"),
            );
            Tile {
                rect,
                samples_per_pixel: spp,
                samples,
            }
        })
        .collect();
    let whole = Laplacian
        .fuse(
            &TileCtx::new(rect, &tiles).with_coverage(&coverage),
            &laplacian_cfg(),
        )
        .expect("whole-canvas fuse");

    let at = |x: u32, y: u32| (y * width + x) as usize;
    let pixels = [
        at(0, 0),
        at(width - 1, 0),
        at(width - 1, height - 1),
        at(width - 3, 301),
        at(7, 134),
        at(width / 2, height / 2),
    ];
    let spp_usize = spp as usize;
    for pixel in pixels {
        let rebuilt = rebuild_composite_pixel_with_perturbations(&planes, &[], pixel);
        assert_eq!(
            rebuilt,
            whole.tile.samples[pixel * spp_usize..(pixel + 1) * spp_usize],
            "composite at pixel {pixel}"
        );
        for level in 0..LEVELS {
            let lp = level_pixel(pixel, width, level);
            let whole_scores = whole_canvas_level_scores(&planes, level);
            for frame in [0, frame_count - 1] {
                let probed = score_from_samples(&planes, frame, lp, &[]);
                assert_eq!(
                    probed, whole_scores[frame][lp.mapped_pixel],
                    "frame {frame} score at pixel {pixel}, level {level}"
                );
            }
        }
    }
}

/// On a 1500 x 1600 canvas the size a run derives (two threads, the device's
/// cap and budget) fuses on the GPU to the bytes of the 704 px run, composite
/// and Z-Map, with identity and with warped transforms. With identity
/// transforms the GPU result is also within 1 LSB of the CPU twin; with warped
/// transforms the CPU twin's composite and Z-Map are byte-identical at 704 px
/// and at the derived size, and the GPU-to-CPU gap is only printed.
#[test]
fn derived_tile_size_gpu_matches_704_and_the_cpu_twin() {
    if focusforge_gpu::device::shared_device_or_skip().is_none() {
        return;
    }
    let backend = gpu_backend().expect("gpu backend");
    let frames = repeating_mantis(&[0, 2, 4, 5], 1500, 1600);
    let (width, height) = (frames.width, frames.height);
    let stack_ctx = StackContext::new(frames.frames.len(), width, height, frames.spp);
    let options = laplacian_options(scratch_base("derived_size"));
    let derived = derived_tile_size(&options, &frames, (width, height), frames.spp, backend);
    assert!(derived > 704, "derived {derived} px does not exceed 704");

    for (name, transforms) in [
        ("identity", vec![Transform::identity(); frames.frames.len()]),
        ("warped", non_identity_transforms(frames.frames.len())),
    ] {
        let gpu = |tile_size: u32| {
            run_gpu(
                &format!("derived_{name}_{tile_size}"),
                &frames,
                stack_ctx,
                tile_size,
                transforms.clone(),
            )
            .expect("an adapter is present")
        };
        let (base, larger) = (gpu(704), gpu(derived));
        let (base_samples, ..) = read_composite(&base.composite_path);
        let (larger_samples, ..) = read_composite(&larger.composite_path);
        assert!(
            base_samples == larger_samples,
            "{name}: composites differ at {derived} px"
        );
        assert!(
            read_zmap(&base.zmap_path) == read_zmap(&larger.zmap_path),
            "{name}: Z-Maps differ at {derived} px"
        );

        let cpu = run_cpu(
            &format!("derived_{name}_{derived}"),
            &frames,
            stack_ctx,
            derived,
            transforms.clone(),
        );
        let (cpu_samples, ..) = read_composite(&cpu.composite_path);
        let (worst, at) = worst_delta(&larger_samples, &cpu_samples);
        println!("{name}: {derived} px GPU against the CPU twin: worst |delta|={worst} at {at}");
        if name == "identity" {
            assert!(
                worst <= 1,
                "{name}: GPU differs from the CPU twin by {worst} at {at}"
            );
        } else {
            // Warped sources leave near-tied pixels where the two paths pick
            // different frames (`assert_gpu_matches_cpu_stack` proves them on
            // the fixture); the gap must not move with the tile size.
            let cpu_base = run_cpu(
                &format!("derived_{name}_704"),
                &frames,
                stack_ctx,
                704,
                transforms.clone(),
            );
            let (cpu_base_samples, ..) = read_composite(&cpu_base.composite_path);
            assert!(
                cpu_base_samples == cpu_samples,
                "{name}: CPU twin differs between 704 and {derived} px"
            );
            assert!(
                read_zmap(&cpu_base.zmap_path) == read_zmap(&cpu.zmap_path),
                "{name}: CPU twin Z-Maps differ between 704 and {derived} px"
            );
        }
    }
}

/// A synthetic reader of one sample format whose frames differ per pixel,
/// recording whether each read found the buffer it was handed non-zero.
struct ProbeReader {
    format: SampleFormat,
    spp: u32,
    stale_on_entry: std::sync::Mutex<Vec<bool>>,
}

impl ProbeReader {
    fn new(format: SampleFormat, spp: u32) -> Self {
        Self {
            format,
            spp,
            stale_on_entry: std::sync::Mutex::new(Vec::new()),
        }
    }

    fn sample(&self, frame: usize, rect: Rect, index: usize) -> u32 {
        let pixel = index / self.spp as usize;
        let x = rect.x + (pixel % rect.width as usize) as u32;
        let y = rect.y + (pixel / rect.width as usize) as u32;
        let hash = (x * 73 + y * 151 + frame as u32 * 389 + (index as u32 % self.spp) * 17)
            .wrapping_mul(2654435761);
        1000 + (hash >> 20) % 50_000
    }

    fn entered(&self, stale: bool) {
        self.stale_on_entry
            .lock()
            .expect("no probe panicked")
            .push(stale);
    }

    fn stale_reads(&self) -> Vec<bool> {
        self.stale_on_entry
            .lock()
            .expect("no probe panicked")
            .clone()
    }
}

impl TileReader for ProbeReader {
    fn read_plain(&self, frame: usize, rect: Rect, out: &mut [u16]) -> Result<(), AlgorithmError> {
        self.entered(out.iter().any(|&sample| sample != 0));
        for (index, sample) in out.iter_mut().enumerate() {
            *sample = self.sample(frame, rect, index) as u16;
        }
        Ok(())
    }

    fn sample_format(&self) -> SampleFormat {
        self.format
    }

    fn read_plain_f32(
        &self,
        frame: usize,
        rect: Rect,
        out: &mut [f32],
    ) -> Result<(), AlgorithmError> {
        self.entered(out.iter().any(|&sample| sample != 0.0));
        for (index, sample) in out.iter_mut().enumerate() {
            *sample = self.sample(frame, rect, index) as f32;
        }
        Ok(())
    }
}

const PROBE_FRAME: (u32, u32) = (48, 40);
const PROBE_RECT: Rect = Rect::new(5, 3, 21, 17);

fn accounting() -> focusforge_core::timing::TimingSnapshot {
    timing_snapshot().expect("accounting is enabled")
}

/// `(readback submissions, readback bytes)` that `run` adds.
fn readbacks_of(run: impl FnOnce()) -> (u64, u64) {
    let (reads, bytes) = (readback_count(), accounting().readback_bytes);
    run();
    (
        readback_count() - reads,
        accounting().readback_bytes - bytes,
    )
}

#[test]
fn fuse_tail_reads_back_once_per_tile() {
    let Some(shared) = focusforge_gpu::device::shared_device_or_skip() else {
        return;
    };
    enable_trace_accounting();
    let warp_pipelines = WarpPipelines::new();
    let fuse_pipelines = FusionPipelines::new();
    let pixels = u64::from(PROBE_RECT.width * PROBE_RECT.height);
    let frames = 3;

    for spp in [1u32, 3] {
        let samples = (pixels * u64::from(spp)) as usize;
        assert_eq!(samples % 2, 1, "an odd read-rect sample count");
        let winners = 8 * pixels;
        for (what, transform) in [
            ("identity", Transform::identity()),
            ("warped", Transform::translation(1.5, -0.5)),
        ] {
            let transforms = vec![transform; frames];
            let reader = ProbeReader::new(SampleFormat::U16, spp);
            let (reads, bytes) = readbacks_of(|| {
                let tile = warp_fuse_tile_gpu::<u16>(
                    shared,
                    &warp_pipelines,
                    &fuse_pipelines,
                    &reader,
                    PROBE_FRAME,
                    &TransformSlots::from(transforms.as_slice()),
                    PROBE_RECT,
                    PROBE_RECT,
                    spp,
                    FuseMethod::Laplacian {
                        levels: 2,
                        range_projection: None,
                    },
                    false,
                    0,
                )
                .expect("u16 tile");
                assert_eq!(tile.zmap.len() as u64, pixels);
            });
            let label = format!("{what} u16 spp {spp}");
            assert_eq!(reads, 1, "{label}: one readback per tile");
            assert_eq!(
                bytes,
                packed_len(samples) as u64 + winners,
                "{label}: the packed composite plus 8 bytes per pixel"
            );

            let reader = ProbeReader::new(SampleFormat::F32, spp);
            let (reads, bytes) = readbacks_of(|| {
                let tile = warp_fuse_tile_gpu::<f32>(
                    shared,
                    &warp_pipelines,
                    &fuse_pipelines,
                    &reader,
                    PROBE_FRAME,
                    &TransformSlots::from(transforms.as_slice()),
                    PROBE_RECT,
                    PROBE_RECT,
                    spp,
                    FuseMethod::Laplacian {
                        levels: 2,
                        range_projection: None,
                    },
                    false,
                    0,
                )
                .expect("f32 tile");
                assert_eq!(tile.zmap.len() as u64, pixels);
            });
            let label = format!("{what} f32 spp {spp}");
            assert_eq!(reads, 1, "{label}: one readback per tile");
            assert_eq!(
                bytes,
                4 * samples as u64 + winners,
                "{label}: the f32 composite plus 8 bytes per pixel"
            );
        }

        let reader = ProbeReader::new(SampleFormat::U16, spp);
        let (reads, bytes) = readbacks_of(|| {
            fuse_tile_gpu(
                shared,
                &reader,
                &fuse_pipelines,
                frames,
                PROBE_RECT,
                spp,
                2,
                &[],
            )
            .expect("fuse_tile_gpu");
        });
        assert_eq!(reads, 1, "fuse_tile_gpu spp {spp}: one readback per tile");
        assert_eq!(bytes, packed_len(samples) as u64 + winners);
    }
}

#[test]
fn tile_frames_reuse_one_host_read_buffer() {
    let Some(shared) = focusforge_gpu::device::shared_device_or_skip() else {
        return;
    };
    let warp_pipelines = WarpPipelines::new();
    let fuse_pipelines = FusionPipelines::new();
    let frames = 3;
    let identity = vec![Transform::identity(); frames];

    let u16_identity = ProbeReader::new(SampleFormat::U16, 3);
    warp_fuse_tile_gpu::<u16>(
        shared,
        &warp_pipelines,
        &fuse_pipelines,
        &u16_identity,
        PROBE_FRAME,
        &TransformSlots::from(identity.as_slice()),
        PROBE_RECT,
        PROBE_RECT,
        3,
        FuseMethod::Laplacian {
            levels: 2,
            range_projection: None,
        },
        false,
        0,
    )
    .expect("identity u16 tile");
    let f32_identity = ProbeReader::new(SampleFormat::F32, 3);
    warp_fuse_tile_gpu::<f32>(
        shared,
        &warp_pipelines,
        &fuse_pipelines,
        &f32_identity,
        PROBE_FRAME,
        &TransformSlots::from(identity.as_slice()),
        PROBE_RECT,
        PROBE_RECT,
        3,
        FuseMethod::Laplacian {
            levels: 2,
            range_projection: None,
        },
        false,
        0,
    )
    .expect("identity f32 tile");
    let direct = ProbeReader::new(SampleFormat::U16, 3);
    fuse_tile_gpu(
        shared,
        &direct,
        &fuse_pipelines,
        frames,
        PROBE_RECT,
        3,
        2,
        &[],
    )
    .expect("fuse_tile_gpu");

    for (path, reader) in [
        ("identity u16", &u16_identity),
        ("identity f32", &f32_identity),
        ("fuse_tile_gpu", &direct),
    ] {
        assert_eq!(
            reader.stale_reads(),
            [false, true, true],
            "{path}: frame 0 gets a fresh buffer, later frames the previous frame's samples"
        );
    }
}

/// `rect` of a `width`-wide row-major buffer of `spp` samples per pixel.
fn crop_samples<T: Copy>(samples: &[T], width: u32, spp: u32, rect: Rect) -> Vec<T> {
    let spp = spp as usize;
    let row = rect.width as usize * spp;
    (rect.y..rect.y + rect.height)
        .flat_map(|y| {
            let start = (y as usize * width as usize + rect.x as usize) * spp;
            samples[start..start + row].iter().copied()
        })
        .collect()
}

/// The worst `|a - b|` and the number of samples more than 1 apart.
fn delta_figure(a: &[u16], b: &[u16]) -> (i32, usize) {
    let over = a
        .iter()
        .zip(b)
        .filter(|&(&x, &y)| (i32::from(x) - i32::from(y)).abs() > 1)
        .count();
    (worst_delta(a, b).0, over)
}

/// Per level, the GPU score kernel against `score_plane` on the same CPU
/// pyramid level of every frame: the largest relative gap, and the pixels
/// whose winning frame differs.
fn score_figures(
    shared: &focusforge_gpu::device::SharedDevice,
    pipelines: &FusionPipelines,
    planes: &WarpedPlanes,
) -> Vec<(f32, usize)> {
    let CanvasGeom { width, height, spp } = planes.geom;
    let (device, queue) = (shared.device(), shared.queue());
    let pyramids: Vec<_> = planes
        .frames
        .iter()
        .map(|samples| {
            pyramid::build(samples, width, height, spp, planes.levels).expect("build pyramid")
        })
        .collect();
    (0..planes.levels)
        .map(|level| {
            let radius = score_radius(planes.levels, level);
            let (cpu, gpu): (Vec<Vec<f32>>, Vec<Vec<f32>>) = pyramids
                .iter()
                .map(|pyr| {
                    let plane = &pyr.levels()[level as usize];
                    let cpu = score_plane(plane, radius);
                    let buffer = upload_f32(device, queue, plane.data());
                    let mut batch = TileBatch::new(device, queue);
                    let scores = select::score(
                        &mut batch,
                        pipelines,
                        &buffer,
                        plane.width(),
                        plane.height(),
                        plane.samples_per_pixel(),
                        radius,
                    );
                    batch.submit();
                    let gpu = download_f32(device, queue, &scores, cpu.len())
                        .expect("download the GPU scores");
                    (cpu, gpu)
                })
                .unzip();
            let gap = cpu
                .iter()
                .zip(&gpu)
                .flat_map(|(c, g)| c.iter().zip(g))
                .map(|(&c, &g)| (g - c).abs() / c.max(f32::MIN_POSITIVE))
                .fold(0.0f32, f32::max);
            let flips = (0..cpu[0].len())
                .filter(|&pixel| top_two_frames(&cpu, pixel).0 != top_two_frames(&gpu, pixel).0)
                .count();
            (gap, flips)
        })
        .collect()
}

/// The crops of `path`, one `x y w h` line each, in composite coordinates.
fn parse_crops(path: &Path) -> Vec<Rect> {
    std::fs::read_to_string(path)
        .expect("read the crop list")
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            let v: Vec<u32> = line
                .split_whitespace()
                .map(|n| n.parse().expect("a crop is four integers: x y w h"))
                .collect();
            assert_eq!(v.len(), 4, "a crop is four integers: x y w h, got {line:?}");
            Rect::new(v[0], v[1], v[2], v[3])
        })
        .collect()
}

fn write_crop_tiff(path: &Path, rect: Rect, spp: u32, samples: &[u16]) {
    let mut writer = StripWriter::create(
        path,
        StripSpec {
            width: rect.width,
            height: rect.height,
            samples_per_pixel: spp,
            bits_per_sample: 16,
            compression: StripCompression::None,
            description: None,
            metadata: Default::default(),
        },
    )
    .expect("create the crop image");
    let bytes: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
    writer.write_rows(&bytes).expect("write the crop rows");
    writer.finish().expect("finish the crop image");
}

/// On crops of a CPU and a GPU run of the reference stack, both legs
/// reproduce their exports and every pixel more than 1 LSB apart is
/// classified. `FOCUSFORGE_PARITY_DIR` holds `cpu.ffp`, both exports with
/// their Z-Maps and `crops.txt` (`x y w h` per line, composite coordinates).
#[test]
#[ignore = "reads the 16 GB reference stack"]
fn reference_stack_crop_divergence_is_classified() {
    if core_common::reference_stack_dir().is_none() {
        return;
    }
    let Some(dir) = std::env::var_os("FOCUSFORGE_PARITY_DIR").map(PathBuf::from) else {
        println!("skip: FOCUSFORGE_PARITY_DIR is not set");
        return;
    };
    let shared = focusforge_gpu::device::shared_device_or_skip().expect("a usable GPU adapter");

    let project = Project::open(&dir.join("cpu.ffp")).expect("open cpu.ffp");
    let head = project.checkpoint();
    let fuse = project
        .fuse_record(&head.id)
        .expect("the head checkpoint has a fuse");
    let levels = head
        .params
        .get("levels")
        .and_then(ParamValue::as_i64)
        .expect("the project records its levels") as u32;
    let sources: Vec<PathBuf> = fuse
        .sources
        .iter()
        .map(|s| project.source_path(s))
        .collect();
    let stack = TiffStack::open_files(&sources).expect("open the source frames");
    let frame = stack.dimensions();
    let spp = stack.header(0).samples_per_pixel;
    let frame_count = stack.len();
    let registration = &fuse.registration;
    let gained = GainReader::new(&stack, registration.gains());
    let transforms = registration.transforms(frame_count);
    let warping = WarpingReader::new(&gained, frame, spp, transforms.clone());
    let (origin_x, origin_y) = registration.origin();
    let warp_pipelines = WarpPipelines::new();
    let fuse_pipelines = FusionPipelines::new();
    let out_dir = dir.join("crops");
    std::fs::create_dir_all(&out_dir).expect("create the crop image directory");

    let export = |name: &str, rect: Rect| -> Vec<u16> {
        let path = dir.join(name);
        TiffStack::open_files(std::slice::from_ref(&path))
            .expect("open the export")
            .read_tile(0, rect)
            .expect("read the export crop")
            .samples
    };
    let export_zmap = |name: &str, rect: Rect| -> Vec<u16> {
        let mut out = vec![0u16; (rect.width * rect.height) as usize];
        ZMapReader::open(&dir.join(name))
            .expect("open the Z-Map")
            .read_tile_into(rect, &mut out)
            .expect("read the Z-Map crop");
        out
    };

    let mut not_reproduced = Vec::new();
    let mut unexplained = 0usize;
    for (n, crop) in parse_crops(&dir.join("crops.txt")).into_iter().enumerate() {
        // The run plans tiles on the frame grid; a read rect grown by the
        // reach, with its origin on the `2^levels` grid, fuses the crop's
        // pixels as the run did.
        let (x, y) = (crop.x + origin_x, crop.y + origin_y);
        let (read_x, read_width) = grid_span(x, crop.width, frame.0, levels);
        let (read_y, read_height) = grid_span(y, crop.height, frame.1, levels);
        let read = Rect::new(read_x, read_y, read_width, read_height);
        let inner = Rect {
            x: x - read_x,
            y: y - read_y,
            ..crop
        };
        let planes = WarpedPlanes::read(&warping, frame_count, read, spp, levels);
        let cut = |samples: &[u16], spp: u32| crop_samples(samples, read.width, spp, inner);

        // A: CPU warp, CPU fuse. B: CPU warp, GPU fuse. C: GPU warp, GPU fuse.
        let tiles: Vec<Tile> = planes
            .frames
            .iter()
            .map(|samples| Tile {
                rect: read,
                samples_per_pixel: spp,
                samples: samples.clone(),
            })
            .collect();
        let a = Laplacian
            .fuse(
                &TileCtx::new(read, &tiles).with_coverage(&planes.coverage),
                &levels_cfg(levels),
            )
            .expect("cpu fuse of the crop");
        let b = fuse_tile_gpu(
            shared,
            &warping,
            &fuse_pipelines,
            frame_count,
            read,
            spp,
            levels,
            &planes.coverage,
        )
        .expect("gpu fuse of the cpu-warped crop");
        let c = warp_fuse_tile_gpu::<u16>(
            shared,
            &warp_pipelines,
            &fuse_pipelines,
            &gained,
            frame,
            &TransformSlots::from(transforms.as_slice()),
            read,
            read,
            spp,
            FuseMethod::Laplacian {
                levels,
                range_projection: None,
            },
            false,
            0,
        )
        .expect("gpu warp and fuse of the crop");
        let (a_crop, b_crop, c_crop) = (
            cut(&a.tile.samples, spp),
            cut(&b.tile.samples, spp),
            cut(&c.tile.samples, spp),
        );
        let (a_zmap, c_zmap) = (cut(&a.zmap, 1), cut(&c.zmap, 1));

        let cpu_reproduced =
            a_crop == export("cpu.tif", crop) && a_zmap == export_zmap("cpu-zmap.tif", crop);
        let gpu_reproduced =
            c_crop == export("gpu.tif", crop) && c_zmap == export_zmap("gpu-zmap.tif", crop);
        if !cpu_reproduced {
            not_reproduced.push(format!("crop {n}: the CPU leg against cpu.tif"));
        }
        if !gpu_reproduced {
            not_reproduced.push(format!("crop {n}: the GPU leg against gpu.tif"));
        }

        // The GPU warp's coverage as the fused GPU run passes it: a mask only
        // where some pixel is uncovered.
        let mut gpu_coverage = Vec::with_capacity(frame_count);
        let mut gpu_warped = Vec::with_capacity(frame_count);
        let (warp_worst, warp_over) = (0..frame_count)
            .map(|f| {
                let warped = warp_tile_gpu(
                    shared,
                    &warp_pipelines,
                    &gained,
                    f,
                    frame,
                    spp,
                    read,
                    &transforms[f],
                )
                .expect("gpu warp of the crop");
                let covered = warped.covered;
                gpu_coverage.push(covered.contains(&false).then_some(covered));
                let figure = delta_figure(&warped.tile.samples, &planes.frames[f]);
                gpu_warped.push(warped.tile);
                figure
            })
            .fold((0, 0), |(worst, over), (w, o)| (worst.max(w), over + o));
        let pixel_count = (read.width * read.height) as usize;
        let mask_of =
            |mask: &Option<Vec<bool>>| mask.clone().unwrap_or_else(|| vec![true; pixel_count]);
        let coverage_diffs: Vec<(usize, usize)> = planes
            .coverage
            .iter()
            .zip(&gpu_coverage)
            .enumerate()
            .map(|(f, (cpu, gpu))| {
                let differing = mask_of(cpu)
                    .iter()
                    .zip(&mask_of(gpu))
                    .filter(|(c, g)| c != g)
                    .count();
                (f, differing)
            })
            .filter(|&(_, differing)| differing > 0)
            .collect();
        let uncovered_frames = planes.coverage.iter().filter(|m| m.is_some()).count();

        // {CPU fuse, GPU fuse} x {CPU warp masks, GPU warp masks} on the same
        // CPU-warped samples.
        let a_gpu_masks = Laplacian
            .fuse(
                &TileCtx::new(read, &tiles).with_coverage(&gpu_coverage),
                &levels_cfg(levels),
            )
            .expect("cpu fuse of the crop with the gpu warp's masks");
        drop(tiles);
        let d = Laplacian
            .fuse(
                &TileCtx::new(read, &gpu_warped).with_coverage(&gpu_coverage),
                &levels_cfg(levels),
            )
            .expect("cpu fuse of the crop on the gpu warp's samples");
        drop(gpu_warped);
        let d_crop = cut(&d.tile.samples, spp);
        let b_gpu_masks = fuse_tile_gpu(
            shared,
            &warping,
            &fuse_pipelines,
            frame_count,
            read,
            spp,
            levels,
            &gpu_coverage,
        )
        .expect("gpu fuse of the cpu-warped crop with the gpu warp's masks");
        let (a2_crop, b2_crop) = (
            cut(&a_gpu_masks.tile.samples, spp),
            cut(&b_gpu_masks.tile.samples, spp),
        );
        let zmap_ab = cut(&a.zmap, 1)
            .iter()
            .zip(&cut(&b.zmap, 1))
            .filter(|(x, y)| x != y)
            .count();
        let score_ab = match (&a.sharpness, &b.sharpness) {
            (Some(sa), Some(sb)) => (0..pixel_count)
                .map(|p| {
                    let (x, y) = (sa.score(p), sb.score(p));
                    if x == y { 0.0 } else { (x - y).abs() }
                })
                .fold(0.0f64, f64::max),
            _ => f64::NAN,
        };
        let matrix = [
            ("A-B", &a_crop, &b_crop),
            ("A'-B'", &a2_crop, &b2_crop),
            ("A-A'", &a_crop, &a2_crop),
            ("B-B'", &b_crop, &b2_crop),
            ("B'-C", &b2_crop, &c_crop),
            ("D-C", &d_crop, &c_crop),
        ]
        .iter()
        .map(|(name, x, y)| {
            let (worst, over) = delta_figure(x, y);
            format!("{name} max {worst}, {over} over 1")
        })
        .collect::<Vec<_>>()
        .join("; ");
        println!(
            "crop {n} eligibility: {uncovered_frames} frame(s) with uncovered pixels; CPU against \
             GPU warp coverage differs in {} frame(s) {coverage_diffs:?}; A-B z-map {zmap_ab} \
             px differ, level-0 score max |delta| {score_ab:e}; masks matrix (' = GPU warp \
             masks, D = CPU fuse of the GPU warp's samples): {matrix}",
            coverage_diffs.len()
        );
        let scores = score_figures(shared, &fuse_pipelines, &planes)
            .iter()
            .enumerate()
            .map(|(level, (gap, flips))| format!("level {level} gap {gap:e} flips {flips}"))
            .collect::<Vec<_>>()
            .join(", ");
        let (ab, bc, ac) = (
            delta_figure(&a_crop, &b_crop),
            delta_figure(&b_crop, &c_crop),
            delta_figure(&a_crop, &c_crop),
        );
        let classes = classify_composite_divergence(
            &planes,
            &ComparedRegion {
                rect: inner,
                cpu: &a_crop,
                gpu: &c_crop,
                cpu_zmap: &a_zmap,
                gpu_zmap: &c_zmap,
                from_gpu_warp: (warp_worst <= 1).then_some(&d_crop[..]),
            },
        );
        println!(
            "crop {n} {crop:?} read {read:?}: reproduced cpu={cpu_reproduced} \
             gpu={gpu_reproduced}; GPU warp against CPU warp max {warp_worst}, {warp_over} \
             samples over 1; scores {scores}; A-B max {}, {} over 1; B-C max {}, {} over 1; \
             A-C max {}, {} over 1; classes: {classes}",
            ab.0, ab.1, bc.0, bc.1, ac.0, ac.1
        );
        unexplained += classes.unexplained.pixels;

        let scale = 65535 / ac.0.max(1);
        let diff: Vec<u16> = a_crop
            .iter()
            .zip(&c_crop)
            .map(|(&a, &c)| ((i32::from(a) - i32::from(c)).abs() * scale).min(65535) as u16)
            .collect();
        for (name, samples) in [("cpu", &a_crop), ("gpu", &c_crop), ("diff", &diff)] {
            write_crop_tiff(
                &out_dir.join(format!("crop{n}-{name}.tif")),
                crop,
                spp,
                samples,
            );
        }
    }
    assert!(
        not_reproduced.is_empty(),
        "crops that do not reproduce their run: {not_reproduced:?}"
    );
    assert_eq!(
        unexplained, 0,
        "composite pixels more than 1 LSB apart that no near-tie, warp noise or GPU warp sample \
         explains"
    );
}

/// A Laplacian pyramid shallow enough for a 256 px tile to hold its margin.
const OVERLAP_LEVELS: u32 = 3;

/// `pyramidal-ecc`'s schema with a fractional translation per frame, so the
/// warp resamples. The last frame registers only once the fuse job is
/// running, which makes tiles read the other frames' transforms first.
struct HeldAlign {
    control: Arc<JobControl>,
    last: usize,
    held_while_running: AtomicBool,
}

impl AlignAlgorithm for HeldAlign {
    fn id(&self) -> &str {
        "held-align"
    }

    fn display_name(&self) -> &str {
        "Held Align"
    }

    fn params(&self) -> &[ParamDesc] {
        registry::find_align("pyramidal-ecc")
            .expect("pyramidal-ecc is registered")
            .params()
    }

    fn align_frame(
        &self,
        _ctx: &AlignContext<'_>,
        frame: usize,
        _cfg: &ParamValues,
    ) -> Result<AlignOutcome, AlgorithmError> {
        if frame == self.last {
            let deadline = Instant::now() + Duration::from_secs(10);
            while self.control.progress().unit_total == 0 {
                if Instant::now() > deadline {
                    return Err(AlgorithmError::Failed {
                        algorithm: "held-align".to_string(),
                        detail: "the fuse job did not start while the alignment was held"
                            .to_string(),
                    });
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            self.held_while_running.store(true, Ordering::SeqCst);
        }
        Ok(AlignOutcome {
            transform: Transform::translation(0.5 + 0.25 * (frame % 4) as f64, 0.0),
            status: AlignStatus::Converged,
            iterations: 1,
            residual: 1.0,
        })
    }
}

struct Quiet;
impl StageObserver for Quiet {}

/// One finished run: its report with the held composite and Z-Map read back.
struct HeldFuse {
    report: FuseReport,
    composite: Vec<u16>,
    zmap: Vec<u16>,
}

fn fuse_held_through_pipeline(
    request: &FuseRequest,
    cache: &StageCache,
    control: Arc<JobControl>,
) -> HeldFuse {
    let FuseOutcome::Completed(report) =
        focusforge_core::pipeline::run(request, &Quiet, control, Some(cache))
            .expect("the run completes")
    else {
        panic!("the run was cancelled");
    };
    let FuseProduct::Held(held) = &report.product else {
        panic!("a hold request must report a held checkpoint");
    };
    let (composite, ..) = read_composite(&held.composite);
    let zmap = read_zmap(&held.zmap);
    HeldFuse {
        report: *report,
        composite,
        zmap,
    }
}

fn transforms_of(run: &HeldFuse) -> Vec<Transform> {
    let aligned = run.report.align.as_ref().expect("the run aligned");
    aligned
        .alignment
        .frames
        .iter()
        .map(|f| f.transform)
        .collect()
}

/// A GPU fuse whose job starts during the alignment equals the GPU fuse over the finished
/// alignment and stays within 1 LSB of the CPU twin outside proven near-ties. Another id starts
/// the job early; its device tiles still wait for every transform.
#[test]
fn overlapped_alignment_gpu_fuse_matches_sequential() {
    if focusforge_gpu::device::shared_device_or_skip().is_none() {
        return;
    }
    let backend = gpu_backend().expect("gpu backend");
    let mut frames: Vec<PathBuf> =
        std::fs::read_dir(crate::common::mantis_512_dir().join("frames"))
            .expect("the fixture's frames directory exists")
            .flatten()
            .map(|entry| entry.path())
            .collect();
    frames.sort();
    frames.truncate(6);
    let stack = TiffStack::open_files(&frames).expect("the frames open");
    let (width, height) = stack.dimensions();
    let spp = stack.header(0).samples_per_pixel;

    for method in ["laplacian", "weighted-average"] {
        let root = tmp_path(&format!("overlap_gpu_{method}"));
        let _ = std::fs::remove_dir_all(&root);
        let control = JobControl::new();
        let align: &'static HeldAlign = Box::leak(Box::new(HeldAlign {
            control: Arc::clone(&control),
            last: frames.len() - 1,
            held_while_running: AtomicBool::new(false),
        }));
        let mut explicit = ParamValues::new();
        if method == "laplacian" {
            explicit.insert(
                "levels".to_string(),
                ParamValue::Int(i64::from(OVERLAP_LEVELS)),
            );
        }
        let mut align_values = ParamValues::new();
        align_values.insert(
            "reference-policy".to_string(),
            ParamValue::Enum("anchor".to_string()),
        );
        align_values.insert(
            "reference-frame".to_string(),
            ParamValue::Enum("first".to_string()),
        );
        let mut request = FuseRequest {
            frames: frames.clone(),
            output: FuseOutput::Hold(root.join("overlapped")),
            scratch_root: root.join("scratch"),
            staging_key: format!("overlap_gpu_{method}"),
            algorithm: Renamed::new(
                "overlapped-probe",
                registry::find_stack(method).expect("the method is registered"),
            ),
            explicit,
            align: Some(AlignRequest {
                algorithm: align,
                explicit: align_values,
                lax: false,
            }),
            crop: false,
            equalize: None,
            defects: None,
            // Below the 512 px frame, so the job holds several tiles for the
            // last transform.
            tile_size: Some(256),
            max_host_memory: None,
            backend: Some(backend),
            align_backend: None,
            resume: false,
            cache: true,
            poll: Duration::from_millis(5),
            free_space: None,
            raw_precision: Default::default(),
        };
        let cache = StageCache::open(&request.scratch_root).expect("the stage cache opens");

        let overlapped = fuse_held_through_pipeline(&request, &cache, Arc::clone(&control));
        assert_eq!(overlapped.report.align_source, "computed", "{method}");
        assert!(
            align.held_while_running.load(Ordering::SeqCst),
            "{method}: the fuse job ran while the last frame was unregistered"
        );
        assert!(overlapped.report.tiles > 1, "{method}: several tiles");
        assert!(
            overlapped.report.device_tiles > 0 && overlapped.report.gpu_fallback.is_none(),
            "{method}: the device fused the tiles: {:?}",
            overlapped.report.gpu_fallback
        );

        // The sequential run: the cached alignment, then the fuse.
        request.output = FuseOutput::Hold(root.join("sequential"));
        let sequential = fuse_held_through_pipeline(&request, &cache, JobControl::new());
        assert_eq!(sequential.report.align_source, "cached", "{method}");
        assert!(
            sequential.report.device_tiles > 0 && sequential.report.gpu_fallback.is_none(),
            "{method}: the device fused the tiles: {:?}",
            sequential.report.gpu_fallback
        );
        assert!(
            overlapped.composite == sequential.composite,
            "{method}: composite differs from the sequential GPU fuse"
        );
        assert!(
            overlapped.zmap == sequential.zmap,
            "{method}: Z-Map differs from the sequential GPU fuse"
        );
        let transforms = transforms_of(&overlapped);
        assert_eq!(
            transforms
                .iter()
                .map(|t| t.m.map(|row| row.map(f64::to_bits)))
                .collect::<Vec<_>>(),
            transforms_of(&sequential)
                .iter()
                .map(|t| t.m.map(|row| row.map(f64::to_bits)))
                .collect::<Vec<_>>(),
            "{method}: stored transforms"
        );

        // The CPU twin over the same alignment.
        request.output = FuseOutput::Hold(root.join("cpu"));
        request.backend = None;
        let cpu = fuse_held_through_pipeline(&request, &cache, JobControl::new());
        assert_eq!(cpu.report.align_source, "cached", "{method}");
        if method == "laplacian" {
            let reader = WarpingReader::new(&stack, (width, height), spp, transforms);
            let canvas = Rect::new(0, 0, width, height);
            let planes = WarpedPlanes::read(&reader, frames.len(), canvas, spp, OVERLAP_LEVELS);
            let classes = classify_composite_divergence(
                &planes,
                &ComparedRegion {
                    rect: canvas,
                    cpu: &cpu.composite,
                    gpu: &overlapped.composite,
                    cpu_zmap: &cpu.zmap,
                    gpu_zmap: &overlapped.zmap,
                    from_gpu_warp: None,
                },
            );
            assert_eq!(
                classes.zmap_unproven, 0,
                "{method}: Z-Map pixels differ from the CPU twin where no near-tie is reachable"
            );
            assert!(
                classes.unexplained.worst <= 1,
                "{method}: composite beyond 1 LSB of the CPU twin at a pixel no near-tie or warp \
                 noise explains: worst {} at {}",
                classes.unexplained.worst,
                classes.unexplained.worst_at
            );
        } else {
            let (worst, over) = delta_figure(&overlapped.composite, &cpu.composite);
            assert_eq!(
                over, 0,
                "{method}: {over} composite samples more than 1 LSB from the CPU twin (worst {worst})"
            );
        }
    }
}

/// An alignment that takes the whole device budget for each frame, as an ECC
/// session does, once the fuse job has had time to start its tiles.
struct BudgetedAlign {
    control: Arc<JobControl>,
    budget: Arc<VramBudget>,
    settled: Once,
}

impl AlignAlgorithm for BudgetedAlign {
    fn id(&self) -> &str {
        "budgeted-align"
    }

    fn display_name(&self) -> &str {
        "Budgeted Align"
    }

    fn params(&self) -> &[ParamDesc] {
        registry::find_align("pyramidal-ecc")
            .expect("pyramidal-ecc is registered")
            .params()
    }

    fn align_frame(
        &self,
        _ctx: &AlignContext<'_>,
        frame: usize,
        _cfg: &ParamValues,
    ) -> Result<AlignOutcome, AlgorithmError> {
        self.settled.call_once(|| {
            let deadline = Instant::now() + Duration::from_secs(10);
            while self.control.progress().unit_total == 0 && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(1));
            }
            std::thread::sleep(Duration::from_millis(300));
        });
        let _session = self.budget.acquire_owned(self.budget.max_bytes());
        Ok(AlignOutcome {
            transform: Transform::translation(0.5 + 0.25 * (frame % 4) as f64, 0.0),
            status: AlignStatus::Converged,
            iterations: 1,
            residual: 1.0,
        })
    }
}

/// Tiles of an overlapped GPU fuse never hold device budget while they wait
/// for a transform: an alignment that needs the same budget finishes, and the
/// run with it, instead of every party waiting on another.
///
/// Under another id the fuse job starts early; each tile waits for every
/// transform before it takes its permit.
#[test]
fn overlapped_gpu_fuse_leaves_the_budget_to_the_alignment() {
    if focusforge_gpu::device::shared_device_or_skip().is_none() {
        return;
    }
    let mut frames: Vec<PathBuf> =
        std::fs::read_dir(crate::common::mantis_512_dir().join("frames"))
            .expect("the fixture's frames directory exists")
            .flatten()
            .map(|entry| entry.path())
            .collect();
    frames.sort();
    frames.truncate(6);
    let one_tile = device_bytes_per_tile(512, 512, 3, OVERLAP_LEVELS, true, SampleFormat::U16);
    let backend: &'static GpuBackend = Box::leak(Box::new(
        GpuBackend::with_max_device_bytes(one_tile).expect("a backend over the device"),
    ));
    let control = JobControl::new();
    let align: &'static BudgetedAlign = Box::leak(Box::new(BudgetedAlign {
        control: Arc::clone(&control),
        budget: backend.budget_handle(),
        settled: Once::new(),
    }));
    let root = tmp_path("overlap_gpu_budget");
    let _ = std::fs::remove_dir_all(&root);
    let mut explicit = ParamValues::new();
    explicit.insert(
        "levels".to_string(),
        ParamValue::Int(i64::from(OVERLAP_LEVELS)),
    );
    let mut align_values = ParamValues::new();
    align_values.insert(
        "reference-policy".to_string(),
        ParamValue::Enum("anchor".to_string()),
    );
    align_values.insert(
        "reference-frame".to_string(),
        ParamValue::Enum("first".to_string()),
    );
    let request = FuseRequest {
        frames,
        output: FuseOutput::Hold(root.join("held")),
        scratch_root: root.join("scratch"),
        staging_key: "overlap_gpu_budget".to_string(),
        algorithm: Renamed::new(
            "overlapped-probe",
            registry::find_stack("laplacian").expect("laplacian is registered"),
        ),
        explicit,
        align: Some(AlignRequest {
            algorithm: align,
            explicit: align_values,
            lax: false,
        }),
        crop: false,
        equalize: None,
        defects: None,
        // Below the 512 px frame, so several tiles wait for transforms.
        tile_size: Some(256),
        max_host_memory: None,
        backend: Some(backend),
        align_backend: None,
        resume: false,
        cache: true,
        poll: Duration::from_millis(5),
        free_space: None,
        raw_precision: Default::default(),
    };
    let cache = StageCache::open(&request.scratch_root).expect("the stage cache opens");

    let (done, finished) = std::sync::mpsc::channel();
    let run_control = Arc::clone(&control);
    std::thread::spawn(move || {
        let outcome = focusforge_core::pipeline::run(&request, &Quiet, run_control, Some(&cache));
        let _ = done.send(outcome.map(|outcome| match outcome {
            FuseOutcome::Completed(report) => Some(report),
            _ => None,
        }));
    });
    let Ok(outcome) = finished.recv_timeout(Duration::from_secs(60)) else {
        control.cancel();
        panic!(
            "the overlapped run did not finish: fuse tiles and the alignment wait on each other"
        );
    };
    let report = outcome
        .expect("the run completes")
        .expect("the run was not cancelled");
    assert_eq!(report.align_source, "computed");
    assert!(
        report.device_tiles > 0 && report.gpu_fallback.is_none(),
        "the device fused the tiles: {:?}",
        report.gpu_fallback
    );
}
