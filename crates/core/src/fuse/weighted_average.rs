// SPDX-License-Identifier: GPL-3.0-only

//! `weighted-average`: a [`StackAlgorithm`] that blends every frame at every
//! pixel by a windowed sharpness weight, rather than selecting a single
//! winner. Reuses `crate::fuse::laplacian::score_plane` (the same
//! windowed, clamp-to-edge, separable-two-pass sharpness measure
//! `laplacian` uses) over `crate::fuse::sharpness::detail_plane`'s
//! level-0 Laplacian, so the three built-in algorithms are comparable on
//! the same fixture with the same measure. (Both are `pub(crate)`, so this
//! module's public rustdoc names them in code font rather than as an
//! intra-doc link.)
//!
//! # The weight and the blend
//!
//! For frame `f` and pixel `p`:
//!
//! ```text
//! detail_f = build(frame_f.samples, w, h, spp, 1).levels()[0]
//! score_f  = score_plane(detail_f, radius)          (crate::fuse::laplacian::score_plane)
//! w_f(p)   = (score_f(p) * k) ^ weight-exponent     (f32 powf, k = weight_scale, see below)
//! out(p)   = sum_f w_f(p) * frame_f(p)  /  sum_f w_f(p)     (den(p) > 0)
//!          = mean_f frame_f(p)                              (den(p) == 0, see below)
//! ```
//!
//! # Precision
//!
//! The score is a windowed sum of Laplacian magnitudes, so it reaches
//! `window_score_ceiling` = 65535 * spp * (2r + 1)^2, about 2.1e8 at radius 16
//! and three channels. A plain `f32` `score^8` overflows to infinity once the
//! score passes roughly 63,000 (`f32::MAX` is ~3.4e38); infinity reaches the
//! normalisation as `inf / inf`, which is `NaN`, and `NaN` rounds to 0 -- a
//! silently black pixel at the sharpest place in the image.
//!
//! The weight is therefore `(score * k)^weight-exponent` in `f32`, with `k`
//! = [`weight_scale`], a power of two from the configuration alone (`radius`,
//! samples per pixel, `weight-exponent`) chosen so the ceiling's weight is at
//! most `f32::MAX / 2`. A power of two multiplies exactly, so `k` adds no ties
//! between scores. A twin reproduces the rule with these steps:
//!
//! - **Weight in `f32`.** [`blend_weight`] multiplies the `f32` score by `k`
//!   and takes `powf` in `f32`; a score of exactly zero is a zero weight.
//! - **Widen to accumulate.** The weight is widened to `f64`, as are the
//!   numerator, the plain sample sum, the denominator and the running best. A
//!   weight that is not finite (a native `f32` sample can push a score past the
//!   ceiling) is recomputed in `f64`.
//! - **Narrow once, at the finished ratio.** `num / den` (or the plain mean)
//!   is cast to `f32` per sample. Nothing else narrows.
//!
//! Both accumulations run in **ascending frame order**, pinned like every
//! other accumulation in this crate: floating-point addition is not
//! associative, and the order is part of the specification rather than an
//! implementation detail.
//!
//! On the 512 px mantis stack the composite differs from an all-`f64` weight
//! by at most one 16-bit step at exponent 4.0 and 8.0, and the Z-Map equals the
//! raw-score argmax. On the 61-frame 44.8 MP reference stack 144 to 157 of
//! 122.7 million 16-bit export samples differ by one step (PSNR about 155.4
//! dB). At radius 16 and exponent 8.0 a weight underflows below a score of 0.02.
//!
//! ## The optimisation that must not be taken
//!
//! The obvious way to keep the weights small is to normalise the scores by
//! the tile's maximum before exponentiating. **Do not.** It would make every
//! weight a function of the tile's contents, so a pixel's blend would depend
//! on which tile it was computed in -- destroying the property this
//! algorithm has and `laplacian` does not: its composite is bit-identical
//! between a tiled and an untiled run, asserted with no tolerance in
//! `tests/fuse_algorithms.rs`. `k` depends on the configuration only;
//! normalising by a tile statistic would not. The final `f32` blend
//! becomes the output sample with `Sample::narrow` (`floor(clamp(v, 0, 65535) +
//! 0.5)` for `u16`, unchanged for `f32`) -- one rounding rule in the project,
//! never an open-coded cast.
//!
//! # The degenerate rule
//!
//! Where every frame's weight at a pixel is exactly `0.0` (a perfectly flat
//! neighbourhood in every frame --
//! reachable, and exercised by
//! `tests::flat_stack_falls_back_to_the_plain_mean`), the blend is the plain
//! arithmetic mean over the eligible frames in ascending order, and the
//! Z-Map index is the lowest eligible frame (`0` with no coverage masks).
//! Never a division by zero -- `weight_f(p) >= 0.0` for every `f`, so
//! `den(p) == 0.0` can only mean every term was `0.0`, checked exactly.
//!
//! A frame is eligible at `p` when its coverage mask
//! ([`crate::algorithm::TileCtx::for_each_frame_as`]), eroded by the full reach of its
//! weight, `DETAIL_REACH + radius` (`sharpness::eligible`), is true there. An
//! ineligible frame adds nothing; a pixel with no eligible frame is
//! [`crate::zmap::NO_SOURCE`] with zero samples.
//!
//! # The Z-Map
//!
//! **The composite is a blend; the Z-Map is not the blend's provenance in
//! full.** It records the pixel's **dominant contributor**: `argmax_f
//! weight_f(p)` over the eligible frames, **strictly greater** so the
//! **lowest index wins an exact tie** -- identical to `laplacian`'s tie-break.
//! Reading each pixel from the frame the Z-Map names recovers exactly one
//! frame's pixels, never the blend the user actually saw, so this Z-Map is
//! *not* sufficient to reconstruct this algorithm's own composite -- the
//! one place in the project where that gap is real rather than
//! theoretical.
//!
//! # Reach and `tile_support`
//!
//! A windowed weight of radius `r` reads `r` px of its own neighbourhood
//! plus `crate::fuse::sharpness::DETAIL_REACH` (`4`) for the one-level
//! reduce-and-expand underneath it: `4 + r`. [`WeightedAverage::tile_support`]
//! reports that reach on a one-level (2 px) decimation grid, overriding the
//! trait's default (no reach, since this schema declares no key named
//! `"levels"`): the planned margin is `4 + radius` rounded up to the grid.
//!
//! # Tiling
//!
//! Neither a pyramid nor `collapse` survives past the per-pixel blend --
//! every output sample is a weighted combination of samples the read rect
//! already holds, all within `4 + radius` px of `p`. That reach sits inside
//! the planned margin, so the composite **and** the Z-Map are bit-exact
//! between a tiled and an untiled run; `laplacian` reaches the same
//! guarantee with a margin that also covers `collapse` (see
//! `crate::fuse::laplacian`'s "Tiling" section).

use std::sync::LazyLock;

use crate::algorithm::{AlgorithmError, Sharpness, StackAlgorithm, TileCtx, TileOutput};
use crate::fuse::error::{algorithm_error, missing_key};
use crate::fuse::laplacian::{ScoreScratch, score_plane_into, window_score_ceiling};
use crate::fuse::pyramid::{Pyramid, build_reusing};
use crate::fuse::sharpness::{DETAIL_REACH, eligible as sharpness_eligible};
use crate::gpu::FuseMethod;
use crate::params::{ParamDesc, ParamKind, ParamValue, ParamValues};
use crate::tile::plan::TileSupport;
use crate::tile::{Sample, SampleFormat, Tile};
use crate::zmap::NO_SOURCE;

/// `16`. A defocused frame's spread edge energy reaches past a narrow window,
/// so a wide window keeps the sharp edge's score dominant. With exponent 4.0,
/// 16 px against 8 px takes the dark-side brightening next to strong edges on
/// two aligned 1024 x 1024 crops (counts against a per-pixel sharpest-frame
/// pick) from 147.6 / -81.1 to -62.8 / -193.0; at exponent 2.0 it alone loses
/// hair detail (retention 0.8108 against 0.8644).
const RADIUS_DEFAULT: i64 = 16;

/// `4.0`. With the 16 px window it takes the dark-side brightening next to
/// strong edges on the two crops from 729.9 / 250.6 (radius 8, exponent 2.0)
/// to -62.8 / -193.0 counts and raises hair retention from 0.8644 to 0.9163.
/// It stays a blend: hair retention and glint core (0.9611) stay below
/// Details (0.9927, 0.9985) by more than 0.07 and 0.03, where exponent 6.0 at
/// radius 8 comes within 0.015 on hair retention.
const WEIGHT_EXPONENT_DEFAULT: f64 = 4.0;

static PARAMS: LazyLock<Vec<ParamDesc>> = LazyLock::new(|| {
    vec![
        ParamDesc {
            id: "radius".to_string(),
            label: "Sharpness radius (px)".to_string(),
            help: "How far, in pixels, each pixel looks around itself to judge \
                   how sharp it is."
                .to_string(),
            kind: ParamKind::Int { min: 0, max: 16 },
            default: ParamValue::Int(RADIUS_DEFAULT),
            advanced: true,
            auto: None,
            host_default: None,
            enabled_by: None,
            stack_max: None,
        },
        ParamDesc {
            id: "weight-exponent".to_string(),
            label: "Prefer sharpest frame".to_string(),
            help: "How strongly the sharpest frame is preferred where frames \
                   overlap: low values blend smoothly, high values lean \
                   toward picking the sharpest source."
                .to_string(),
            kind: ParamKind::Float {
                min: 1.0,
                max: 8.0,
                step: 0.1,
                logarithmic: false,
            },
            default: ParamValue::Float(WEIGHT_EXPONENT_DEFAULT),
            advanced: false,
            auto: None,
            host_default: None,
            enabled_by: None,
            stack_max: None,
        },
    ]
});

/// The Weighted Average fusion algorithm. See the module docs for the
/// weight, the blend, the degenerate rule and the Z-Map semantics.
pub struct WeightedAverage;

impl WeightedAverage {
    /// `radius`, read out of `cfg` with the descriptor's own default as the
    /// fallback -- `tile_support` has no `Result`, so it cannot report a
    /// missing key the way `fuse` does.
    fn radius(cfg: &ParamValues) -> u32 {
        cfg.get("radius")
            .and_then(ParamValue::as_i64)
            .unwrap_or(RADIUS_DEFAULT)
            .max(0) as u32
    }
}

impl StackAlgorithm for WeightedAverage {
    fn id(&self) -> &str {
        "weighted-average"
    }

    fn display_name(&self) -> &str {
        "Soft transitions"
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

    /// Two `f64` sums per sample, and per pixel the `f64` weight and best,
    /// the winner and the eligible count (22 B); then, live with the sums,
    /// the blended `f32` plane and the output (at most 8 B per sample, inside
    /// the 12 B budgeted).
    fn working_bytes_per_pixel(
        &self,
        _cfg: &ParamValues,
        samples_per_pixel: u32,
        _format: SampleFormat,
    ) -> u64 {
        28 * u64::from(samples_per_pixel) + 22
    }

    /// The windowed weight's reach (`crate::fuse::sharpness::DETAIL_REACH +
    /// radius`) on the one-level decimation grid of its detail plane.
    fn tile_support(&self, cfg: &ParamValues) -> TileSupport {
        TileSupport {
            reach_px: DETAIL_REACH + Self::radius(cfg),
            decimation_levels: 1,
        }
    }

    /// `radius` and `weight-exponent` as `fuse` reads them, a missing key
    /// falling back to the descriptor's default.
    fn device_method(&self, cfg: &ParamValues) -> Option<FuseMethod> {
        Some(FuseMethod::WeightedAverage {
            radius: Self::radius(cfg),
            exponent: cfg
                .get("weight-exponent")
                .and_then(ParamValue::as_f64)
                .unwrap_or(WEIGHT_EXPONENT_DEFAULT) as f32,
        })
    }

    /// The score sums `|L|` (at most 65535) over a `(2r + 1)`-square window of
    /// every channel.
    fn heat_scale(&self, cfg: &ParamValues, samples_per_pixel: u32) -> Option<f64> {
        Some(window_score_ceiling(
            samples_per_pixel,
            &[Self::radius(cfg)],
        ))
    }
}

/// The power-of-two factor `2^m` the score is multiplied by before it is
/// raised to `exponent`, from the configuration alone. It keeps the weight of
/// the largest 16-bit window score (`window_score_ceiling`) at most
/// `f32::MAX / 2`; a native `f32` sample can score past that, and `fuse_as`
/// recomputes such a weight in `f64`. A power of two scales exactly, so it
/// adds no ties.
pub fn weight_scale(samples_per_pixel: u32, radius: u32, exponent: f32) -> f32 {
    let ceiling = window_score_ceiling(samples_per_pixel, &[radius]);
    let m = (f64::from(f32::MAX).log2() / f64::from(exponent) - ceiling.log2()).floor() - 1.0;
    2.0f32.powi(m as i32)
}

/// The largest score a 16-bit stack can produce at `radius` and
/// `samples_per_pixel`, the bound [`weight_scale`] is sized for. A device
/// that cannot widen a weight to `f64` treats a score above it as a tile to
/// finish on the host.
pub fn weight_score_ceiling(samples_per_pixel: u32, radius: u32) -> f32 {
    window_score_ceiling(samples_per_pixel, &[radius]) as f32
}

/// Which pixels of a `width x height` frame tile keep the frame eligible at
/// `radius`: its coverage mask eroded by the full reach of its weight,
/// `DETAIL_REACH + radius`.
pub fn eligible_mask(covered: &[bool], width: u32, height: u32, radius: u32) -> Vec<bool> {
    sharpness_eligible(covered, width, height, DETAIL_REACH + radius)
}

/// `(score * scale)^exponent` in `f32`, `scale` from [`weight_scale`]. A score
/// of exactly zero is a zero weight for every exponent of at least one, so
/// `powf` is skipped there. `powf` is faithfully rounded, so two adjacent
/// scores can share a weight.
pub fn blend_weight(score: f32, exponent: f32, scale: f32) -> f32 {
    if score == 0.0 {
        0.0
    } else {
        (score * scale).powf(exponent)
    }
}

impl WeightedAverage {
    /// Fuses frames read as `S` into a composite of `O` samples.
    fn fuse_as<S: Sample, O: Sample>(
        &self,
        ctx: &TileCtx<'_>,
        cfg: &ParamValues,
    ) -> Result<TileOutput<O>, AlgorithmError> {
        crate::params::validate(self.params(), cfg)?;
        let radius = cfg
            .get("radius")
            .and_then(ParamValue::as_i64)
            .ok_or_else(|| missing_key("weighted-average", "radius"))? as u32;
        let weight_exponent = cfg
            .get("weight-exponent")
            .and_then(ParamValue::as_f64)
            .ok_or_else(|| missing_key("weighted-average", "weight-exponent"))?
            as f32;

        let rect = ctx.rect();
        let (width, height) = (rect.width, rect.height);
        let frame_count = ctx.frame_count();
        let spp = ctx.samples_per_pixel()?;
        let spp_usize = spp as usize;
        let pixel_count = width as usize * height as usize;
        let scale = weight_scale(spp, radius, weight_exponent);

        // Streaming: only the per-pixel accumulators below survive across
        // frames. Each frame's detail plane and score plane are built into
        // the buffers of the previous frame and folded into the accumulators --
        // peak live memory is independent of `frame_count`.
        let mut num = vec![0.0f64; pixel_count * spp_usize];
        let mut sample_sum = vec![0.0f64; pixel_count * spp_usize];
        let mut den = vec![0.0f64; pixel_count];
        let mut best = vec![f64::NEG_INFINITY; pixel_count];
        let mut winner = vec![NO_SOURCE; pixel_count];
        let mut eligible_frames = vec![0u32; pixel_count];

        // One set of buffers per tile.
        let mut spare: Option<Pyramid> = None;
        let mut scratch: Vec<f32> = Vec::new();
        let mut score_scratch = ScoreScratch::default();
        let mut scores: Vec<f32> = Vec::new();

        ctx.for_each_frame_as::<S>(|f, samples, covered| {
            let pyramid = build_reusing(samples, width, height, spp, 1, spare.take(), &mut scratch)
                .map_err(algorithm_error("weighted-average"))?;
            score_plane_into(
                &pyramid.levels()[0],
                radius,
                &mut score_scratch,
                &mut scores,
            );
            let eligible = covered.map(|covered| eligible_mask(covered, width, height, radius));

            for p in 0..pixel_count {
                if eligible.as_ref().is_some_and(|e| !e[p]) {
                    continue;
                }
                eligible_frames[p] += 1;
                let mut w = f64::from(blend_weight(scores[p], weight_exponent, scale));
                if !w.is_finite() {
                    // A native `f32` stack can score past the ceiling the
                    // scale is sized for; `f64` holds that weight.
                    w = (f64::from(scores[p]) * f64::from(scale)).powf(f64::from(weight_exponent));
                }
                let base = p * spp_usize;
                for c in 0..spp_usize {
                    let sample = f64::from(samples[base + c].widen());
                    num[base + c] += w * sample;
                    sample_sum[base + c] += sample;
                }
                den[p] += w;
                // Strictly greater: the lowest-indexed frame reaching a
                // weight first wins an exact tie, identical to `laplacian`'s
                // tie-break.
                if w > best[p] {
                    best[p] = w;
                    winner[p] = f as u16;
                }
            }
            spare = Some(pyramid);
            Ok(())
        })?;

        let mut blended = vec![0.0f32; pixel_count * spp_usize];
        for p in 0..pixel_count {
            let base = p * spp_usize;
            if eligible_frames[p] == 0 {
                // No frame has real samples in reach: zero samples, `NO_SOURCE`.
                continue;
            }
            if den[p] > 0.0 {
                for c in 0..spp_usize {
                    // The one narrowing: every weight and every sum above is
                    // `f64`, and only the finished ratio becomes `f32`.
                    blended[base + c] = (num[base + c] / den[p]) as f32;
                }
            } else {
                // Degenerate rule: every eligible frame's weight was exactly
                // zero at this pixel. Fall back to the plain arithmetic mean
                // over the eligible frames; `winner` already holds the lowest
                // eligible index, since a first weight of `0.0` beats the
                // initial `-inf`. Never a division by zero.
                let eligible_count = f64::from(eligible_frames[p]);
                for c in 0..spp_usize {
                    blended[base + c] = (sample_sum[base + c] / eligible_count) as f32;
                }
            }
        }

        let samples: Vec<O> = blended.iter().map(|&v| O::narrow(v)).collect();

        crate::zmap::validate_tile(&winner, frame_count as u32)
            .map_err(algorithm_error("weighted-average"))?;

        Ok(TileOutput {
            tile: Tile {
                rect,
                samples_per_pixel: spp,
                samples,
            },
            zmap: winner,
            sharpness: Some(Sharpness::Weight {
                weights: best,
                exponent: f64::from(weight_exponent),
                scale: f64::from(scale),
            }),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fuse::laplacian::score_plane;
    use crate::fuse::sharpness::detail_plane;
    use crate::fuse::test_support::{
        checkerboard, checkerboard_amplitude, declared_int_max, tile_of,
    };
    use crate::tile::plan::{DEFAULT_TILE_SIZE, TilePlan, margin_for_levels};
    use crate::tile::{Rect, TileError};

    fn masked_tile(w: u32, h: u32, spp: u32, f: impl Fn(u32, u32, u32) -> u16) -> Tile {
        let mut samples = Vec::new();
        for y in 0..h {
            for x in 0..w {
                for c in 0..spp {
                    samples.push(f(x, y, c));
                }
            }
        }
        Tile {
            rect: Rect::new(0, 0, w, h),
            samples_per_pixel: spp,
            samples,
        }
    }

    #[test]
    fn zero_score_weight_skips_pow() {
        for exponent in [1.0f32, 4.0, 8.0] {
            for scale in [0.5f32, 1.0, 8.0] {
                assert_eq!(
                    blend_weight(0.0, exponent, scale).to_bits(),
                    0.0f32.to_bits()
                );
            }
        }
        let mut score = 1.0e-6f32;
        while score < 1.0e9 {
            for exponent in [1.0f32, 1.5, 4.0, 8.0] {
                for scale in [2.0f32.powi(-13), 1.0, 2.0f32.powi(3), 2.0f32.powi(40)] {
                    assert_eq!(
                        blend_weight(score, exponent, scale).to_bits(),
                        (score * scale).powf(exponent).to_bits(),
                        "score {score} exponent {exponent} scale {scale}"
                    );
                }
            }
            score *= 1.37;
        }
    }

    #[test]
    fn weight_stays_finite_at_the_score_ceiling_over_the_declared_range() {
        for spp in [1u32, 3] {
            for radius in 0..=declared_int_max(&PARAMS, "radius") as u32 {
                let ceiling = window_score_ceiling(spp, &[radius]) as f32;
                for step in 0..=70 {
                    let exponent = 1.0 + step as f32 * 0.1;
                    let scale = weight_scale(spp, radius, exponent);
                    assert!(
                        scale.is_normal() && scale.to_bits() & 0x007f_ffff == 0,
                        "scale {scale} is not a power of two at spp {spp} radius {radius} exponent {exponent}"
                    );
                    let weight = blend_weight(ceiling, exponent, scale);
                    assert!(
                        weight.is_finite() && weight <= f32::MAX / 2.0,
                        "weight {weight} at spp {spp} radius {radius} exponent {exponent}"
                    );
                }
            }
        }
    }

    fn fuse_masked(tiles: &[Tile], coverage: &[Option<Vec<bool>>], w: u32, h: u32) -> TileOutput {
        let ctx = TileCtx::new(Rect::new(0, 0, w, h), tiles).with_coverage(coverage);
        let mut cfg = ParamValues::new();
        cfg.insert("radius".to_string(), ParamValue::Int(2));
        cfg.insert("weight-exponent".to_string(), ParamValue::Float(2.0));
        WeightedAverage.fuse(&ctx, &cfg).unwrap()
    }

    fn texture(seed: u32) -> impl Fn(u32, u32, u32) -> u16 {
        move |x, y, c| ((x * 7 + y * 13 + c * 5 + seed).wrapping_mul(2654435761u32) >> 16) as u16
    }

    #[test]
    fn a_masked_frame_contributes_nothing() {
        let (w, h) = (24u32, 20u32);
        let all = [
            masked_tile(w, h, 3, texture(1)),
            masked_tile(w, h, 3, texture(2)),
            masked_tile(w, h, 3, texture(3)),
        ];
        let masks = [None, Some(vec![false; (w * h) as usize]), None];
        let masked = fuse_masked(&all, &masks, w, h);
        let without = fuse_masked(&[all[0].clone(), all[2].clone()], &[], w, h);
        assert_eq!(masked.tile.samples, without.tile.samples);
        assert!(
            masked.zmap.iter().all(|&z| z == 0 || z == 2),
            "never the masked frame"
        );
    }

    #[test]
    fn flat_pixels_resolve_to_the_lowest_eligible_frame_and_the_eligible_mean() {
        let (w, h) = (16u32, 16u32);
        for spp in [1u32, 3] {
            let tiles: Vec<Tile> = [100u16, 200, 400]
                .iter()
                .map(|&v| masked_tile(w, h, spp, move |_, _, _| v))
                .collect();
            let masks = [Some(vec![false; (w * h) as usize]), None, None];
            let out = fuse_masked(&tiles, &masks, w, h);
            assert!(out.zmap.iter().all(|&z| z == 1), "spp {spp}");
            assert!(out.tile.samples.iter().all(|&s| s == 300), "spp {spp}");
        }
    }

    #[test]
    fn a_masked_frame_is_eligible_only_beyond_its_detail_reach_and_radius() {
        let (w, h) = (48u32, 16u32);
        let flat = masked_tile(w, h, 1, |_, _, _| 1_000);
        let checker = masked_tile(w, h, 1, |x, y, _| if (x + y) % 2 == 0 { 0 } else { 60_000 });
        let uncovered_columns = 8u32;
        let mask: Vec<bool> = (0..h)
            .flat_map(|_| (0..w).map(|x| x >= uncovered_columns))
            .collect();
        let out = fuse_masked(&[flat, checker], &[None, Some(mask)], w, h);
        // The detail plane reads 4 px (reduce plus expand), the weight window 2 (radius).
        let first_eligible = uncovered_columns + 4 + 2;
        for y in 4..12 {
            for x in 0..w {
                let expected = if x < first_eligible { 0 } else { 1 };
                assert_eq!(out.zmap[(y * w + x) as usize], expected, "({x}, {y})");
            }
        }
    }

    #[test]
    fn a_pixel_with_no_eligible_frame_is_no_source_with_zero_samples() {
        let (w, h) = (16u32, 16u32);
        let tiles = [
            masked_tile(w, h, 3, texture(1)),
            masked_tile(w, h, 3, texture(2)),
        ];
        let none = Some(vec![false; (w * h) as usize]);
        let out = fuse_masked(&tiles, &[none.clone(), none], w, h);
        assert!(out.zmap.iter().all(|&z| z == crate::zmap::NO_SOURCE));
        assert!(out.tile.samples.iter().all(|&s| s == 0));
    }

    #[test]
    fn every_channel_is_blended_with_the_same_weight() {
        let (w, h) = (32u32, 16u32);
        // A: red edge, constant green. B: constant green, blue edge. Green
        // alone fixes each pixel's blend fraction; red and blue must follow it.
        let a = masked_tile(w, h, 3, |x, _, c| match c {
            0 => {
                if x < 16 {
                    10_000
                } else {
                    40_000
                }
            }
            1 => 2_000,
            _ => 1_000,
        });
        let b = masked_tile(w, h, 3, |x, _, c| match c {
            0 => 20_000,
            1 => 3_000,
            _ => {
                if x < 16 {
                    5_000
                } else {
                    30_000
                }
            }
        });
        let out = fuse_masked(&[a.clone(), b.clone()], &[], w, h);
        let mut checked = 0;
        for p in 0..(w * h) as usize {
            let t = (f64::from(out.tile.samples[p * 3 + 1]) - 3_000.0) / (2_000.0 - 3_000.0);
            if !(0.05..0.95).contains(&t) {
                continue;
            }
            checked += 1;
            for c in [0usize, 2] {
                let (sa, sb) = (
                    f64::from(a.samples[p * 3 + c]),
                    f64::from(b.samples[p * 3 + c]),
                );
                let expected = t * sa + (1.0 - t) * sb;
                let got = f64::from(out.tile.samples[p * 3 + c]);
                assert!(
                    (got - expected).abs() < 40.0,
                    "pixel {p} channel {c}: {got} vs {expected}"
                );
            }
        }
        assert!(checked > 0, "no pixel blended both frames");
    }

    fn flat(width: u32, height: u32, spp: u32, value: u16) -> Vec<u16> {
        vec![value; width as usize * height as usize * spp as usize]
    }

    fn cfg(radius: i64, weight_exponent: f64) -> ParamValues {
        let mut cfg = ParamValues::new();
        cfg.insert("radius".to_string(), ParamValue::Int(radius));
        cfg.insert(
            "weight-exponent".to_string(),
            ParamValue::Float(weight_exponent),
        );
        cfg
    }

    #[test]
    fn device_method_carries_the_resolved_values() {
        use crate::fuse::laplacian::Laplacian;
        use crate::gpu::FuseMethod;

        assert_eq!(
            WeightedAverage.device_method(&cfg(5, 2.5)),
            Some(FuseMethod::WeightedAverage {
                radius: 5,
                exponent: 2.5
            })
        );
        assert_eq!(
            WeightedAverage.device_method(&ParamValues::new()),
            Some(FuseMethod::WeightedAverage {
                radius: RADIUS_DEFAULT as u32,
                exponent: WEIGHT_EXPONENT_DEFAULT as f32
            }),
            "a missing key reads the descriptor default"
        );
        let mut levels = ParamValues::new();
        levels.insert("levels".to_string(), ParamValue::Int(3));
        assert_eq!(
            Laplacian.device_method(&levels),
            Some(FuseMethod::Laplacian {
                levels: 3,
                range_projection: None
            })
        );
    }

    #[test]
    fn eligible_mask_is_the_erosion_the_blend_applies() {
        let (w, h) = (37u32, 21u32);
        let mut covered = vec![true; (w * h) as usize];
        for x in 0..w {
            covered[(18 * w + x) as usize] = false;
        }
        covered[(3 * w + 30) as usize] = false;
        for radius in [0u32, 5, 16] {
            let mask = eligible_mask(&covered, w, h, radius);
            assert_eq!(
                mask,
                sharpness_eligible(&covered, w, h, DETAIL_REACH + radius)
            );
            // The uncovered row at y = 18 clears everything within the reach.
            let reach = (DETAIL_REACH + radius) as i64;
            for y in 0..h as i64 {
                assert_eq!(
                    mask[(y as u32 * w + 10) as usize],
                    (y - 18).abs() > reach,
                    "radius {radius} row {y}"
                );
            }
        }
    }

    #[test]
    fn score_ceiling_is_the_largest_16_bit_window_score() {
        for (spp, radius) in [(1u32, 0u32), (3, 5), (3, 16)] {
            let side = f64::from(2 * radius + 1);
            let exact = 65535.0 * f64::from(spp) * side * side;
            assert_eq!(weight_score_ceiling(spp, radius), exact as f32);
        }
    }

    #[test]
    fn shipped_radius_range_defaults_and_endpoints_remain_validated() {
        let radius = PARAMS
            .iter()
            .find(|parameter| parameter.id == "radius")
            .expect("radius must be declared");
        assert!(matches!(&radius.kind, ParamKind::Int { min: 0, max: 16 }));
        assert_eq!(radius.default, ParamValue::Int(RADIUS_DEFAULT));

        let algo = WeightedAverage;
        let (width, height, spp) = (64, 64, 3);
        let tiles = vec![tile_of(
            width,
            height,
            spp,
            checkerboard(width, height, spp),
        )];
        let ctx = TileCtx::new(Rect::new(0, 0, width, height), &tiles);
        for radius in [0, 16] {
            algo.fuse(&ctx, &cfg(radius, WEIGHT_EXPONENT_DEFAULT))
                .unwrap_or_else(|error| panic!("radius={radius} must fuse: {error}"));
        }
        let error = algo
            .fuse(&ctx, &cfg(17, WEIGHT_EXPONENT_DEFAULT))
            .expect_err("radius=17 must be refused");
        assert!(
            error
                .to_string()
                .contains("radius: value 17 is outside the allowed range [0, 16]"),
            "error: {error}"
        );
    }

    #[test]
    fn shipped_defaults_are_a_16_px_window_and_exponent_4() {
        let default_of = |id: &str| {
            PARAMS
                .iter()
                .find(|parameter| parameter.id == id)
                .unwrap_or_else(|| panic!("{id} must be declared"))
                .default
                .clone()
        };
        assert_eq!(default_of("radius"), ParamValue::Int(16));
        assert_eq!(default_of("weight-exponent"), ParamValue::Float(4.0));
    }

    #[test]
    fn every_parameter_the_implementation_reads_is_declared() {
        let algo = WeightedAverage;
        let (w, h, spp) = (8u32, 8u32, 3u32);
        let tiles = vec![tile_of(w, h, spp, flat(w, h, spp, 100))];
        let ctx = TileCtx::new(Rect::new(0, 0, w, h), &tiles);
        let err = algo.fuse(&ctx, &ParamValues::new()).unwrap_err();
        match err {
            AlgorithmError::Failed { algorithm, detail } => {
                assert_eq!(algorithm, "weighted-average");
                assert!(detail.contains("radius"));
            }
            other => panic!("expected AlgorithmError::Failed naming `radius`, got {other:?}"),
        }
    }

    #[test]
    fn a_single_frame_stack_round_trips_within_one_lsb_and_wins_everywhere() {
        let algo = WeightedAverage;
        let (w, h, spp) = (16u32, 16u32, 3u32);
        let content = checkerboard(w, h, spp);
        let tiles = vec![tile_of(w, h, spp, content.clone())];
        let ctx = TileCtx::new(Rect::new(0, 0, w, h), &tiles);
        let out = algo.fuse(&ctx, &cfg(8, 2.0)).unwrap();
        assert!(
            out.zmap.iter().all(|&index| index == 0),
            "a one-frame stack must name frame 0 everywhere"
        );
        for (&got, &want) in out.tile.samples.iter().zip(content.iter()) {
            let diff = (got as i32 - want as i32).abs();
            assert!(
                diff <= 1,
                "a one-frame stack's composite must round-trip within 1 LSB: got {got}, want {want}"
            );
        }
    }

    #[test]
    fn identical_frames_tie_break_to_the_lowest_index() {
        let algo = WeightedAverage;
        let (w, h, spp) = (16u32, 16u32, 3u32);
        let content = checkerboard(w, h, spp);
        let tiles = vec![
            tile_of(w, h, spp, content.clone()),
            tile_of(w, h, spp, content.clone()),
            tile_of(w, h, spp, content),
        ];
        let ctx = TileCtx::new(Rect::new(0, 0, w, h), &tiles);
        let out = algo.fuse(&ctx, &cfg(8, 2.0)).unwrap();
        assert!(
            out.zmap.iter().all(|&index| index == 0),
            "identical frames must tie-break to frame 0 everywhere"
        );
    }

    #[test]
    fn the_only_frame_with_detail_dominates_the_blend_everywhere() {
        let algo = WeightedAverage;
        let (w, h, spp) = (16u32, 16u32, 3u32);
        let flat_a = flat(w, h, spp, 30000);
        let sharp = checkerboard(w, h, spp);
        let flat_c = flat(w, h, spp, 30000);
        let tiles = vec![
            tile_of(w, h, spp, flat_a),
            tile_of(w, h, spp, sharp.clone()),
            tile_of(w, h, spp, flat_c),
        ];
        let ctx = TileCtx::new(Rect::new(0, 0, w, h), &tiles);
        let out = algo.fuse(&ctx, &cfg(8, 2.0)).unwrap();
        assert!(
            out.zmap.iter().all(|&index| index == 1),
            "the only frame with detail must dominate the blend everywhere"
        );
        for (&got, &want) in out.tile.samples.iter().zip(sharp.iter()) {
            let diff = (got as i32 - want as i32).abs();
            assert!(
                diff <= 1,
                "with every other frame's weight at exactly 0, the blend must equal the \
                 dominant frame within 1 LSB: got {got}, want {want}"
            );
        }
    }

    #[test]
    fn flat_stack_falls_back_to_the_plain_mean() {
        let algo = WeightedAverage;
        let (w, h, spp) = (8u32, 8u32, 1u32);
        let tiles = vec![
            tile_of(w, h, spp, flat(w, h, spp, 10000)),
            tile_of(w, h, spp, flat(w, h, spp, 20000)),
            tile_of(w, h, spp, flat(w, h, spp, 30000)),
        ];
        let ctx = TileCtx::new(Rect::new(0, 0, w, h), &tiles);
        let out = algo.fuse(&ctx, &cfg(8, 2.0)).unwrap();
        assert!(
            out.zmap.iter().all(|&index| index == 0),
            "the degenerate (den == 0) rule must record index 0 everywhere"
        );
        for &sample in &out.tile.samples {
            assert_eq!(
                sample, 20000,
                "three flat frames' plain mean must be exactly 20000"
            );
        }
    }

    #[test]
    fn higher_weight_exponent_shifts_the_blend_toward_the_sharper_frame() {
        // A modest radius and amplitude: this test is about the exponent's
        // *sign* of effect, not its extremes. The extreme is covered by
        // `the_top_of_the_declared_range_does_not_overflow`.
        let (w, h, spp) = (16u32, 16u32, 1u32);
        let sharp = checkerboard_amplitude(w, h, spp, 10000, 50000);
        let mild = checkerboard_amplitude(w, h, spp, 30000, 35000);
        let tiles = vec![
            tile_of(w, h, spp, sharp.clone()),
            tile_of(w, h, spp, mild.clone()),
        ];
        let ctx = TileCtx::new(Rect::new(0, 0, w, h), &tiles);
        let algo = WeightedAverage;

        let low = algo.fuse(&ctx, &cfg(4, 1.0)).unwrap();
        let high = algo.fuse(&ctx, &cfg(4, 4.0)).unwrap();

        // An interior pixel, away from the clamp-to-edge border, so the
        // window sees genuine neighbours on every side.
        let p = (8 * w + 8) as usize;
        let sharp_val = sharp[p] as i64;
        let low_val = low.tile.samples[p] as i64;
        let high_val = high.tile.samples[p] as i64;
        let dist_low = (sharp_val - low_val).abs();
        let dist_high = (sharp_val - high_val).abs();
        assert!(
            dist_high < dist_low,
            "a higher weight-exponent must move the blend strictly closer to the sharper \
             frame at an interior pixel: dist_low={dist_low}, dist_high={dist_high}"
        );
    }

    /// The top of the declared parameter range must produce a real pixel,
    /// not a silently black one.
    ///
    /// A radius-16 window over a full 0..65535 checkerboard gives a score
    /// of several million. At `weight-exponent = 8.0` -- the declared maximum --
    /// `1e6^8` is about `1e48`, which is infinity in `f32` (max ~3.4e38).
    /// An unscaled `f32` weight would produce `inf / inf` in the
    /// normalisation, i.e. `NaN`, which rounds to 0: a black pixel at the
    /// sharpest point in the image, with no error raised anywhere.
    ///
    /// The declared range is part of the contract, so the whole of it has
    /// to work. This is the criterion that was missing when the range was
    /// declared.
    #[test]
    fn the_top_of_the_declared_range_does_not_overflow() {
        let (w, h, spp) = (32u32, 32u32, 1u32);
        let sharp = checkerboard_amplitude(w, h, spp, 0, 65535);
        let mild = checkerboard_amplitude(w, h, spp, 30000, 35000);
        let tiles = vec![tile_of(w, h, spp, sharp.clone()), tile_of(w, h, spp, mild)];
        let ctx = TileCtx::new(Rect::new(0, 0, w, h), &tiles);

        let out = WeightedAverage
            .fuse(&ctx, &cfg(16, 8.0))
            .expect("the declared maximum exponent must fuse, not fail");

        // Interior pixel, away from the clamp-to-edge border.
        let p = (16 * w + 16) as usize;
        let sharp_val = sharp[p];
        assert_eq!(
            out.tile.samples[p], sharp_val,
            "at the declared maximum exponent the sharpest frame should dominate              completely; a 0 here is the old f32 overflow returning as NaN"
        );

        // And nothing anywhere collapsed to the NaN-rounds-to-zero pixel.
        let sharp_is_bright = sharp.iter().filter(|&&v| v > 0).count();
        let out_is_bright = out.tile.samples.iter().filter(|&&v| v > 0).count();
        assert_eq!(
            out_is_bright, sharp_is_bright,
            "every pixel bright in the dominating frame must stay bright in the blend"
        );
    }

    /// A native `f32` stack is not clipped to 65535, so a window score can
    /// pass `window_score_ceiling`; the weight must not turn into `NaN` there.
    #[test]
    fn f32_samples_past_the_16_bit_range_blend_without_overflow() {
        use crate::test_algorithms::MemStack;

        let (w, h) = (32u32, 32u32);
        let frame = |low: f32, high: f32| -> Vec<f32> {
            (0..w * h)
                .map(|i| if (i % w + i / w) % 2 == 0 { low } else { high })
                .collect()
        };
        let stack = MemStack::new(
            w,
            h,
            1,
            vec![frame(-1_000_000.0, 1_000_000.0), frame(40_000.0, 50_000.0)],
        );
        let ctx = TileCtx::on_demand(Rect::new(0, 0, w, h), 2, 1, &stack);
        let out = WeightedAverage
            .fuse_f32(&ctx, &cfg(16, 8.0))
            .expect("the declared maximum exponent must fuse");
        assert!(
            out.tile.samples.iter().all(|s| s.is_finite()),
            "a NaN or infinite sample means the weight overflowed"
        );
        let p = (16 * w + 16) as usize;
        assert_eq!(out.tile.samples[p], stack.frames[0][p]);
        assert!(out.zmap.iter().all(|&z| z == 0));
    }

    #[test]
    fn declared_ranges_fit_the_shipped_geometry() {
        let algo = WeightedAverage;
        let max_radius = declared_int_max(&PARAMS, "radius");
        for radius in 0..=max_radius {
            let support = algo.tile_support(&cfg(radius, 2.0));
            let reach = DETAIL_REACH + radius as u32;
            assert_eq!(support.reach_px, reach);
            assert_eq!(
                support.margin(),
                reach.next_multiple_of(2).max(margin_for_levels(1)),
                "radius={radius}: the margin is the reach on the 2 px grid"
            );
            assert!(
                support.min_tile_size() <= DEFAULT_TILE_SIZE,
                "radius={radius}: min_tile_size {} > {DEFAULT_TILE_SIZE}",
                support.min_tile_size()
            );
        }
        let support = algo.tile_support(&cfg(max_radius, WEIGHT_EXPONENT_DEFAULT));
        let minimum = support.min_tile_size();
        assert!(
            TilePlan::new(minimum, minimum, minimum, support).is_ok(),
            "radius={max_radius}: the reported minimum tile {minimum} must plan"
        );
        assert!(
            matches!(
                TilePlan::new(minimum, minimum, minimum - 1, support),
                Err(TileError::NoInterior { min_tile_size, .. }) if min_tile_size == minimum
            ),
            "radius={max_radius}: one pixel below the reported minimum {minimum} must be refused"
        );
    }

    #[test]
    fn working_bytes_per_pixel_are_pinned() {
        let cfg = ParamValues::new();
        for format in [SampleFormat::U16, SampleFormat::F32] {
            assert_eq!(
                WeightedAverage.working_bytes_per_pixel(&cfg, 3, format),
                106
            );
            assert_eq!(WeightedAverage.working_bytes_per_pixel(&cfg, 1, format), 50);
        }
    }

    #[test]
    fn tile_support_falls_back_to_the_default_radius_when_absent() {
        let algo = WeightedAverage;
        assert_eq!(
            algo.tile_support(&ParamValues::new()),
            TileSupport {
                reach_px: DETAIL_REACH + RADIUS_DEFAULT as u32,
                decimation_levels: 1,
            }
        );
    }

    fn fuse_exponent(
        tiles: &[Tile],
        coverage: &[Option<Vec<bool>>],
        w: u32,
        h: u32,
        exponent: f64,
    ) -> TileOutput {
        let mut cfg = ParamValues::new();
        cfg.insert("radius".to_string(), ParamValue::Int(2));
        cfg.insert("weight-exponent".to_string(), ParamValue::Float(exponent));
        let ctx = TileCtx::new(Rect::new(0, 0, w, h), tiles).with_coverage(coverage);
        WeightedAverage.fuse(&ctx, &cfg).unwrap()
    }

    #[test]
    fn sharpness_heatmap_matches_running_best() {
        let (w, h) = (37u32, 24u32);
        for (spp, exponent) in [(1u32, 2.0), (3, 4.0), (3, 1.0)] {
            let tiles: Vec<Tile> = (1..=3)
                .map(|seed| masked_tile(w, h, spp, texture(seed)))
                .collect();
            let out = fuse_exponent(&tiles, &[], w, h, exponent);
            let sharpness = out
                .sharpness
                .as_ref()
                .expect("weighted-average hands over its weights");
            let planes: Vec<Vec<f32>> = tiles
                .iter()
                .map(|t| score_plane(&detail_plane(&t.samples, w, h, spp).unwrap(), 2))
                .collect();
            for p in 0..(w * h) as usize {
                let expected = planes
                    .iter()
                    .map(|plane| plane[p])
                    .fold(f32::NEG_INFINITY, f32::max);
                let actual = sharpness.score(p);
                assert!(
                    (actual - f64::from(expected)).abs() <= 1e-6 * f64::from(expected).abs(),
                    "spp {spp} exponent {exponent} pixel {p}: {actual} against {expected}"
                );
            }
        }
    }

    #[test]
    fn sharpness_heatmap_ineligible_and_flat() {
        let (w, h) = (16u32, 16u32);
        let tiles = [
            masked_tile(w, h, 1, |x, _, _| (x * 900) as u16),
            masked_tile(w, h, 1, |_, _, _| 7),
        ];
        let none = Some(vec![false; (w * h) as usize]);
        let out = fuse_masked(&tiles, &[none.clone(), none], w, h);
        let sharpness = out.sharpness.as_ref().unwrap();
        for p in 0..(w * h) as usize {
            assert_eq!(sharpness.score(p), f64::NEG_INFINITY, "pixel {p}");
            assert_eq!(
                crate::display::preview::heat16(sharpness.score(p), 1.0e6),
                0
            );
        }

        let flat = [
            masked_tile(w, h, 1, |_, _, _| 5000),
            masked_tile(w, h, 1, |_, _, _| 5000),
        ];
        let out = fuse_exponent(&flat, &[], w, h, 4.0);
        let sharpness = out.sharpness.as_ref().unwrap();
        for p in 0..(w * h) as usize {
            assert_eq!(
                crate::display::preview::heat16(sharpness.score(p), 1.0e6),
                0
            );
        }
    }

    #[test]
    fn sharpness_heatmap_scale_covers_the_window() {
        let mut cfg = ParamValues::new();
        cfg.insert("radius".to_string(), ParamValue::Int(16));
        assert_eq!(
            WeightedAverage.heat_scale(&cfg, 3),
            Some((65535u64 * 3 * 33 * 33) as f64)
        );
    }
}
