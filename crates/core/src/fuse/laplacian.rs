// SPDX-License-Identifier: GPL-3.0-only

//! `laplacian`: the first real [`StackAlgorithm`], selecting per pyramid
//! level and per pixel by Laplacian magnitude across frames, and emitting
//! both the fused composite and the Z-Map that names the winning source
//! frame. Every rounding, ordering and tie-break choice below is binding: the
//! GPU twin follows the selection and the composite within 1 LSB at 16-bit on
//! the parity fixtures; a near-tie between two frames can resolve differently
//! on a real stack.
//!
//! # Selection rule
//!
//! For each Laplacian level `k` and each pixel `p`, the winner is the frame
//! with the greatest windowed sharpness score (below), **frame 0 winning
//! any tie** because comparison uses **strictly greater** -- a later frame
//! only overwrites the running best when it is strictly sharper. The
//! composite's channels at `p` all come from the same winning frame: the
//! score sums over every channel before comparing, so a per-channel winner
//! (which would make the Z-Map's single index a lie) never happens. The
//! rule is not iterative -- there is no pass count to pin beyond the two
//! described below, and no state carries from one pixel to the next.
//!
//! A frame takes part in level `k` at pixel `p` only if its coverage mask
//! ([`crate::algorithm::TileCtx::for_each_frame_as`]), eroded by that level's reach
//! `2*(2^(k+1) - 1) + 2^k * r_k` (`sharpness::eligible`), is
//! true at level-0 position `(2^k x, 2^k y)`. An ineligible frame's score is
//! `-inf`: it never wins and never seeds the running best, so the first
//! eligible frame (not frame 0 as such) wins ties. With no coverage mask every
//! frame is eligible everywhere and the rule is unchanged.
//!
//! The score window is **per-level radius `r_k`**, wider than a fixed 3x3,
//! for the anti-speckle property it buys: a single-pixel
//! impulse in one frame's Laplacian makes that frame win a
//! `(2*r_k+1)`-square neighbourhood, not a single pixel
//! (`tests::score_reaches_exactly_the_window_radius`).
//!
//! ```text
//! SCORE_RADIUS   = 6                                   (pinned constant)
//! headroom(N)    = margin_for_levels(N) - 2 * (2^N - 1)
//! W(N)           = max(1, min(SCORE_RADIUS, headroom(N)))
//! r_k            = max(1, W(N) >> k)
//! ```
//!
//! `N` is the pyramid's `levels` and `k` the level index (`0` = finest, the
//! Z-Map level). `>> k` is what makes the rule **scale-invariant**: radius
//! `W >> k` at level `k` covers the same physical distance at every level
//! (a level-`k` pixel already represents `2^k` level-0 pixels), so one
//! number (`W`) describes the whole pyramid. The `max(1, ...)` outer clamp
//! guarantees every level keeps at least a 1 px window even where `W >> k`
//! would floor to 0 (the deepest levels of a shallow pyramid).
//!
//! The `headroom` clamp is what makes the tiling exactness derivation below
//! hold at **every** level count, not only the shipped `levels = 5`: at
//! `levels = 1` a flat radius 6 would not fit inside the margin that depth is
//! planned with (`2 + 6 > 4`), and the clamp drops `W` to 2 there instead. Use
//! [`crate::tile::plan::margin_for_levels`], **never**
//! `crate::fuse::pyramid::MEASURED_MARGIN[levels]` directly: the planner
//! rounds the raw table up to the `2^levels` decimation grid, and that
//! rounded value is what the tile geometry actually guarantees. See
//! `score_radius` (`pub`, so the Depth Map and `crates/gpu`'s WGSL twin
//! can both derive the same radii) for the implementation and
//! `tests::selection_reach_fits_the_measured_margin` for the inequality
//! pinned at every level count `1..=MAX_LEVELS`.
//!
//! Accumulation is a **separable sliding sum** in fixed point, with a cost per
//! pixel independent of the radius. Integer addition is exact, so a score is a
//! function of its window's samples alone: independent of where a sweep starts,
//! of the tile geometry and of the thread count, which the tiling exactness
//! below needs. Error and ties: [`score_plane`].
//!
//! ```text
//! q[y][x]     = sum_{c=0..spp} round(|L_k[(y, x) * spp + c]| * 2^20)
//! row[y][x]   = sum_{dx=-r..=r} q[y][clamp(x+dx)]
//! score[y][x] = (sum_{dy=-r..=r} row[clamp(y+dy)][x]) * 2^-20   (one f32 rounding)
//! ```
//!
//! Both sweeps clamp-to-edge, the rule [`crate::fuse::pyramid::reduce`] and
//! [`crate::fuse::pyramid::expand`] use. The GPU twin sums in `f32` and agrees
//! with this score to a few `f32` ulps; the CPU score defines the rule.
//!
//! # The Z-Map
//!
//! The per-pixel Z-Map is the **level-0 winner** -- the finest level, one
//! index per pixel, never per sample. It is [`crate::zmap::NO_SOURCE`] only
//! where no frame is eligible at level 0 (the pixel's detail coefficients are
//! then zero); with no coverage mask every pixel has a winner. Every map
//! passes through [`crate::zmap::validate_tile`].
//!
//! # The residual
//!
//! The coarsest Gaussian (the pyramid's residual, carrying no detail to select on) is the
//! **arithmetic mean of the eligible frames' residuals, summed in `f64` in ascending frame order,
//! divided by the eligible count and rounded to `f32` once**. A frame is eligible at a residual
//! pixel when its coverage mask, eroded by `2*(2^N - 1)`, is true at level-0 `(2^N x, 2^N y)`; none
//! eligible gives `0`, no mask makes every frame eligible. The order is tile-limit independent. The
//! GPU twin's compensated `f32` pair stays within 1 LSB at 16-bit. At 5 levels the residual is 1/32
//! resolution, so uncorrected drift is a fraction of one residual pixel -- too small to ghost.
//!
//! With `featureless-smoothing = t > 0`, a level-0 pixel whose best score is at most
//! `(1 + t)` times the eligible mean score takes the eligible frames' mean
//! coefficients (`f64`, ascending frame order). Winners, the Z-Map and coarser
//! levels stay the argmax: coarse gating moves thin lines. The GPU twin has no
//! gate: a gated run fuses on the host.
//!
//! # Memory
//!
//! Streaming, never `frame_count` pyramids at once: frame 0's pyramid
//! becomes the running best, and every later frame's pyramid is built,
//! compared level by level, and dropped. Peak live is two pyramids plus one
//! `f32` score plane and one `u16` winner plane per level -- independent of
//! `frame_count`. Featureless smoothing adds, for level 0, an `f64` sum per sample and
//! an `f64` sum and `u32` count per pixel.
//!
//! # Tiling
//!
//! A tiled run's composite and Z-Map equal an untiled run's byte for byte,
//! at any tile size the planner accepts. Every interior pixel reads
//! bit-identical samples in both runs, combined in the same order on the
//! same decimation grid, because the planned margin covers the whole
//! dependency cone of a composite pixel:
//!
//! - A level-`k` selection at `p` reads coefficients within `build`'s reach,
//!   `2*(2^N - 1)`, plus that level's score window `2^k * r_k`: at `N = 5` 68 px
//!   at levels 0 and 1, 66 at level 2, 70 at level 3 and 78 at level 4, where
//!   the `max(1, ...)` clamp keeps a 1 px window.
//! - `collapse` adds its own `2*(2^N - 1)` on top: the composite cone is
//!   `78 + 62 = 140` px at `N = 5`, 68 at 4, 32 at 3. Coverage depends on the
//!   global pixel position and adds nothing beyond it.
//!
//! [`Laplacian::tile_support`] reports that cone as the reach and the planner
//! rounds it up to the `2^N` decimation grid: a 160 px margin at `N = 5`, 80
//! at 4, 32 at 3. A selection flip at an interior edge is discrete, so no
//! smaller margin is exact. [`score_radius`] keeps reading the pyramid-only
//! [`crate::tile::plan::margin_for_levels`].
//!
//! With `range-projection` on, the composite also depends on the smoothing
//! of the lumas ([`range_projection`]), so the reach grows by its half-width:
//! 9, 14 and 18 px at radius 2, 3 and 4 and 20 px from 5 up. At the default
//! radius that is 50 px at `N = 3` (margin 56), 86 at 4 (96) and 158 at 5
//! (160).
//!
//! | level `k` | cone at fixed radius 1, `62 + 2^k` | cone with `W = 6`, `62 + 2^k * r_k` |
//! |---|---|---|
//! | 0 | 63 | 68 |
//! | 1 | 64 | 68 |
//! | 2 | 66 | 66 |
//! | 3 | 70 | 70 |
//! | 4 | **78** | **78** |

use std::sync::{Arc, LazyLock};

use crate::algorithm::{AlgorithmError, Sharpness, StackAlgorithm, TileCtx, TileOutput};
use crate::fuse::error::{algorithm_error, missing_key};
use crate::fuse::pyramid::build_reusing;
use crate::fuse::range_projection::{
    self, RANGE_OPEN_RADIUS, RANGE_OPEN_RADIUS_BOUNDS, SmoothedRange,
};
use crate::fuse::sharpness::uncovered_distance;
use crate::fuse::{Plane, Pyramid, max_levels};
use crate::gpu::FuseMethod;
use crate::params::{ParamDesc, ParamKind, ParamValue, ParamValues, StackContext};
use crate::tile::plan::{
    DEFAULT_TILE_SIZE, MAX_LEVELS, TileSupport, margin_for_levels, max_levels_for_tile,
};
use crate::tile::scheduler::DEFAULT_LEVELS;
use crate::tile::{Sample, SampleFormat, Tile};
use crate::zmap::NO_SOURCE;

/// `auto_levels(ctx) = min(fuse::max_levels(ctx.width, ctx.height),
/// tile::plan::max_levels_for_tile(DEFAULT_TILE_SIZE)).max(1)` -- the hook
/// must never propose a depth the baseline tile geometry cannot plan. The
/// second term is a constant (`5`, since the measured minimum tile
/// `min_tile_size_for_levels(5) == 448 <= 512 < min_tile_size_for_levels(6)
/// == 832`), so resolution only moves this value below a small minimum
/// dimension.
fn auto_levels(ctx: &StackContext) -> ParamValue {
    let by_resolution = max_levels(ctx.width, ctx.height);
    let by_tile_geometry = max_levels_for_tile(DEFAULT_TILE_SIZE);
    ParamValue::Int(by_resolution.min(by_tile_geometry).max(1) as i64)
}

/// The `featureless-smoothing` parameter `laplacian` and `depth-map` declare.
pub(crate) fn featureless_smoothing_param() -> ParamDesc {
    ParamDesc {
        advanced: true,
        ..ParamDesc::float(
            "featureless-smoothing",
            "Smooth featureless areas",
            "Blends the frames where none is clearly sharper than the others, such as \
             clear sky, out-of-focus background or smooth surfaces, instead of keeping \
             the noisiest one; 0 turns it off (the default), 0.3 is a sensible value \
             and higher values blend more areas but can soften real detail.",
            (0.0, 1.0, 0.05),
            false,
            0.0,
        )
    }
}

/// The resolved `featureless-smoothing`; `0`, its default, is off.
pub(crate) fn featureless_smoothing(cfg: &ParamValues) -> f64 {
    cfg.get("featureless-smoothing")
        .and_then(ParamValue::as_f64)
        .unwrap_or(0.0)
}

/// The working bytes per pixel [`GateSums`] adds while the gate is on.
pub(crate) fn featureless_smoothing_bytes(cfg: &ParamValues, samples_per_pixel: u32) -> u64 {
    if featureless_smoothing(cfg) > 0.0 {
        8 * u64::from(samples_per_pixel) + 12
    } else {
        0
    }
}

/// What featureless smoothing needs from every eligible frame: per pixel the sum and
/// count of the scores, per sample the sum of the values. Frames are added in
/// ascending order, so the `f64` sums are independent of tiling and threads.
pub(crate) struct GateSums {
    score: Vec<f64>,
    count: Vec<u32>,
    values: Vec<f64>,
}

impl GateSums {
    pub(crate) fn new(pixels: usize, samples_per_pixel: usize) -> Self {
        GateSums {
            score: vec![0.0; pixels],
            count: vec![0; pixels],
            values: vec![0.0; pixels * samples_per_pixel],
        }
    }

    /// Adds one eligible frame's score and samples at pixel `p`.
    pub(crate) fn add<S: Sample>(&mut self, p: usize, score: f32, samples: &[S]) {
        self.score[p] += f64::from(score);
        self.count[p] += 1;
        for (sum, sample) in self.values[p * samples.len()..].iter_mut().zip(samples) {
            *sum += f64::from(sample.widen());
        }
    }

    /// The mean of the eligible frames' samples at pixel `p` when the gate
    /// fires there: `best`, the greatest score, is at most `1 + t` times the
    /// mean score. `None` keeps the winner.
    pub(crate) fn smooth(
        &self,
        p: usize,
        best: f32,
        t: f64,
    ) -> Option<impl Iterator<Item = f32> + '_> {
        let count = f64::from(self.count[p]);
        let gated = self.count[p] > 0 && f64::from(best) <= (1.0 + t) * self.score[p] / count;
        let samples_per_pixel = self.values.len() / self.count.len();
        gated.then(|| {
            self.values[p * samples_per_pixel..(p + 1) * samples_per_pixel]
                .iter()
                .map(move |&sum| (sum / count) as f32)
        })
    }
}

static PARAMS: LazyLock<Vec<ParamDesc>> = LazyLock::new(|| {
    let levels = ParamDesc {
        id: "levels".to_string(),
        label: "Detail levels".to_string(),
        help: "How many layers of detail are compared and blended; the automatic \
               value suits the image size."
            .to_string(),
        kind: ParamKind::Int {
            min: 1,
            max: MAX_LEVELS as i64,
        },
        default: ParamValue::Int(DEFAULT_LEVELS as i64),
        advanced: true,
        auto: Some(Arc::new(auto_levels)),
        host_default: None,
        enabled_by: None,
        stack_max: Some(Arc::new(|ctx: &StackContext| {
            i64::from(max_levels(ctx.width, ctx.height).max(1))
        })),
    };
    let range_projection = ParamDesc {
        id: "range-projection".to_string(),
        label: "Range projection".to_string(),
        help: "Pulls the result back into the brightness range of the source frames \
               where it falls outside it over a wide area, such as the dark ring \
               around a bright subject, at the cost of a slower fusion that uses \
               more memory."
            .to_string(),
        kind: ParamKind::Bool,
        default: ParamValue::Bool(false),
        advanced: true,
        auto: None,
        host_default: None,
        enabled_by: None,
        stack_max: None,
    };
    let range_projection_radius = ParamDesc {
        id: "range-projection-radius".to_string(),
        label: "Range projection radius".to_string(),
        help: "Radius in pixels over which range projection averages brightness before \
               it compares the result with the source frames; smaller values leave less \
               of a dark ring, larger values correct more softly but leave more of it."
            .to_string(),
        kind: ParamKind::Int {
            min: RANGE_OPEN_RADIUS_BOUNDS.0,
            max: RANGE_OPEN_RADIUS_BOUNDS.1,
        },
        default: ParamValue::Int(i64::from(RANGE_OPEN_RADIUS)),
        advanced: true,
        auto: None,
        host_default: None,
        enabled_by: Some("range-projection".to_string()),
        stack_max: None,
    };
    vec![
        levels,
        featureless_smoothing_param(),
        range_projection,
        range_projection_radius,
    ]
});

/// Clamp-to-edge on one axis, the same rule
/// [`crate::fuse::pyramid::reduce`] and [`crate::fuse::pyramid::expand`]
/// use.
fn clamp_edge(v: i64, dim: u32) -> u32 {
    v.clamp(0, dim as i64 - 1) as u32
}

/// The pinned upper bound on the level-0 sharpness window's radius,
/// before the per-level-count headroom clamp in [`score_radius`] is
/// applied. See the module docs' "Selection rule" section for the full
/// `W(N)`/`r_k` derivation.
pub const SCORE_RADIUS: u32 = 6;

/// The windowed sharpness score's radius at pyramid `level` of a `levels`-
/// deep pyramid: `W(N) = max(1, min(SCORE_RADIUS, headroom(N)))`,
/// `headroom(N) = margin_for_levels(N) - 2*(2^N - 1)`, and
/// `r_k = max(1, W(N) >> k)`. See the module docs' "Selection rule" section
/// for why the headroom clamp exists and why the right shift is what makes
/// the rule scale-invariant. `pub` because the Depth Map reuses the
/// scoring rule rather than re-deriving it, and `crates/gpu`'s WGSL twin
/// computes its per-level radius host-side from this same function rather
/// than re-deriving it in a shader.
///
/// Uses [`margin_for_levels`], **never** `pyramid::MEASURED_MARGIN[levels]`
/// directly: the planner rounds the raw table up to the `2^levels`
/// decimation grid, and that rounded value is what the tile geometry
/// actually guarantees.
pub fn score_radius(levels: u32, level: u32) -> u32 {
    let build_reach = 2 * ((1u32 << levels) - 1);
    let headroom = margin_for_levels(levels).saturating_sub(build_reach);
    let w = SCORE_RADIUS.min(headroom).max(1);
    (w >> level).max(1)
}

/// The largest value a chain of [`score_plane`] passes can reach on a plane
/// whose entries are at most 65535 in magnitude: each pass sums
/// `(2 * radius + 1)^2` such entries per channel.
pub(crate) fn window_score_ceiling(samples_per_pixel: u32, radii: &[u32]) -> f64 {
    radii.iter().fold(
        65535.0 * f64::from(samples_per_pixel),
        |ceiling, &radius| {
            let side = f64::from(2 * radius + 1);
            ceiling * side * side
        },
    )
}

/// Fixed-point scale of the score accumulators: `|L|` is rounded to a multiple
/// of `2^-SCORE_FRACTION_BITS` before it is summed.
const SCORE_FRACTION_BITS: i32 = 20;

/// Largest magnitude a single `|L|` sample contributes (`2^30`, far above the
/// `65535` of a 16-bit plane and the `~2e8` of a radius-16 score plane): bounds
/// the `i64` window sums for radii up to 16 and spp up to 4.
const SCORE_SAMPLE_CAP: f32 = 1_073_741_824.0;

/// One `|L|` sample as a multiple of `2^-SCORE_FRACTION_BITS`.
fn quantize_magnitude(v: f32) -> i64 {
    (v.abs().clamp(0.0, SCORE_SAMPLE_CAP) * (1u32 << SCORE_FRACTION_BITS) as f32).round() as i64
}

/// The windowed sharpness score of every pixel of one Laplacian level: a
/// `(2*radius+1)`-square, clamp-to-edge sum of `|L|` over every channel, one
/// `f32` per pixel, never per sample.
///
/// Each `|L|` is rounded to a multiple of `2^-20`, summed in `i64` by a
/// sliding sum and converted to `f32` once: independent of the sweep start,
/// tile geometry and thread count. Error against the exact sum: at most
/// `(2*radius+1)^2 * spp * 2^-21` plus half an `f32` ulp (`4e-4` at radius 8,
/// three channels). Frames tie only when their sums round to the same `f32`.
///
/// `pub` so [`crate::fuse::weighted_average`] and [`crate::fuse::depth_map`] call this exact
/// function (at their own radii) instead of reimplementing a second windowed sum -- keeping all
/// three algorithms comparable on the same fixture and measure -- and so `crates/gpu`'s parity
/// tests can call the identical CPU twin their WGSL kernel is compared against.
pub fn score_plane(level: &Plane, radius: u32) -> Vec<f32> {
    let mut scores = Vec::new();
    score_plane_into(level, radius, &mut ScoreScratch::default(), &mut scores);
    scores
}

/// The `i64` sweep buffers of [`score_plane_into`], kept between calls.
#[derive(Default)]
pub(crate) struct ScoreScratch {
    rows: Vec<i64>,
    magnitude: Vec<i64>,
    column: Vec<i64>,
}

/// [`score_plane`] writing into `out` (its previous contents are replaced)
/// with the sweep buffers of `scratch`; nothing is allocated once both have
/// held a plane of this size.
pub(crate) fn score_plane_into(
    level: &Plane,
    radius: u32,
    scratch: &mut ScoreScratch,
    out: &mut Vec<f32>,
) {
    let width = level.width() as usize;
    let height = level.height() as usize;
    let spp = level.samples_per_pixel() as usize;
    let data = level.data();
    let r = radius as usize;
    out.clear();
    if width == 0 || height == 0 {
        return;
    }
    let ScoreScratch {
        rows,
        magnitude,
        column,
    } = scratch;

    // Row sweep: window sums along x of the per-pixel channel sums. Output
    // `x` reads `x - r - 1` and `x + r`: both inside the row for `lo <= x < hi`.
    let (lo, hi) = (
        (r + 1).min(width),
        width.saturating_sub(r).max((r + 1).min(width)),
    );
    rows.clear();
    rows.reserve(width * height);
    for src in data.chunks_exact(width * spp) {
        magnitude.clear();
        magnitude.extend(
            src.chunks_exact(spp)
                .map(|pixel| pixel.iter().map(|&v| quantize_magnitude(v)).sum::<i64>()),
        );
        let mut sum: i64 = (0..=2 * r)
            .map(|i| magnitude[i.saturating_sub(r).min(width - 1)])
            .sum();
        rows.push(sum);
        for x in 1..lo {
            sum += magnitude[(x + r).min(width - 1)] - magnitude[(x - 1).saturating_sub(r)];
            rows.push(sum);
        }
        for x in lo..hi {
            sum += magnitude[x + r] - magnitude[x - r - 1];
            rows.push(sum);
        }
        for x in hi..width {
            sum += magnitude[(x + r).min(width - 1)] - magnitude[(x - 1).saturating_sub(r)];
            rows.push(sum);
        }
    }

    // Column sweep: window sums along y of the row sums, one accumulator per column.
    let row = |y: usize| &rows[y * width..(y + 1) * width];
    column.clear();
    column.extend_from_slice(row(0));
    for i in 1..=2 * r {
        for (c, &v) in column
            .iter_mut()
            .zip(row(i.saturating_sub(r).min(height - 1)))
        {
            *c += v;
        }
    }
    let scale = 1.0 / (1u32 << SCORE_FRACTION_BITS) as f32;
    out.reserve(width * height);
    out.extend(column.iter().map(|&c| c as f32 * scale));
    for y in 1..height {
        let (add, sub) = (row((y + r).min(height - 1)), row((y - 1).saturating_sub(r)));
        for ((c, &a), &s) in column.iter_mut().zip(add).zip(sub) {
            *c += a - s;
        }
        out.extend(column.iter().map(|&c| c as f32 * scale));
    }
}

/// The level-0 distance within which level `k`'s selection of a `levels`-deep
/// pyramid reads samples: `build`'s reach for `k + 1` levels plus the level's
/// score window, `2*(2^(k+1) - 1) + 2^k * r_k`.
fn level_reach(levels: u32, k: u32) -> u32 {
    2 * ((1u32 << (k + 1)) - 1) + (score_radius(levels, k) << k)
}

/// The level-0 distance within which the residual of a `levels`-deep pyramid
/// reads samples: `build`'s reach, `2*(2^N - 1)`.
fn residual_reach(levels: u32) -> u32 {
    2 * ((1u32 << levels) - 1)
}

/// The level-0 distance a composite pixel of a `levels`-deep pyramid depends
/// on: the widest selection cone (any level's `level_reach`, or the
/// residual's) plus `collapse`'s own reach.
fn composite_reach(levels: u32) -> u32 {
    let levels = levels.min(MAX_LEVELS);
    let selection = (0..levels)
        .map(|k| level_reach(levels, k))
        .max()
        .unwrap_or(0)
        .max(residual_reach(levels));
    selection + residual_reach(levels)
}

/// Where one frame takes part, per pyramid level and for the residual: its
/// coverage mask eroded by that level's reach, read at each level pixel's
/// level-0 position `(2^k x, 2^k y)`. Level dimensions follow the
/// `ceil(n / 2)` chain [`crate::fuse::pyramid::reduce`] uses.
pub struct EligibleMasks {
    /// One mask per Laplacian level, row-major at that level's dimensions.
    pub levels: Vec<Vec<bool>>,
    /// The mask at the residual's dimensions.
    pub residual: Vec<bool>,
}

impl EligibleMasks {
    /// `covered` is the row-major `width * height` coverage of one frame.
    pub fn new(covered: &[bool], width: u32, height: u32, levels: u32) -> Self {
        let distance = uncovered_distance(covered, width, height);
        let sampled = |reach: u32, k: u32| {
            let (level_width, level_height) = (width.div_ceil(1 << k), height.div_ceil(1 << k));
            let mut out = Vec::with_capacity(level_width as usize * level_height as usize);
            for y in 0..level_height {
                let row = clamp_edge(i64::from(y) << k, height) as usize * width as usize;
                out.extend((0..level_width).map(|x| {
                    distance[row + clamp_edge(i64::from(x) << k, width) as usize] > reach
                }));
            }
            out
        };
        Self {
            levels: (0..levels)
                .map(|k| sampled(level_reach(levels, k), k))
                .collect(),
            residual: sampled(residual_reach(levels), levels),
        }
    }
}

/// The per-tile state carried from frame to frame: the running best pyramid,
/// its per-level scores and winners, and the residual sum and count.
struct Running {
    best: Pyramid,
    best_scores: Vec<Vec<f32>>,
    winner: Vec<Vec<u16>>,
    residual_sum: Vec<f64>,
    residual_count: Vec<u32>,
    /// The level-0 sums while featureless smoothing is on.
    gate: Option<GateSums>,
}

/// The Laplacian Pyramid fusion algorithm. See the module docs for the
/// selection rule, the residual rule and the Z-Map semantics.
pub struct Laplacian;

impl StackAlgorithm for Laplacian {
    fn id(&self) -> &str {
        "laplacian"
    }

    fn display_name(&self) -> &str {
        "Details"
    }

    fn is_default(&self) -> bool {
        true
    }

    fn params(&self) -> &[ParamDesc] {
        &PARAMS
    }

    fn fuse(&self, ctx: &TileCtx<'_>, cfg: &ParamValues) -> Result<TileOutput, AlgorithmError> {
        match ctx.sample_format() {
            SampleFormat::U16 => self.fuse_as::<u16, u16>(ctx, cfg),
            SampleFormat::F32 => self.fuse_as::<f32, u16>(ctx, cfg),
        }
    }

    fn fuse_f32(
        &self,
        ctx: &TileCtx<'_>,
        cfg: &ParamValues,
    ) -> Result<TileOutput<f32>, AlgorithmError> {
        match ctx.sample_format() {
            SampleFormat::U16 => self.fuse_as::<u16, f32>(ctx, cfg),
            SampleFormat::F32 => self.fuse_as::<f32, f32>(ctx, cfg),
        }
    }

    /// Per sample: two `f32` pyramids (the running best and the current
    /// frame's, `4/3` for the levels), a half-plane scratch, the collapse's
    /// scratch or the `u16` output, and the residual's `f64` sum and `u32`
    /// count. Per pixel: the `i64` score rows, a best score and a winner per
    /// level, and the current score. An `f32` output adds 2 B per sample. Featureless
    /// smoothing adds an `f64` sum per sample and, per pixel, the score sum and
    /// count (12 B).
    /// Range projection adds six `f32` planes: the two smoothed luma bounds,
    /// the smoothed luma, the smoothing's scratch and two smoothed coverages.
    fn working_bytes_per_pixel(
        &self,
        cfg: &ParamValues,
        samples_per_pixel: u32,
        format: SampleFormat,
    ) -> u64 {
        let per_sample = if format == SampleFormat::F32 { 17 } else { 15 };
        let range = if range_projection::requested(cfg) {
            24
        } else {
            0
        };
        per_sample * u64::from(samples_per_pixel)
            + 20
            + featureless_smoothing_bytes(cfg, samples_per_pixel)
            + range
    }

    fn host_only(&self, cfg: &ParamValues) -> Option<String> {
        (featureless_smoothing(cfg) > 0.0).then(|| {
            "featureless smoothing has no GPU kernel; continuing on the CPU path".to_string()
        })
    }

    /// The composite's dependency cone (`composite_reach`) on the `levels`
    /// decimation grid, widened by the luma smoothing when range projection
    /// is on.
    fn tile_support(&self, cfg: &ParamValues) -> TileSupport {
        let levels = cfg
            .get("levels")
            .and_then(ParamValue::as_i64)
            .map(|levels| levels.max(0) as u32)
            .unwrap_or(0);
        let projection = if range_projection::requested(cfg) {
            range_projection::smoothing_reach(range_projection::radius_setting(cfg))
        } else {
            0
        };
        TileSupport {
            reach_px: composite_reach(levels) + projection,
            decimation_levels: levels,
        }
    }

    fn device_method(&self, cfg: &ParamValues) -> Option<FuseMethod> {
        Some(FuseMethod::Laplacian {
            levels: self.tile_support(cfg).decimation_levels,
            range_projection: range_projection::requested(cfg)
                .then(|| range_projection::radius_setting(cfg)),
        })
    }

    /// A level-0 score sums `|L|` (at most 65535) over a `(2r + 1)`-square
    /// window of every channel.
    fn heat_scale(&self, cfg: &ParamValues, samples_per_pixel: u32) -> Option<f64> {
        let levels = cfg
            .get("levels")
            .and_then(ParamValue::as_i64)
            .map(|levels| levels.max(0) as u32)?;
        Some(window_score_ceiling(
            samples_per_pixel,
            &[score_radius(levels, 0)],
        ))
    }
}

impl Laplacian {
    /// Fuses frames read as `S` into a composite of `O` samples.
    fn fuse_as<S: Sample, O: Sample>(
        &self,
        ctx: &TileCtx<'_>,
        cfg: &ParamValues,
    ) -> Result<TileOutput<O>, AlgorithmError> {
        crate::params::validate(self.params(), cfg)?;
        let levels = cfg
            .get("levels")
            .and_then(ParamValue::as_i64)
            .ok_or_else(|| missing_key("laplacian", "levels"))? as u32;
        let gate_t = featureless_smoothing(cfg);

        let rect = ctx.rect();
        let width = rect.width;
        let height = rect.height;

        let max = max_levels(width, height);
        if levels > max {
            return Err(AlgorithmError::Failed {
                algorithm: "laplacian".to_string(),
                detail: format!(
                    "read rect {width}x{height} supports at most {max} levels, requested {levels}"
                ),
            });
        }

        let frame_count = ctx.frame_count();
        let spp = ctx.samples_per_pixel()?;
        let spp_usize = spp as usize;
        let projecting = range_projection::requested(cfg);
        if projecting {
            range_projection::check_channels(spp)?;
        }
        let mut range = projecting
            .then(|| SmoothedRange::new(width, height, range_projection::radius_setting(cfg)));

        // Frame 0's pyramid seeds the running best -- streaming, never
        // `frame_count` pyramids at once.
        let mut running: Option<Running> = None;
        // One set of buffers per tile: the pyramid of the previous frame is
        // rebuilt in place, and the score sweeps share their scratch.
        let mut spare: Option<Pyramid> = None;
        let mut scratch: Vec<f32> = Vec::new();
        let mut score_scratch = ScoreScratch::default();
        let mut current_score: Vec<f32> = Vec::new();
        ctx.for_each_frame_as::<S>(|f, samples, covered| {
            if let Some(range) = range.as_mut() {
                range.fold(samples, covered);
            }
            let current = build_reusing(
                samples,
                width,
                height,
                spp,
                levels,
                spare.take(),
                &mut scratch,
            )
            .map_err(algorithm_error("laplacian"))?;
            let masks = covered.map(|covered| EligibleMasks::new(covered, width, height, levels));

            let Some(run) = running.as_mut() else {
                let mut best = current;
                let mut best_scores: Vec<Vec<f32>> = best
                    .levels()
                    .iter()
                    .enumerate()
                    .map(|(k, plane)| {
                        let mut scores = Vec::new();
                        score_plane_into(
                            plane,
                            score_radius(levels, k as u32),
                            &mut score_scratch,
                            &mut scores,
                        );
                        scores
                    })
                    .collect();
                let mut winner: Vec<Vec<u16>> = best_scores
                    .iter()
                    .map(|scores| vec![0u16; scores.len()])
                    .collect();

                // Ascending frame order, `f64`, per the residual rule above.
                // Frame 0's own contribution is the seed.
                let mut residual_sum: Vec<f64> = best
                    .residual()
                    .data()
                    .iter()
                    .map(|&value| f64::from(value))
                    .collect();
                let mut residual_count = vec![1u32; residual_sum.len()];

                // An ineligible frame 0 must not seed the running best: its
                // pixels start as "no source" with zero coefficients and a
                // `-inf` score.
                if let Some(masks) = &masks {
                    for k in 0..levels as usize {
                        for (p, &ok) in masks.levels[k].iter().enumerate() {
                            if !ok {
                                best_scores[k][p] = f32::NEG_INFINITY;
                                winner[k][p] = NO_SOURCE;
                                best.level_mut(k).data_mut()[p * spp_usize..(p + 1) * spp_usize]
                                    .fill(0.0);
                            }
                        }
                    }
                    for (i, count) in residual_count.iter_mut().enumerate() {
                        if !masks.residual[i / spp_usize] {
                            residual_sum[i] = 0.0;
                            *count = 0;
                        }
                    }
                }
                let gate = (gate_t > 0.0).then(|| {
                    let mut sums = GateSums::new(winner[0].len(), spp_usize);
                    let plane = best.levels()[0].data();
                    for (p, samples) in plane.chunks_exact(spp_usize).enumerate() {
                        if winner[0][p] != NO_SOURCE {
                            sums.add(p, best_scores[0][p], samples);
                        }
                    }
                    sums
                });
                running = Some(Running {
                    best,
                    best_scores,
                    winner,
                    residual_sum,
                    residual_count,
                    gate,
                });
                return Ok(());
            };

            for (i, (sum, &value)) in run
                .residual_sum
                .iter_mut()
                .zip(current.residual().data().iter())
                .enumerate()
            {
                if masks.as_ref().is_none_or(|m| m.residual[i / spp_usize]) {
                    *sum += f64::from(value);
                    run.residual_count[i] += 1;
                }
            }

            for k in 0..levels as usize {
                let current_level = &current.levels()[k];
                score_plane_into(
                    current_level,
                    score_radius(levels, k as u32),
                    &mut score_scratch,
                    &mut current_score,
                );
                for (p, &score) in current_score.iter().enumerate() {
                    if masks.as_ref().is_some_and(|m| !m.levels[k][p]) {
                        continue;
                    }
                    if k == 0
                        && let Some(sums) = run.gate.as_mut()
                    {
                        let samples = &current_level.data()[p * spp_usize..(p + 1) * spp_usize];
                        sums.add(p, score, samples);
                    }
                    // Strictly greater: frame 0 (or the lowest-indexed
                    // frame reaching this score first) wins an exact tie.
                    if score > run.best_scores[k][p] {
                        let src = &current_level.data()[p * spp_usize..(p + 1) * spp_usize];
                        let dst_level = run.best.level_mut(k);
                        dst_level.data_mut()[p * spp_usize..(p + 1) * spp_usize]
                            .copy_from_slice(src);
                        run.best_scores[k][p] = score;
                        run.winner[k][p] = f as u16;
                    }
                }
            }
            spare = Some(current);
            Ok(())
        })?;
        let Running {
            mut best,
            best_scores,
            winner,
            residual_sum,
            residual_count,
            gate,
        } = running.expect("samples_per_pixel succeeded, so frame 0 seeded the running best");

        for (out, (sum, &count)) in best
            .residual_mut()
            .data_mut()
            .iter_mut()
            .zip(residual_sum.iter().zip(&residual_count))
        {
            *out = if count == 0 {
                0.0
            } else {
                (*sum / f64::from(count)) as f32
            };
        }

        // Gated pixels take the mean; winners and scores stay the argmax.
        if let Some(sums) = &gate {
            let finest = best.level_mut(0).data_mut();
            for (p, out) in finest.chunks_exact_mut(spp_usize).enumerate() {
                if let Some(mean) = sums.smooth(p, best_scores[0][p], gate_t) {
                    out.iter_mut().zip(mean).for_each(|(o, v)| *o = v);
                }
            }
        }

        let collapsed = best.into_collapsed();
        let mut samples: Vec<O> = collapsed.data().iter().map(|&v| O::narrow(v)).collect();
        if let Some(range) = &mut range {
            range.apply(&mut samples);
        }

        // Level-0 winner is the Z-Map; `levels >= 1` is enforced by the
        // schema, so `winner` always has at least one entry.
        let zmap = winner
            .into_iter()
            .next()
            .expect("levels >= 1 (enforced by the schema) guarantees a level-0 winner plane");
        crate::zmap::validate_tile(&zmap, frame_count as u32)
            .map_err(algorithm_error("laplacian"))?;

        Ok(TileOutput {
            tile: Tile {
                rect,
                samples_per_pixel: spp,
                samples,
            },
            zmap,
            sharpness: Some(Sharpness::Score(best_scores.into_iter().next().expect(
                "levels >= 1 (enforced by the schema) guarantees a level-0 score plane",
            ))),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fuse::build;
    use crate::fuse::sharpness::eligible;
    use crate::fuse::test_support::{checkerboard, tile_of};
    use crate::test_algorithms::MemStack;
    use crate::tile::Rect;
    use crate::tile::plan::TilePlan;

    fn cfg_with_levels(levels: i64) -> ParamValues {
        let mut cfg = ParamValues::new();
        cfg.insert("levels".to_string(), ParamValue::Int(levels));
        cfg
    }

    fn flat(width: u32, height: u32, spp: u32, value: u16) -> Vec<u16> {
        vec![value; width as usize * height as usize * spp as usize]
    }

    #[test]
    fn auto_levels_are_capped_by_tile_geometry() {
        let algo = Laplacian;
        let hook = algo.params()[0]
            .auto
            .clone()
            .expect("levels has an auto hook");

        let ctx_64 = StackContext::new(8, 64, 64, 3);
        assert_eq!(hook(&ctx_64), ParamValue::Int(4));

        let ctx_512 = StackContext::new(8, 512, 512, 3);
        assert_eq!(hook(&ctx_512), ParamValue::Int(5));

        let ctx_reference = StackContext::new(61, 8192, 5464, 3);
        assert_eq!(hook(&ctx_reference), ParamValue::Int(5));
    }

    #[test]
    fn auto_levels_always_plan() {
        let algo = Laplacian;
        let hook = algo.params()[0]
            .auto
            .clone()
            .expect("levels has an auto hook");

        for &(frame_count, w, h) in &[(8usize, 64u32, 64u32), (8, 512, 512), (61, 8192, 5464)] {
            let ctx = StackContext::new(frame_count, w, h, 3);
            let ParamValue::Int(levels) = hook(&ctx) else {
                panic!("auto must produce an Int")
            };
            TilePlan::new(w, h, DEFAULT_TILE_SIZE, levels as u32).unwrap_or_else(|e| {
                panic!("auto-proposed levels={levels} must plan for {w}x{h}: {e}")
            });
        }
    }

    #[test]
    fn levels_the_window_offers_always_plan() {
        let algo = Laplacian;
        let desc = &algo.params()[0];

        for &(w, h, bound) in &[
            (64u32, 64u32, 4i64),
            (512, 512, 7),
            (300, 7000, 6),
            (8192, 5464, 10),
        ] {
            let ctx = StackContext::new(8, w, h, 3);
            let ParamKind::Int { min, max } = desc.kind_for(Some(&ctx)) else {
                panic!("levels is an Int")
            };
            assert_eq!((min, max), (1, bound), "{w}x{h}");

            for levels in min..=max {
                let support = algo.tile_support(&cfg_with_levels(levels));
                let plan = TilePlan::new(w, h, support.default_tile_size(), support)
                    .unwrap_or_else(|e| panic!("levels={levels} must plan for {w}x{h}: {e}"));
                for tile in plan.tiles() {
                    let read = tile.read();
                    assert!(
                        i64::from(max_levels(read.width, read.height)) >= levels,
                        "tile {} read {}x{} cannot carry levels={levels} on {w}x{h}",
                        tile.index(),
                        read.width,
                        read.height
                    );
                }
            }
        }
    }

    #[test]
    fn every_parameter_the_implementation_reads_is_declared() {
        // `fuse` reads exactly one key, "levels" -- omitting it from an
        // otherwise-valid `cfg` must be a named error, never a panic, which
        // is what proves the implementation never reaches past its own
        // declared schema.
        let algo = Laplacian;
        let (rect_, tiles) = {
            let (w, h, spp) = (8u32, 8u32, 3u32);
            (
                Rect::new(0, 0, w, h),
                vec![tile_of(w, h, spp, flat(w, h, spp, 100))],
            )
        };
        let ctx = TileCtx::new(rect_, &tiles);
        let err = algo.fuse(&ctx, &ParamValues::new()).unwrap_err();
        match err {
            AlgorithmError::Failed { algorithm, detail } => {
                assert_eq!(algorithm, "laplacian");
                assert!(detail.contains("levels"));
            }
            other => panic!("expected AlgorithmError::Failed naming `levels`, got {other:?}"),
        }
    }

    #[test]
    fn a_read_rect_too_small_for_the_requested_depth_is_a_named_error() {
        let algo = Laplacian;
        let (w, h, spp) = (8u32, 8u32, 3u32);
        // max_levels(8, 8) == 1, so levels=3 must be refused by name.
        let tiles = vec![tile_of(w, h, spp, flat(w, h, spp, 100))];
        let ctx = TileCtx::new(Rect::new(0, 0, w, h), &tiles);
        let err = algo.fuse(&ctx, &cfg_with_levels(3)).unwrap_err();
        match err {
            AlgorithmError::Failed { algorithm, detail } => {
                assert_eq!(algorithm, "laplacian");
                assert!(detail.contains('1'), "must name the actual max: {detail}");
                assert!(
                    detail.contains('3'),
                    "must name the requested depth: {detail}"
                );
            }
            other => panic!("expected AlgorithmError::Failed, got {other:?}"),
        }
    }

    #[test]
    fn identical_frames_tie_break_to_the_lowest_index() {
        let algo = Laplacian;
        let (w, h, spp) = (16u32, 16u32, 3u32);
        let content = checkerboard(w, h, spp);
        let tiles = vec![
            tile_of(w, h, spp, content.clone()),
            tile_of(w, h, spp, content.clone()),
            tile_of(w, h, spp, content),
        ];
        let ctx = TileCtx::new(Rect::new(0, 0, w, h), &tiles);
        let out = algo.fuse(&ctx, &cfg_with_levels(1)).unwrap();
        assert!(
            out.zmap.iter().all(|&index| index == 0),
            "identical frames must tie-break to frame 0 everywhere"
        );
    }

    #[test]
    fn a_single_frame_stack_round_trips_and_wins_everywhere() {
        let algo = Laplacian;
        let (w, h, spp) = (16u32, 16u32, 3u32);
        let content = checkerboard(w, h, spp);
        let tiles = vec![tile_of(w, h, spp, content.clone())];
        let ctx = TileCtx::new(Rect::new(0, 0, w, h), &tiles);
        let out = algo.fuse(&ctx, &cfg_with_levels(2)).unwrap();
        assert!(out.zmap.iter().all(|&index| index == 0));
        assert_eq!(
            out.tile.samples, content,
            "a one-frame stack's composite must round-trip the input bit-identically"
        );
    }

    #[test]
    fn the_sharpest_frame_wins_everywhere() {
        let algo = Laplacian;
        let (w, h, spp) = (16u32, 16u32, 3u32);
        let flat_a = flat(w, h, spp, 30000);
        let sharp = checkerboard(w, h, spp);
        let flat_c = flat(w, h, spp, 30000);
        let tiles = vec![
            tile_of(w, h, spp, flat_a),
            tile_of(w, h, spp, sharp),
            tile_of(w, h, spp, flat_c),
        ];
        let ctx = TileCtx::new(Rect::new(0, 0, w, h), &tiles);
        let out = algo.fuse(&ctx, &cfg_with_levels(1)).unwrap();
        assert!(
            out.zmap.iter().all(|&index| index == 1),
            "the only frame with detail must win every pixel"
        );
    }

    #[test]
    fn score_reaches_exactly_the_window_radius() {
        // A single-pixel impulse in an otherwise-zero Laplacian level: the
        // windowed score at radius `r` must be nonzero at every pixel within
        // Chebyshev distance `r` of the impulse, and exactly zero everywhere
        // farther away -- the anti-speckle property the windowed score
        // buys, checked at both radius 1 and radius 8 on a plane large
        // enough for radius 8's full exclusion zone.
        let (width, height, spp) = (33u32, 33u32, 1u32);
        let (cx, cy) = (16u32, 16u32);
        let mut data = vec![0.0f32; (width * height) as usize];
        data[(cy * width + cx) as usize] = 100.0;
        let level = Plane::from_u16(&flat(width, height, spp, 0), width, height, spp).unwrap();
        // Rebuild with the impulse: `Plane` has no public constructor
        // taking `f32` data directly, so round-trip through `data_mut`.
        let mut level = level;
        level.data_mut().copy_from_slice(&data);

        for &r in &[1u32, 8u32] {
            let scores = score_plane(&level, r);
            for y in 0..height {
                for x in 0..width {
                    let dist = (x as i64 - cx as i64)
                        .unsigned_abs()
                        .max((y as i64 - cy as i64).unsigned_abs())
                        as u32;
                    let score = scores[(y * width + x) as usize];
                    if dist <= r {
                        assert!(
                            score > 0.0,
                            "radius {r}: pixel ({x},{y}) at Chebyshev distance {dist} must see \
                             the impulse"
                        );
                    } else {
                        assert_eq!(
                            score, 0.0,
                            "radius {r}: pixel ({x},{y}) at Chebyshev distance {dist} must not \
                             see the impulse"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn selection_reach_fits_the_measured_margin() {
        // The load-bearing inequality the "Tiling"
        // rustdoc states: every level's selection cone must fit inside the
        // margin the tile planner actually guarantees, at every level
        // count -- not just the shipped `levels = 5`. A later change to
        // `SCORE_RADIUS` or to the per-level derivation that breaks this
        // must fail here, loudly, rather than silently break the tiled
        // Z-Map equality.
        for levels in 1..=MAX_LEVELS {
            let margin = crate::tile::plan::margin_for_levels(levels);
            let build_reach = 2 * ((1u32 << levels) - 1);
            for k in 0..levels {
                let radius = score_radius(levels, k);
                let cone = build_reach + (radius << k);
                assert!(
                    cone <= margin,
                    "levels={levels} level={k}: cone {cone} (build reach {build_reach} + \
                     radius {radius} << {k}) exceeds margin_for_levels({levels}) = {margin}"
                );
            }
        }
    }

    fn fuse_masked(
        tiles: &[Tile],
        coverage: &[Option<Vec<bool>>],
        levels: i64,
        w: u32,
        h: u32,
    ) -> TileOutput {
        let ctx = TileCtx::new(Rect::new(0, 0, w, h), tiles).with_coverage(coverage);
        Laplacian.fuse(&ctx, &cfg_with_levels(levels)).unwrap()
    }

    fn columns_uncovered_below(w: u32, h: u32, border: u32) -> Option<Vec<bool>> {
        Some(
            (0..h)
                .flat_map(|_| (0..w).map(move |x| x >= border))
                .collect(),
        )
    }

    #[test]
    fn working_bytes_per_pixel_are_pinned() {
        let cfg = cfg_with_levels(5);
        assert_eq!(
            Laplacian.working_bytes_per_pixel(&cfg, 3, SampleFormat::U16),
            65
        );
        assert_eq!(
            Laplacian.working_bytes_per_pixel(&cfg, 1, SampleFormat::U16),
            35
        );
    }

    #[test]
    fn f32_output_adds_two_bytes_per_sample_to_the_working_bytes() {
        let cfg = cfg_with_levels(5);
        for spp in [1, 3] {
            let u16_bytes = Laplacian.working_bytes_per_pixel(&cfg, spp, SampleFormat::U16);
            let f32_bytes = Laplacian.working_bytes_per_pixel(&cfg, spp, SampleFormat::F32);
            assert_eq!(f32_bytes - u16_bytes, 2 * u64::from(spp));
        }
    }

    #[test]
    fn tile_support_covers_the_composite_cone() {
        for (levels, reach, margin) in [(3i64, 32, 32), (4, 68, 80), (5, 140, 160)] {
            let support = Laplacian.tile_support(&cfg_with_levels(levels));
            assert_eq!(support.reach_px, reach, "levels {levels}");
            assert_eq!(support.decimation_levels, levels as u32);
            assert_eq!(support.margin(), margin, "levels {levels}");
        }
        for levels in 1..=MAX_LEVELS {
            let support = Laplacian.tile_support(&cfg_with_levels(i64::from(levels)));
            assert!(support.margin() >= support.reach_px);
            assert!(support.margin() >= margin_for_levels(levels));
        }
        assert_eq!(
            Laplacian
                .tile_support(&cfg_with_levels(5))
                .default_tile_size(),
            704
        );
    }

    #[test]
    fn level_reaches_follow_the_cone_derivation() {
        let reaches: Vec<u32> = (0..5).map(|k| level_reach(5, k)).collect();
        assert_eq!(reaches, vec![8, 12, 18, 38, 78]);
        assert_eq!(residual_reach(5), 62);
        let reaches: Vec<u32> = (0..3).map(|k| level_reach(3, k)).collect();
        assert_eq!(reaches, vec![8, 12, 18]);
    }

    #[test]
    fn a_frame_with_an_uncovered_border_wins_only_beyond_the_reach() {
        let (w, h, spp, border) = (160u32, 128u32, 1u32, 20u32);
        for levels in [3i64, 5] {
            let tiles = [
                tile_of(w, h, spp, flat(w, h, spp, 30000)),
                tile_of(w, h, spp, checkerboard(w, h, spp)),
            ];
            let masks = [None, columns_uncovered_below(w, h, border)];
            let out = fuse_masked(&tiles, &masks, levels, w, h);
            let reach = level_reach(levels as u32, 0);
            for y in 0..h {
                for x in 0..w {
                    let expected = u16::from(x >= border + reach);
                    assert_eq!(
                        out.zmap[(y * w + x) as usize],
                        expected,
                        "levels {levels} at ({x}, {y})"
                    );
                }
            }
        }
    }

    #[test]
    fn the_residual_averages_only_the_eligible_frames() {
        let (w, h, spp) = (256u32, 128u32, 1u32);
        let tiles = [
            tile_of(w, h, spp, flat(w, h, spp, 10000)),
            tile_of(w, h, spp, flat(w, h, spp, 50000)),
        ];
        let masks = [None, columns_uncovered_below(w, h, 16)];
        let out = fuse_masked(&tiles, &masks, 5, w, h);
        let at = |x: u32| out.tile.samples[(64 * w + x) as usize];
        for x in 0..16 {
            assert!(at(x).abs_diff(10000) <= 1, "uncovered edge at x {x}");
        }
        for x in 160..w {
            assert!(at(x).abs_diff(30000) <= 1, "both frames at x {x}");
        }
    }

    const CONSTANT_TRIPLES: [[u16; 3]; 3] = [[40001; 3], [39835, 49858, 60138], [73, 3073, 5001]];

    fn constant_tiles(triple: [u16; 3], count: usize, w: u32, h: u32) -> Vec<Tile> {
        let samples: Vec<u16> = triple
            .iter()
            .copied()
            .cycle()
            .take((w * h * 3) as usize)
            .collect();
        (0..count)
            .map(|_| tile_of(w, h, 3, samples.clone()))
            .collect()
    }

    fn assert_every_sample_is(out: &TileOutput, triple: [u16; 3], context: &str) {
        for (i, &sample) in out.tile.samples.iter().enumerate() {
            assert_eq!(sample, triple[i % 3], "{context}: sample {i}");
        }
    }

    /// The (frame count, side, levels) cases of the constant-stack claims: the
    /// drift needs many frames of a value, not large frames, so the 999-frame
    /// case runs on the smallest plane that holds three levels.
    const CONSTANT_CASES: [(usize, u32, i64); 3] = [(1, 128, 5), (61, 128, 5), (999, 32, 3)];

    #[test]
    fn constant_stack_exports_the_constant() {
        for triple in CONSTANT_TRIPLES {
            for (n, side, levels) in CONSTANT_CASES {
                let tiles = constant_tiles(triple, n, side, side);
                let ctx = TileCtx::new(Rect::new(0, 0, side, side), &tiles);
                let out = Laplacian.fuse(&ctx, &cfg_with_levels(levels)).unwrap();
                assert_every_sample_is(&out, triple, &format!("{triple:?} at {n} frames"));
            }
        }
    }

    #[test]
    fn constant_stack_masked_exports_the_constant() {
        for triple in CONSTANT_TRIPLES {
            for (n, side, levels) in CONSTANT_CASES {
                let tiles = constant_tiles(triple, n, side, side);
                let coverage: Vec<Option<Vec<bool>>> = (0..n)
                    .map(|f| {
                        if f % 2 == 1 {
                            columns_uncovered_below(side, side, 16)
                        } else {
                            None
                        }
                    })
                    .collect();
                let out = fuse_masked(&tiles, &coverage, levels, side, side);
                assert_every_sample_is(&out, triple, &format!("{triple:?} masked at {n} frames"));
            }
        }
    }

    #[test]
    fn an_ineligible_first_frame_does_not_seed_the_selection() {
        let (w, h, spp) = (16u32, 16u32, 3u32);
        let content = checkerboard(w, h, spp);
        let tiles = [
            tile_of(w, h, spp, flat(w, h, spp, 12345)),
            tile_of(w, h, spp, content.clone()),
        ];
        let none = Some(vec![false; (w * h) as usize]);
        let out = fuse_masked(&tiles, &[none, None], 2, w, h);
        assert!(out.zmap.iter().all(|&z| z == 1));
        assert_eq!(out.tile.samples, content);
    }

    #[test]
    fn a_pixel_with_no_eligible_frame_is_no_source_with_zero_samples() {
        let (w, h, spp) = (16u32, 16u32, 3u32);
        let tiles = [
            tile_of(w, h, spp, checkerboard(w, h, spp)),
            tile_of(w, h, spp, flat(w, h, spp, 999)),
        ];
        let none = Some(vec![false; (w * h) as usize]);
        let out = fuse_masked(&tiles, &[none.clone(), none], 2, w, h);
        assert!(out.zmap.iter().all(|&z| z == crate::zmap::NO_SOURCE));
        assert!(out.tile.samples.iter().all(|&s| s == 0));
    }

    #[test]
    fn full_coverage_masks_reproduce_the_unmasked_output() {
        let (w, h, spp) = (32u32, 32u32, 3u32);
        let tiles = [
            tile_of(w, h, spp, checkerboard(w, h, spp)),
            tile_of(w, h, spp, flat(w, h, spp, 31000)),
            tile_of(w, h, spp, checkerboard(w, h, spp)),
        ];
        let plain = Laplacian
            .fuse(
                &TileCtx::new(Rect::new(0, 0, w, h), &tiles),
                &cfg_with_levels(3),
            )
            .unwrap();
        let full = Some(vec![true; (w * h) as usize]);
        let masked = fuse_masked(&tiles, &[full.clone(), full.clone(), full], 3, w, h);
        assert_eq!(masked.tile.samples, plain.tile.samples);
        assert_eq!(masked.zmap, plain.zmap);
    }

    #[test]
    fn eligible_masks_follow_the_pyramid_dimensions() {
        for (w, h, levels) in [(75u32, 47u32, 3u32), (355, 227, 5)] {
            let covered = vec![true; (w * h) as usize];
            let masks = EligibleMasks::new(&covered, w, h, levels);
            let pyramid = build(&vec![0u16; (w * h) as usize], w, h, 1, levels).unwrap();
            assert_eq!(masks.levels.len(), levels as usize);
            for (mask, plane) in masks.levels.iter().zip(pyramid.levels()) {
                assert_eq!(mask.len(), (plane.width() * plane.height()) as usize);
            }
            let residual = pyramid.residual();
            assert_eq!(
                masks.residual.len(),
                (residual.width() * residual.height()) as usize
            );
        }
    }

    #[test]
    fn eligible_masks_from_one_distance_match_per_level_erosion() {
        let mut state = 0x2545_f491u32;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state
        };
        for (w, h) in [(37u32, 21u32), (64, 64)] {
            let len = (w * h) as usize;
            let mut holes: Vec<bool> = (0..len).map(|_| next() % 100 >= 2).collect();
            // Every fifth row of the right column and one pixel of the left column are uncovered.
            for y in 0..h {
                holes[(y * w + w - 1) as usize] = y % 5 != 0;
            }
            holes[(h / 2 * w) as usize] = false;
            for covered in [vec![true; len], vec![false; len], holes] {
                for levels in 1..=max_levels(w, h).min(MAX_LEVELS) {
                    let masks = EligibleMasks::new(&covered, w, h, levels);
                    let per_level = |reach: u32, k: u32| {
                        let eroded = eligible(&covered, w, h, reach);
                        let (lw, lh) = (w.div_ceil(1 << k), h.div_ceil(1 << k));
                        let mut out = Vec::new();
                        for y in 0..lh {
                            for x in 0..lw {
                                let (sx, sy) = (
                                    clamp_edge(i64::from(x) << k, w),
                                    clamp_edge(i64::from(y) << k, h),
                                );
                                out.push(eroded[(sy * w + sx) as usize]);
                            }
                        }
                        out
                    };
                    for k in 0..levels {
                        assert!(
                            masks.levels[k as usize] == per_level(level_reach(levels, k), k),
                            "{w}x{h} levels {levels} level {k}"
                        );
                    }
                    assert!(
                        masks.residual == per_level(residual_reach(levels), levels),
                        "{w}x{h} levels {levels} residual"
                    );
                }
            }
        }
    }

    #[test]
    fn score_radius_halves_with_level() {
        // levels = 5: headroom = 96 - 62 = 34, so W = min(6, 34) = 6
        // (unclamped), and r_k = max(1, W >> k) halves each level.
        assert_eq!(
            (0..5u32).map(|k| score_radius(5, k)).collect::<Vec<_>>(),
            vec![6, 3, 1, 1, 1]
        );
        // levels = 1: headroom = margin_for_levels(1) - 2*(2^1 - 1) = 4 - 2
        // = 2, so the clamp binds: W = min(6, 2) = 2.
        assert_eq!(score_radius(1, 0), 2);
        // levels = 2: headroom = margin_for_levels(2) - 2*(2^2 - 1) = 12 - 6
        // = 6, which equals SCORE_RADIUS: W = 6, and r_1 = 3.
        assert_eq!(score_radius(2, 0), 6);
        assert_eq!(score_radius(2, 1), 3);
    }

    fn textured(w: u32, h: u32, spp: u32, seed: u32) -> Vec<u16> {
        let mut out = Vec::new();
        for y in 0..h {
            for x in 0..w {
                for c in 0..spp {
                    let hash = (x * 7 + y * 13 + c * 5 + seed).wrapping_mul(2654435761u32);
                    out.push((hash >> 16) as u16);
                }
            }
        }
        out
    }

    fn assert_close(actual: f64, expected: f64, context: &str) {
        assert!(
            (actual - expected).abs() <= 1e-6 * expected.abs(),
            "{context}: {actual} against {expected}"
        );
    }

    #[test]
    fn sharpness_heatmap_matches_running_best() {
        let (w, h, levels) = (64u32, 40u32, 2u32);
        for spp in [1u32, 3] {
            let tiles: Vec<Tile> = (1..=3)
                .map(|seed| tile_of(w, h, spp, textured(w, h, spp, seed)))
                .collect();
            let ctx = TileCtx::new(Rect::new(0, 0, w, h), &tiles);
            let out = Laplacian
                .fuse(&ctx, &cfg_with_levels(i64::from(levels)))
                .unwrap();
            let sharpness = out
                .sharpness
                .as_ref()
                .expect("laplacian hands over its scores");
            let planes: Vec<Vec<f32>> = tiles
                .iter()
                .map(|t| {
                    let pyramid = build(&t.samples, w, h, spp, levels).unwrap();
                    score_plane(&pyramid.levels()[0], score_radius(levels, 0))
                })
                .collect();
            for p in 0..(w * h) as usize {
                let expected = planes
                    .iter()
                    .map(|plane| plane[p])
                    .fold(f32::NEG_INFINITY, f32::max);
                assert_close(
                    sharpness.score(p),
                    f64::from(expected),
                    &format!("spp {spp} pixel {p}"),
                );
            }
        }
    }

    #[test]
    fn sharpness_heatmap_ineligible_and_flat() {
        let (w, h, spp) = (16u32, 16u32, 3u32);
        let tiles = [
            tile_of(w, h, spp, checkerboard(w, h, spp)),
            tile_of(w, h, spp, flat(w, h, spp, 999)),
        ];
        let none = Some(vec![false; (w * h) as usize]);
        let out = fuse_masked(&tiles, &[none.clone(), none], 2, w, h);
        let sharpness = out.sharpness.as_ref().unwrap();
        for p in 0..(w * h) as usize {
            assert_eq!(sharpness.score(p), f64::NEG_INFINITY);
            assert_eq!(
                crate::display::preview::heat16(sharpness.score(p), 1.0e6),
                0
            );
        }

        let tiles = constant_tiles([30000; 3], 3, 32, 32);
        let out = Laplacian
            .fuse(
                &TileCtx::new(Rect::new(0, 0, 32, 32), &tiles),
                &cfg_with_levels(3),
            )
            .unwrap();
        let sharpness = out.sharpness.as_ref().unwrap();
        let hottest = (0..32 * 32)
            .map(|p| crate::display::preview::heat16(sharpness.score(p), 1.0e6))
            .max();
        assert_eq!(hottest, Some(0), "a flat stack is cold everywhere");
    }

    #[test]
    fn sharpness_heatmap_scale_is_the_largest_windowed_sum() {
        let cfg = cfg_with_levels(5);
        let side = u64::from(2 * score_radius(5, 0) + 1);
        assert_eq!(
            Laplacian.heat_scale(&cfg, 3),
            Some((65535 * 3 * side * side) as f64)
        );
    }

    /// Signed, fractional, spread over about +-32768: the shape of a
    /// Laplacian level, with values an `f32` running sum cannot add exactly.
    fn signed_plane(w: u32, h: u32, spp: u32, seed: u32) -> Plane {
        let mut plane = Plane::from_u16(&vec![0u16; (w * h * spp) as usize], w, h, spp).unwrap();
        for (i, v) in plane.data_mut().iter_mut().enumerate() {
            let hash = (i as u32 + seed).wrapping_mul(2654435761);
            *v = (hash >> 12) as f32 * 0.0625 * 0.37 - 20000.0;
        }
        plane
    }

    /// The window sum the score is defined by, in `f64`.
    fn exact_score(plane: &Plane, radius: u32) -> Vec<f64> {
        let (w, h, spp) = (plane.width(), plane.height(), plane.samples_per_pixel());
        let r = i64::from(radius);
        let mut out = Vec::new();
        for y in 0..h {
            for x in 0..w {
                let mut acc = 0.0f64;
                for dy in -r..=r {
                    for dx in -r..=r {
                        let (sx, sy) = (
                            clamp_edge(i64::from(x) + dx, w),
                            clamp_edge(i64::from(y) + dy, h),
                        );
                        for c in 0..spp {
                            let i = ((sy * w + sx) * spp + c) as usize;
                            acc += f64::from(plane.data()[i].abs());
                        }
                    }
                }
                out.push(acc);
            }
        }
        out
    }

    /// The nested `f32` window sum, the naive reference.
    fn naive_score(plane: &Plane, radius: u32) -> Vec<f32> {
        let (w, h, spp) = (plane.width(), plane.height(), plane.samples_per_pixel());
        let r = i64::from(radius);
        let mut rows = vec![0.0f32; (w * h) as usize];
        for y in 0..h {
            for x in 0..w {
                let mut acc = 0.0f32;
                for dx in -r..=r {
                    let sx = clamp_edge(i64::from(x) + dx, w);
                    for c in 0..spp {
                        acc += plane.data()[((y * w + sx) * spp + c) as usize].abs();
                    }
                }
                rows[(y * w + x) as usize] = acc;
            }
        }
        let mut out = vec![0.0f32; (w * h) as usize];
        for y in 0..h {
            for x in 0..w {
                let mut acc = 0.0f32;
                for dy in -r..=r {
                    acc += rows[(clamp_edge(i64::from(y) + dy, h) * w + x) as usize];
                }
                out[(y * w + x) as usize] = acc;
            }
        }
        out
    }

    /// Pinned tolerances: against the exact sum the score errs by at most the
    /// input quantization, `(2r+1)^2 * spp * 2^-21`, plus the final rounding
    /// to `f32` (half an ulp, `2^-24` relative); against the naive `f32`
    /// accumulation, which itself errs by up to `68 * 2^-24` relative at
    /// radius 8, by twice that.
    #[test]
    fn running_sum_scores_match_the_exact_and_the_naive_window_sum() {
        for (w, h, spp, radius) in [(37, 29, 3, 8), (37, 29, 1, 1), (41, 23, 3, 0), (5, 3, 3, 8)] {
            let plane = signed_plane(w, h, spp, 7);
            let scores = score_plane(&plane, radius);
            let exact = exact_score(&plane, radius);
            let naive = naive_score(&plane, radius);
            let side = f64::from(2 * radius + 1);
            let quantization = side * side * f64::from(spp) * 2f64.powi(-21);
            for p in 0..scores.len() {
                let err = (f64::from(scores[p]) - exact[p]).abs();
                assert!(
                    err <= quantization + exact[p] * 2f64.powi(-24),
                    "{w}x{h} spp {spp} r {radius} pixel {p}: {} against exact {}",
                    scores[p],
                    exact[p]
                );
                let gap = (f64::from(scores[p]) - f64::from(naive[p])).abs();
                assert!(
                    gap <= quantization + exact[p] * 2.0 * 68.0 * 2f64.powi(-24),
                    "{w}x{h} spp {spp} r {radius} pixel {p}: {} against naive {}",
                    scores[p],
                    naive[p]
                );
            }
        }
    }

    /// A pixel's score depends on its window alone, not on where the row or
    /// column sweep started: a crop reproduces the interior bit for bit.
    #[test]
    fn running_sum_scores_do_not_depend_on_where_the_sweep_starts() {
        let (w, h, spp, radius) = (64u32, 48u32, 3u32, 8u32);
        let plane = signed_plane(w, h, spp, 11);
        let full = score_plane(&plane, radius);
        let (x0, y0, cw, ch) = (13u32, 9u32, 40u32, 31u32);
        let mut crop = Plane::from_u16(&vec![0u16; (cw * ch * spp) as usize], cw, ch, spp).unwrap();
        for y in 0..ch {
            for x in 0..cw {
                for c in 0..spp {
                    crop.data_mut()[((y * cw + x) * spp + c) as usize] =
                        plane.data()[(((y0 + y) * w + x0 + x) * spp + c) as usize];
                }
            }
        }
        let part = score_plane(&crop, radius);
        for y in radius..ch - radius {
            for x in radius..cw - radius {
                assert_eq!(
                    part[(y * cw + x) as usize].to_bits(),
                    full[((y0 + y) * w + x0 + x) as usize].to_bits(),
                    "pixel ({x}, {y}) of the crop"
                );
            }
        }
    }

    /// Reference `score_plane`: clamped window indices on every element, a
    /// fresh buffer per sweep.
    fn clamping_score_plane(level: &Plane, radius: u32) -> Vec<f32> {
        let width = level.width() as usize;
        let height = level.height() as usize;
        let spp = level.samples_per_pixel() as usize;
        let data = level.data();
        let r = radius as usize;

        let mut rows = vec![0i64; width * height];
        let mut magnitude = vec![0i64; width];
        for (src, out) in data
            .chunks_exact(width * spp)
            .zip(rows.chunks_exact_mut(width))
        {
            for (m, pixel) in magnitude.iter_mut().zip(src.chunks_exact(spp)) {
                *m = pixel.iter().map(|&v| quantize_magnitude(v)).sum();
            }
            let mut sum: i64 = (0..=2 * r)
                .map(|i| magnitude[i.saturating_sub(r).min(width - 1)])
                .sum();
            out[0] = sum;
            for x in 1..width {
                sum += magnitude[(x + r).min(width - 1)] - magnitude[(x - 1).saturating_sub(r)];
                out[x] = sum;
            }
        }

        let row = |y: usize| &rows[y * width..(y + 1) * width];
        let mut column = vec![0i64; width];
        for i in 0..=2 * r {
            for (c, &v) in column
                .iter_mut()
                .zip(row(i.saturating_sub(r).min(height - 1)))
            {
                *c += v;
            }
        }
        let scale = 1.0 / (1u32 << SCORE_FRACTION_BITS) as f32;
        let mut scores = Vec::with_capacity(width * height);
        scores.extend(column.iter().map(|&c| c as f32 * scale));
        for y in 1..height {
            let (add, sub) = (row((y + r).min(height - 1)), row((y - 1).saturating_sub(r)));
            for ((c, &a), &s) in column.iter_mut().zip(add).zip(sub) {
                *c += a - s;
            }
            scores.extend(column.iter().map(|&c| c as f32 * scale));
        }
        scores
    }

    fn score_bits(scores: &[f32]) -> Vec<u32> {
        scores.iter().map(|s| s.to_bits()).collect()
    }

    #[test]
    fn score_plane_matches_the_clamping_reference() {
        let mut scratch = ScoreScratch::default();
        let mut out = Vec::new();
        for spp in 1..=4u32 {
            for w in 1..=40u32 {
                for h in [1u32, 2, 3, 4, 9, 17, 37] {
                    let plane = signed_plane(w, h, spp, w + 31 * h);
                    for radius in 0..=16u32 {
                        let want = score_bits(&clamping_score_plane(&plane, radius));
                        let context = format!("{w}x{h} spp {spp} radius {radius}");
                        assert_eq!(score_bits(&score_plane(&plane, radius)), want, "{context}");
                        score_plane_into(&plane, radius, &mut scratch, &mut out);
                        assert_eq!(score_bits(&out), want, "into: {context}");
                    }
                }
            }
        }
    }

    #[test]
    fn score_plane_into_reuses_its_scratch() {
        let (w, h, spp, radius) = (40u32, 37u32, 3u32, 5u32);
        let first = signed_plane(w, h, spp, 1);
        let second = signed_plane(w, h, spp, 2);
        let mut scratch = ScoreScratch::default();
        let mut out = Vec::new();
        score_plane_into(&first, radius, &mut scratch, &mut out);
        let held = |s: &ScoreScratch, out: &Vec<f32>| {
            (
                (s.rows.as_ptr(), s.rows.capacity()),
                (s.magnitude.as_ptr(), s.magnitude.capacity()),
                (s.column.as_ptr(), s.column.capacity()),
                (out.as_ptr(), out.capacity()),
            )
        };
        let before = held(&scratch, &out);

        score_plane_into(&second, radius, &mut scratch, &mut out);

        assert_eq!(held(&scratch, &out), before);
        assert_eq!(
            score_bits(&out),
            score_bits(&score_plane(&second, radius)),
            "second frame"
        );
        assert_ne!(score_bits(&out), score_bits(&score_plane(&first, radius)));
    }

    fn cfg_projecting(levels: i64, on: bool) -> ParamValues {
        let mut cfg = cfg_with_levels(levels);
        cfg.insert("range-projection".to_string(), ParamValue::Bool(on));
        cfg
    }

    fn param(id: &str) -> &'static ParamDesc {
        Laplacian
            .params()
            .iter()
            .find(|d| d.id == id)
            .unwrap_or_else(|| panic!("no laplacian parameter {id}"))
    }

    #[test]
    fn range_projection_is_a_declared_bool_off_by_default() {
        let desc = param("range-projection");
        assert!(matches!(desc.kind, ParamKind::Bool));
        assert_eq!(desc.default, ParamValue::Bool(false));
        assert!(desc.advanced);
        assert_eq!(Laplacian.params()[0].id, "levels");

        for (text, expected) in [("true", true), ("false", false), ("TRUE", true)] {
            assert_eq!(
                ParamValue::parse(desc, text).unwrap(),
                ParamValue::Bool(expected),
                "{text}"
            );
        }
        let violations = ParamValue::parse(desc, "maybe")
            .unwrap_err()
            .into_violations();
        assert!(
            matches!(
                violations.as_slice(),
                [crate::params::ParamViolation::Unparsable { id, kind: "bool", .. }]
                    if id == "range-projection"
            ),
            "{violations:?}"
        );
    }

    #[test]
    fn range_projection_radius_is_an_advanced_int_entry() {
        let desc = param("range-projection-radius");
        assert!(matches!(desc.kind, ParamKind::Int { min: 2, max: 8 }));
        assert_eq!(desc.default, ParamValue::Int(4));
        assert!(desc.advanced);
        assert!(desc.auto.is_none() && desc.stack_max.is_none());
        assert_eq!(desc.enabled_by.as_deref(), Some("range-projection"));
        assert!(param("range-projection").enabled_by.is_none());

        for radius in 2..=8i64 {
            assert_eq!(
                ParamValue::parse(desc, &radius.to_string()).unwrap(),
                ParamValue::Int(radius)
            );
        }
        for (text, value) in [("1", 1.0), ("9", 9.0)] {
            let violations = ParamValue::parse(desc, text).unwrap_err().into_violations();
            assert!(
                matches!(
                    violations.as_slice(),
                    [crate::params::ParamViolation::OutOfRange { id, value: v, min, max }]
                        if id == "range-projection-radius"
                            && (*v, *min, *max) == (value, 2.0, 8.0)
                ),
                "{text}: {violations:?}"
            );
        }
        let violations = ParamValue::parse(desc, "4.5")
            .unwrap_err()
            .into_violations();
        assert!(
            matches!(
                violations.as_slice(),
                [crate::params::ParamViolation::Unparsable { id, kind: "int", .. }]
                    if id == "range-projection-radius"
            ),
            "{violations:?}"
        );
    }

    fn cfg_projecting_at(levels: i64, on: bool, radius: i64) -> ParamValues {
        let mut cfg = cfg_projecting(levels, on);
        cfg.insert(
            "range-projection-radius".to_string(),
            ParamValue::Int(radius),
        );
        cfg
    }

    #[test]
    fn range_projection_widens_the_tile_reach() {
        // The kernel's half-width: 4 sigma of 4.5 px x radius / 4, cut at 20.
        let kernels = [
            (2i64, 9),
            (3, 14),
            (4, 18),
            (5, 20),
            (6, 20),
            (7, 20),
            (8, 20),
        ];
        for (levels, cone) in [(3i64, 32u32), (4, 68), (5, 140)] {
            for (radius, kernel) in kernels {
                let reach = cone + kernel;
                let on = Laplacian.tile_support(&cfg_projecting_at(levels, true, radius));
                assert_eq!(
                    (on.reach_px, on.margin()),
                    (reach, reach.next_multiple_of(1 << levels)),
                    "on, {levels} levels, radius {radius}"
                );
                assert_eq!(on.decimation_levels, levels as u32);
            }
        }
        // The default radius; at 5 levels the margin stays at 160 px.
        for (levels, reach, margin) in [(3i64, 50, 56), (4, 86, 96), (5, 158, 160)] {
            let on = Laplacian.tile_support(&cfg_projecting(levels, true));
            assert_eq!((on.reach_px, on.margin()), (reach, margin), "on, {levels}");
        }
        for (levels, reach, margin) in [(3i64, 32, 32), (4, 68, 80), (5, 140, 160)] {
            for cfg in [
                cfg_with_levels(levels),
                cfg_projecting(levels, false),
                cfg_projecting_at(levels, false, 2),
                cfg_projecting_at(levels, false, 8),
            ] {
                let off = Laplacian.tile_support(&cfg);
                assert_eq!(
                    (off.reach_px, off.margin()),
                    (reach, margin),
                    "off, {levels}"
                );
            }
        }
    }

    fn both_outputs(ctx: &TileCtx<'_>, cfg: &ParamValues) -> (TileOutput, TileOutput<f32>) {
        (
            Laplacian.fuse(ctx, cfg).unwrap(),
            Laplacian.fuse_f32(ctx, cfg).unwrap(),
        )
    }

    #[test]
    fn range_projection_off_matches_an_absent_param_on_every_layout() {
        let (w, h) = (64u32, 64u32);
        for spp in [1u32, 2, 3, 4] {
            let frames: Vec<Vec<u16>> = (1..=3).map(|seed| textured(w, h, spp, seed)).collect();
            let wide: Vec<Vec<f32>> = frames
                .iter()
                .map(|f| f.iter().map(|&v| f32::from(v)).collect())
                .collect();
            let narrow = MemStack::new(w, h, spp, frames.clone());
            let widened = MemStack::new(w, h, spp, wide);
            let tiles: Vec<Tile> = frames
                .iter()
                .map(|f| tile_of(w, h, spp, f.clone()))
                .collect();
            let masks = [None, columns_uncovered_below(w, h, 9), None];
            let rect = Rect::new(0, 0, w, h);
            let readers: [(&str, TileCtx<'_>); 4] = [
                ("u16", TileCtx::on_demand(rect, 3, spp, &narrow)),
                ("f32", TileCtx::on_demand(rect, 3, spp, &widened)),
                ("resident", TileCtx::new(rect, &tiles)),
                ("masked", TileCtx::new(rect, &tiles).with_coverage(&masks)),
            ];
            for (input, ctx) in &readers {
                let absent = both_outputs(ctx, &cfg_with_levels(3));
                let off = both_outputs(ctx, &cfg_projecting(3, false));
                assert!(absent.0 == off.0, "{input} {spp} channels: u16 output");
                assert!(absent.1 == off.1, "{input} {spp} channels: f32 output");
            }
        }
    }

    /// A bright disc of radius 10 at (`cx`, `cy`) on dark ground, in three
    /// gray frames of `spp` equal samples per pixel: sharp in frame 0,
    /// box-blurred by 6 and 14 px in the others.
    fn ring_stack(size: u32, cx: u32, cy: u32, spp: usize) -> MemStack<u16> {
        let side = size as i64;
        let sharp: Vec<f32> = (0..side * side)
            .map(|p| {
                let (dx, dy) = (p % side - i64::from(cx), p / side - i64::from(cy));
                if dx * dx + dy * dy <= 100 {
                    60000.0
                } else {
                    20000.0
                }
            })
            .collect();
        let blur = |plane: &[f32], radius: i64, horizontal: bool| -> Vec<f32> {
            (0..side * side)
                .map(|p| {
                    let (x, y) = (p % side, p / side);
                    let sum: f32 = (-radius..=radius)
                        .map(|d| {
                            let (sx, sy) = if horizontal { (x + d, y) } else { (x, y + d) };
                            plane[(sy.clamp(0, side - 1) * side + sx.clamp(0, side - 1)) as usize]
                        })
                        .sum();
                    sum / (2 * radius + 1) as f32
                })
                .collect()
        };
        let frames = [
            sharp.clone(),
            blur(&blur(&sharp, 6, true), 6, false),
            blur(&blur(&sharp, 14, true), 14, false),
        ]
        .iter()
        .map(|plane| {
            plane
                .iter()
                .flat_map(|&v| vec![v.round() as u16; spp])
                .collect()
        })
        .collect();
        MemStack::new(size, size, spp as u32, frames)
    }

    #[test]
    fn range_projection_reads_each_frame_once() {
        let (size, rect) = (96u32, Rect::new(0, 0, 96, 96));
        let stack = ring_stack(size, 48, 48, 3);
        let off = cfg_projecting(3, false);
        let on = cfg_projecting(3, true);

        for cfg in [cfg_with_levels(3), off.clone(), on.clone()] {
            let ctx = TileCtx::on_demand(rect, 3, 3, &stack);
            Laplacian.fuse(&ctx, &cfg).unwrap();
            assert_eq!(ctx.frames_read(), 3, "u16 output");
            let ctx = TileCtx::on_demand(rect, 3, 3, &stack);
            Laplacian.fuse_f32(&ctx, &cfg).unwrap();
            assert_eq!(ctx.frames_read(), 3, "f32 output");
        }
        // Held per pixel while on: the lowest and highest smoothed luma, one
        // luma plane, the smoothing's scratch, the coverage's denominator and
        // the fully covered one.
        let planes = 6 * size_of::<f32>() as u64;
        for (spp, bytes) in [(1, 35), (2, 50), (3, 65), (4, 80)] {
            assert_eq!(
                Laplacian.working_bytes_per_pixel(&off, spp, SampleFormat::U16),
                bytes
            );
            assert_eq!(
                Laplacian.working_bytes_per_pixel(&on, spp, SampleFormat::U16),
                bytes + planes
            );
        }

        let ctx = TileCtx::on_demand(rect, 3, 3, &stack);
        let projected = Laplacian.fuse(&ctx, &on).unwrap();
        let ctx = TileCtx::on_demand(rect, 3, 3, &stack);
        assert!(
            projected.tile.samples != Laplacian.fuse(&ctx, &off).unwrap().tile.samples,
            "the stack is corrected"
        );
    }

    fn bits(samples: &[f32]) -> Vec<u32> {
        samples.iter().map(|v| v.to_bits()).collect()
    }

    /// Coverage of a `size`-square frame: the pixels `inside` holds.
    fn coverage(size: u32, inside: impl Fn(u32, u32) -> bool) -> Vec<bool> {
        (0..size * size)
            .map(|p| inside(p % size, p / size))
            .collect()
    }

    /// The bits of `composite` after the correction over `frames` under `masks`.
    fn corrected<S: Sample>(
        size: u32,
        frames: &[Vec<S>],
        masks: &[Option<Vec<bool>>],
        composite: &[f32],
    ) -> Vec<u32> {
        let mut range = SmoothedRange::new(size, size, 4);
        for (frame, mask) in frames.iter().zip(masks) {
            range.fold(frame, mask.as_deref());
        }
        let mut out = composite.to_vec();
        range.apply(&mut out);
        bits(&out)
    }

    /// `frames` with `value` in every sample their mask leaves uncovered.
    fn outside<S: Sample>(frames: &[Vec<S>], masks: &[Option<Vec<bool>>], value: S) -> Vec<Vec<S>> {
        let mut out = frames.to_vec();
        for (frame, mask) in out.iter_mut().zip(masks) {
            let mask = mask.as_ref().expect("every frame is masked");
            for (sample, &covered) in frame.iter_mut().zip(mask) {
                if !covered {
                    *sample = value;
                }
            }
        }
        out
    }

    #[test]
    fn range_projection_ignores_uncovered_samples() {
        let size = 96u32;
        let ring = ring_stack(size, 48, 48, 1);
        // Frame 0 ends at column 64, frame 1 starts at column 32, and no frame
        // covers the bottom right corner.
        let hole = |x: u32, y: u32| x >= 64 && y >= 64;
        let masks = [
            Some(coverage(size, |x, y| x < 64 && !hole(x, y))),
            Some(coverage(size, |x, y| x >= 32 && !hole(x, y))),
            Some(coverage(size, |x, y| !hole(x, y))),
        ];
        let narrow = ring.frames.clone();
        let wide: Vec<Vec<f32>> = narrow
            .iter()
            .map(|f| f.iter().map(|&v| f32::from(v)).collect())
            .collect();
        // Darker than every frame, so the whole covered region is corrected.
        let composite = vec![10000.0f32; (size * size) as usize];

        let base = corrected(size, &narrow, &masks, &composite);
        assert!(base != bits(&composite), "the masked stack is corrected");
        assert!(base.iter().all(|&v| f32::from_bits(v).is_finite()));
        for value in [0, 65535] {
            assert!(
                corrected(size, &outside(&narrow, &masks, value), &masks, &composite) == base,
                "u16 {value} outside the coverage changes the result"
            );
        }
        for value in [f32::NAN, f32::INFINITY, -1e9] {
            assert!(
                corrected(size, &outside(&wide, &masks, value), &masks, &composite) == base,
                "f32 {value} outside the coverage changes the result"
            );
        }

        // A pixel no frame covers keeps the composite's value, whatever it is,
        // and that value does not reach its neighbours.
        for value in [10000.0f32, 0.0, 65535.0, f32::NAN] {
            let mut holed = composite.clone();
            for p in 0..size * size {
                if hole(p % size, p / size) {
                    holed[p as usize] = value;
                }
            }
            let out = corrected(size, &narrow, &masks, &holed);
            for p in 0..(size * size) as usize {
                let (x, y) = (p as u32 % size, p as u32 / size);
                let want = if hole(x, y) {
                    holed[p].to_bits()
                } else {
                    base[p]
                };
                assert_eq!(out[p], want, "({x}, {y}) with {value} in the hole");
            }
        }

        let all = vec![Some(coverage(size, |_, _| true)); 3];
        let none = [None, None, None];
        assert!(
            corrected(size, &narrow, &all, &composite)
                == corrected(size, &narrow, &none, &composite),
            "an all-true mask differs from no mask"
        );

        // A flat frame smoothed over its covered pixels alone keeps its level up
        // to its border, and so does a flat composite. The correction then
        // clamps the composite to the levels of the frames covering the pixel.
        let pixels = (size * size) as usize;
        let levels = [20000.0f32, 30000.0, 24000.0];
        let flat_frames = levels.map(|level| vec![level; pixels]);
        for level in [10000.0f32, 50000.0] {
            let out = corrected(size, &flat_frames, &masks, &vec![level; pixels]);
            for (p, got) in out.into_iter().map(f32::from_bits).enumerate() {
                let covering = levels
                    .iter()
                    .zip(&masks)
                    .filter(|(_, mask)| mask.as_ref().is_some_and(|mask| mask[p]))
                    .map(|(&level, _)| level);
                let lo = covering.clone().reduce(f32::min);
                let hi = covering.reduce(f32::max);
                let want = lo.zip(hi).map_or(level, |(lo, hi)| level.clamp(lo, hi));
                let (x, y) = (p as u32 % size, p as u32 / size);
                assert!(
                    (got - want).abs() <= 1.0,
                    "flat {level} at ({x}, {y}): {got}, expected {want}"
                );
            }
        }

        let tiles: Vec<Tile> = narrow
            .iter()
            .map(|f| tile_of(size, size, 1, f.clone()))
            .collect();
        // The fusion hands each frame's coverage on: its result is the
        // correction of the uncorrected composite under the same masks.
        let run = |on: bool| {
            let ctx = TileCtx::new(Rect::new(0, 0, size, size), &tiles).with_coverage(&masks);
            both_outputs(&ctx, &cfg_projecting(3, on))
        };
        let (on, off) = (run(true), run(false));
        assert!(on.0.tile.samples != off.0.tile.samples);
        let off_wide: Vec<f32> = off.0.tile.samples.iter().map(|&v| v.widen()).collect();
        let want: Vec<u16> = corrected(size, &narrow, &masks, &off_wide)
            .into_iter()
            .map(|v| u16::narrow(f32::from_bits(v)))
            .collect();
        assert!(on.0.tile.samples == want, "u16 fusion");
        assert!(
            bits(&on.1.tile.samples) == corrected(size, &narrow, &masks, &off.1.tile.samples),
            "f32 fusion"
        );
        assert!(on.1.tile.samples.iter().all(|v| v.is_finite()));
    }

    #[test]
    fn range_projection_leaves_a_flat_stack_unchanged() {
        let size = 96u32;
        for spp in [1u32, 2, 3, 4] {
            for value in [0u16, 1, 30000, 65535] {
                let frame = flat(size, size, spp, value);
                let stack = MemStack::new(size, size, spp, vec![frame.clone(); 3]);
                let ctx = TileCtx::on_demand(Rect::new(0, 0, size, size), 3, spp, &stack);
                let out = Laplacian.fuse(&ctx, &cfg_projecting(3, true)).unwrap();
                assert!(out.tile.samples == frame, "{spp} samples of {value}");
            }
        }
    }

    #[test]
    fn range_projection_keeps_the_f32_output() {
        // Frames that agree left of column 128, outside the 16-bit range in
        // both directions, and hold the ring right of it.
        let (size, edge) = (224u32, 128u32);
        let ring = ring_stack(size, 176, 112, 1);
        let frames: Vec<Vec<f32>> = ring
            .frames
            .iter()
            .map(|frame| {
                (0..size * size)
                    .map(|p| match (p % size, p / size) {
                        (x, y) if x < edge && y < size / 2 => 70000.0,
                        (x, _) if x < edge => -500.0,
                        _ => f32::from(frame[p as usize]),
                    })
                    .collect()
            })
            .collect();
        let stack = MemStack::new(size, size, 1, frames);
        let run = |on: bool| {
            let ctx = TileCtx::on_demand(Rect::new(0, 0, size, size), 3, 1, &stack);
            Laplacian
                .fuse_f32(&ctx, &cfg_projecting(3, on))
                .unwrap()
                .tile
                .samples
        };
        let (on, off) = (run(true), run(false));
        assert!(on != off, "the ring is corrected");
        // Columns further from the ring's half than the correction reaches.
        for y in 0..size {
            for x in 0..32 {
                let p = (y * size + x) as usize;
                assert!(!(0.0..=65535.0).contains(&off[p]), "({x}, {y}): {}", off[p]);
                assert_eq!(on[p].to_bits(), off[p].to_bits(), "({x}, {y})");
            }
        }
    }

    #[test]
    fn range_projection_rejects_other_channel_counts() {
        for spp in [0u32, 5, 6] {
            let tiles = [
                tile_of(32, 32, spp, flat(32, 32, spp, 100)),
                tile_of(32, 32, spp, flat(32, 32, spp, 200)),
            ];
            let cfg = cfg_projecting(2, true);
            for f32_output in [false, true] {
                let ctx = TileCtx::new(Rect::new(0, 0, 32, 32), &tiles);
                let err = if f32_output {
                    Laplacian.fuse_f32(&ctx, &cfg).unwrap_err()
                } else {
                    Laplacian.fuse(&ctx, &cfg).unwrap_err()
                };
                match err {
                    AlgorithmError::Failed { algorithm, detail } => {
                        assert_eq!(algorithm, "laplacian");
                        assert!(
                            detail.contains(
                                "range projection supports stacks with 1, 2, 3 or 4 samples"
                            ),
                            "{spp} channels: {detail}"
                        );
                    }
                    other => panic!("{spp} channels: expected a named failure, got {other:?}"),
                }
                assert_eq!(ctx.frames_read(), 0, "{spp} channels: no frame is read");
            }
        }
    }

    /// Frame 0 is a 30000 field with a full-height stripe of `(x, width,
    /// amplitude)` added per entry; frames 1 and 2 are the bare field.
    fn stripe_stack(width: u32, height: u32, stripes: &[(u32, u32, u32)]) -> MemStack<u16> {
        let plane = |column: &dyn Fn(u32) -> u16| -> Vec<u16> {
            (0..height)
                .flat_map(|_| (0..width).flat_map(|x| [column(x); 3]))
                .collect()
        };
        let striped = plane(&|x| {
            let added: u32 = stripes
                .iter()
                .filter(|&&(at, wide, _)| (at..at + wide).contains(&x))
                .map(|&(_, _, amplitude)| amplitude)
                .sum();
            (30000 + added) as u16
        });
        MemStack::new(
            width,
            height,
            3,
            vec![striped, plane(&|_| 30000), plane(&|_| 30000)],
        )
    }

    /// Whether the u16 composite, the f32 composite and the Z-Map stitched
    /// from `plan`'s tiles each equal the untiled run's.
    fn tiled_equals_untiled(
        stack: &MemStack<u16>,
        plan: &TilePlan,
        cfg: &ParamValues,
    ) -> [bool; 3] {
        let (width, height, spp) = (stack.width, stack.height, stack.spp as usize);
        let run = |rect: Rect| both_outputs(&TileCtx::on_demand(rect, 3, stack.spp, stack), cfg);
        let (untiled, untiled_f32) = run(Rect::new(0, 0, width, height));
        let mut stitched = vec![0u16; untiled.tile.samples.len()];
        let mut stitched_f32 = vec![0f32; stitched.len()];
        let mut zmap = vec![0u16; (width * height) as usize];
        for tile in plan.tiles() {
            let (read, interior) = (tile.read(), tile.interior());
            let (out, out_f32) = run(read);
            for y in interior.y..interior.y + interior.height {
                let src = ((y - read.y) * read.width + (interior.x - read.x)) as usize;
                let dst = (y * width + interior.x) as usize;
                let n = interior.width as usize;
                stitched[dst * spp..(dst + n) * spp]
                    .copy_from_slice(&out.tile.samples[src * spp..(src + n) * spp]);
                stitched_f32[dst * spp..(dst + n) * spp]
                    .copy_from_slice(&out_f32.tile.samples[src * spp..(src + n) * spp]);
                zmap[dst..dst + n].copy_from_slice(&out.zmap[src..src + n]);
            }
        }
        [
            stitched == untiled.tile.samples,
            stitched_f32 == untiled_f32.tile.samples,
            zmap == untiled.zmap,
        ]
    }

    /// With the ring on the first interior edge of a tiled plan, range
    /// projection changes pixels on both sides of it and the tiled run equals
    /// the untiled one: u16 composite, f32 composite, Z-Map.
    fn assert_tiled_across_the_interior_edge(spp: usize, radius: i64) {
        let (size, levels) = (200u32, 3i64);
        let off = cfg_projecting(levels, false);
        let on = cfg_projecting_at(levels, true, radius);
        let support = Laplacian.tile_support(&on);
        let plan = TilePlan::new(size, size, support.min_tile_size() + 24, support).unwrap();
        assert!(
            plan.tiles().len() > 1,
            "{spp} samples, radius {radius}: the frame is tiled"
        );
        let first = plan.tiles()[0].interior();
        let edge = first.x + first.width;
        let stack = ring_stack(size, edge, edge, spp);

        let run = |cfg: &ParamValues| {
            both_outputs(
                &TileCtx::on_demand(Rect::new(0, 0, size, size), 3, stack.spp, &stack),
                cfg,
            )
            .0
        };
        let (untiled, plain) = (run(&on), run(&off));
        let column_differs = |x: u32| {
            (0..size).any(|y| {
                let p = (y * size) as usize * spp + x as usize * spp;
                untiled.tile.samples[p..p + spp] != plain.tile.samples[p..p + spp]
            })
        };
        assert!(
            column_differs(edge - 1) && column_differs(edge),
            "{spp} samples, radius {radius}: range projection changes pixels on both sides of the interior edge at x = {edge}"
        );
        assert_eq!(
            tiled_equals_untiled(&stack, &plan, &on),
            [true; 3],
            "{spp} samples, radius {radius}: u16 composite, f32 composite, Z-Map"
        );
    }

    #[test]
    fn range_projection_channel_layouts_tiled_equals_untiled() {
        for spp in [1, 2, 4] {
            for radius in [2, 4, 8] {
                assert_tiled_across_the_interior_edge(spp, radius);
            }
        }
    }

    #[test]
    fn range_projection_tiled_equals_untiled() {
        let levels = 3i64;
        for radius in 2..=8i64 {
            assert_tiled_across_the_interior_edge(3, radius);
        }

        // The smoothing reaches past the composite's cone. A faint stripe just
        // inside the interior edge leaves a ring that is corrected; a bright
        // stripe in the first column the cone alone does not read changes the
        // smoothed composite there, so only a tile that reads it agrees.
        let (width, height, interior) = (288u32, 48u32, 96u32);
        let on = cfg_projecting_at(levels, true, 8);
        let cone_only = TileSupport {
            reach_px: composite_reach(levels as u32),
            decimation_levels: levels as u32,
        };
        let stack = stripe_stack(
            width,
            height,
            &[
                (interior - 16, 2, 300),
                (interior + cone_only.margin(), 16, 35000),
            ],
        );
        let tiled = |support: TileSupport| {
            let plan =
                TilePlan::new(width, height, interior + 2 * support.margin(), support).unwrap();
            assert_eq!(plan.tiles()[0].interior().width, interior);
            tiled_equals_untiled(&stack, &plan, &on)
        };
        assert_eq!(
            tiled(Laplacian.tile_support(&on)),
            [true; 3],
            "radius 8: u16 composite, f32 composite, Z-Map"
        );
        assert!(
            !tiled(cone_only)[0],
            "radius 8: the cone's margin alone gives a different result"
        );
    }
}
