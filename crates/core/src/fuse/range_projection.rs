// SPDX-License-Identifier: GPL-3.0-only

//! Range projection after a collapse: where the smoothed luma of the composite
//! leaves the range of the covering frames' smoothed lumas, the difference is
//! added to the pixel's colour samples, so the composite keeps its grain. The
//! smoothing is a finite Gaussian window, so no pixel depends on where its tile
//! starts. [`SmoothedRange`] is that correction.
//!
//! Stacks of 1, 2, 3 and 4 samples per pixel are supported. The luma of a
//! grey pixel, with or without alpha, is its first sample; of an RGB or RGBA
//! pixel, the Rec.601 luma of its first three. Alpha never enters the luma and
//! the smoothed offset leaves it as it is.

use crate::algorithm::AlgorithmError;
use crate::params::{ParamValue, ParamValues};
use crate::tile::Sample;

/// Fails unless range projection supports `spp` samples per pixel.
pub fn check_channels(spp: u32) -> Result<(), AlgorithmError> {
    if (1..=4).contains(&spp) {
        return Ok(());
    }
    Err(AlgorithmError::Failed {
        algorithm: "laplacian".to_string(),
        detail: format!(
            "range projection supports stacks with 1, 2, 3 or 4 samples per pixel, the stack has {spp}"
        ),
    })
}

/// Runs `$body` with the constant `$n` bound to `$spp`, a supported samples
/// per pixel count, so each count compiles to its own loop.
macro_rules! by_samples {
    ($spp:expr, $n:ident => $body:expr) => {
        match $spp {
            1 => {
                const $n: usize = 1;
                $body
            }
            2 => {
                const $n: usize = 2;
                $body
            }
            3 => {
                const $n: usize = 3;
                $body
            }
            4 => {
                const $n: usize = 4;
                $body
            }
            spp => unreachable!("{spp} samples per pixel passed check_channels"),
        }
    };
}

/// Whether `cfg` asks for range projection after the collapse.
pub(crate) fn requested(cfg: &ParamValues) -> bool {
    cfg.get("range-projection")
        .and_then(ParamValue::as_bool)
        .unwrap_or(false)
}

/// The correction's revision. Raise it on any change that moves an output
/// sample, so a run one correction began is not finished with another.
const REVISION: u32 = 2;

/// The correction revision a run with `cfg` applies; `None` with range
/// projection off.
pub(crate) fn revision(cfg: &ParamValues) -> Option<u32> {
    requested(cfg).then_some(REVISION)
}

/// The `range-projection-radius` parameter's default: a smoothing sigma of
/// 4.5 px.
pub(crate) const RANGE_OPEN_RADIUS: u32 = 4;

/// Smallest and largest radius the `range-projection-radius` parameter takes.
pub(crate) const RANGE_OPEN_RADIUS_BOUNDS: (i64, i64) = (2, 8);

/// The radius `cfg` asks for.
pub(crate) fn radius_setting(cfg: &ParamValues) -> u32 {
    cfg.get("range-projection-radius")
        .and_then(ParamValue::as_i64)
        .map_or(RANGE_OPEN_RADIUS, |radius| radius as u32)
}

/// The smoothing's sigma in pixels at `radius`.
fn sigma(radius: u32) -> f64 {
    4.5 * f64::from(radius) / f64::from(RANGE_OPEN_RADIUS)
}

/// Pixels on each side the smoothing reads at `radius`.
pub(crate) fn smoothing_reach(radius: u32) -> u32 {
    ((4.0 * sigma(radius)).round() as u32).min(20)
}

/// The Gaussian window the smoothing sums with at `radius`: one weight per
/// offset, from `-reach` to `+reach` pixels.
pub fn smoothing_weights(radius: u32) -> Vec<f32> {
    let reach = i64::from(smoothing_reach(radius));
    (-reach..=reach)
        .map(|i| (-0.5 * (i as f64 / sigma(radius)).powi(2)).exp() as f32)
        .collect()
}

/// `out += weight * src`, over the shorter of the two.
fn add_scaled(out: &mut [f32], src: &[f32], weight: f32) {
    for (o, &v) in out.iter_mut().zip(src) {
        *o += weight * v;
    }
}

/// The vertical, then the horizontal weighted sum of `plane` (rows of `w`),
/// back into `plane`; positions outside it add nothing. `scratch` has the
/// plane's length.
fn window_sum(plane: &mut [f32], scratch: &mut [f32], w: usize, weights: &[f32]) {
    let r = weights.len() / 2;
    for (y, out) in scratch.chunks_exact_mut(w).enumerate() {
        out.fill(0.0);
        for (k, &weight) in weights.iter().enumerate() {
            if let Some(row) = (y + k).checked_sub(r)
                && let Some(src) = plane.get(row * w..(row + 1) * w)
            {
                add_scaled(out, src, weight);
            }
        }
    }
    for (src, out) in scratch.chunks_exact(w).zip(plane.chunks_exact_mut(w)) {
        out.fill(0.0);
        for (k, &weight) in weights.iter().enumerate() {
            // out[x] takes src[x + k - r].
            if let (Some(out), Some(src)) = (
                out.get_mut(r.saturating_sub(k)..),
                src.get(k.saturating_sub(r)..),
            ) {
                add_scaled(out, src, weight);
            }
        }
    }
}

/// Gaussian smoothing over one tile.
struct Smoothing {
    width: usize,
    weights: Vec<f32>,
    scratch: Vec<f32>,
    /// The smoothed coverage of the plane in hand.
    den: Vec<f32>,
    /// The smoothed coverage where every pixel is covered.
    full: Vec<f32>,
}

impl Smoothing {
    fn new(width: usize, height: usize, radius: u32) -> Self {
        let weights = smoothing_weights(radius);
        let mut scratch = vec![0.0; width * height];
        let mut full = vec![1.0; width * height];
        window_sum(&mut full, &mut scratch, width, &weights);
        Self {
            width,
            weights,
            scratch,
            den: vec![0.0; width * height],
            full,
        }
    }

    /// Smooths `plane`, which holds 0 on uncovered pixels, over its covered
    /// ones; `None` when every pixel is covered. A pixel with no covered pixel
    /// in reach comes out as 0.
    fn smooth(&mut self, plane: &mut [f32], covered: Option<impl Iterator<Item = bool>>) {
        window_sum(plane, &mut self.scratch, self.width, &self.weights);
        let den = match covered {
            None => &self.full,
            Some(covered) => {
                for (den, covered) in self.den.iter_mut().zip(covered) {
                    *den = if covered { 1.0 } else { 0.0 };
                }
                window_sum(&mut self.den, &mut self.scratch, self.width, &self.weights);
                &self.den
            }
        };
        for (v, &den) in plane.iter_mut().zip(den) {
            *v = if den > 0.0 { *v / den } else { 0.0 };
        }
    }
}

/// The smoothed-luma correction of one tile: per pixel, the lowest and highest
/// smoothed luma over the frames covering it. A pixel no frame covers keeps
/// `lo = +inf`.
pub struct SmoothedRange {
    smoothing: Smoothing,
    lo: Vec<f32>,
    hi: Vec<f32>,
    /// The smoothed luma of the frame or composite in hand.
    luma: Vec<f32>,
}

impl SmoothedRange {
    /// An empty range over a `width x height` tile at `radius`.
    pub fn new(width: u32, height: u32, radius: u32) -> Self {
        let (width, height) = (width as usize, height as usize);
        Self {
            smoothing: Smoothing::new(width, height, radius),
            lo: vec![f32::INFINITY; width * height],
            hi: vec![f32::NEG_INFINITY; width * height],
            luma: vec![0.0; width * height],
        }
    }

    /// Folds one frame in; samples outside `covered` are never read.
    pub fn fold<S: Sample>(&mut self, samples: &[S], covered: Option<&[bool]>) {
        let spp = samples.len() / self.lo.len();
        by_samples!(spp, N => {
            for (p, (y, px)) in self.luma.iter_mut().zip(samples.chunks_exact(N)).enumerate() {
                *y = if covered.is_none_or(|covered| covered[p]) {
                    luma::<S, N>(px)
                } else {
                    0.0
                };
            }
        });
        self.smoothing.smooth(
            &mut self.luma,
            covered.map(|covered| covered.iter().copied()),
        );
        let bounds = self.lo.iter_mut().zip(&mut self.hi);
        for (p, ((lo, hi), &y)) in bounds.zip(&self.luma).enumerate() {
            if covered.is_none_or(|covered| covered[p]) {
                *lo = lo.min(y);
                *hi = hi.max(y);
            }
        }
    }

    /// Adds to the colour samples of each covered pixel of `composite` what
    /// its smoothed luma lacks to the range, or exceeds it by. A pixel inside
    /// the range is not written.
    pub fn apply<O: Sample>(&mut self, composite: &mut [O]) {
        let spp = composite.len() / self.lo.len();
        by_samples!(spp, N => self.apply_n::<O, N>(composite));
    }

    /// Per pixel, the lowest and the highest smoothed luma folded so far.
    pub fn bounds(&self) -> (&[f32], &[f32]) {
        (&self.lo, &self.hi)
    }

    fn apply_n<O: Sample, const N: usize>(&mut self, composite: &mut [O]) {
        let Self {
            smoothing,
            lo,
            hi,
            luma: smoothed,
        } = self;
        for ((y, px), &lo) in smoothed
            .iter_mut()
            .zip(composite.chunks_exact(N))
            .zip(lo.iter())
        {
            *y = if lo.is_finite() {
                luma::<O, N>(px)
            } else {
                0.0
            };
        }
        let partial = lo.iter().any(|lo| !lo.is_finite());
        smoothing.smooth(
            smoothed,
            partial.then(|| lo.iter().map(|lo| lo.is_finite())),
        );
        let colour = if N < 3 { 1 } else { 3 };
        let bounds = lo.iter().zip(hi.iter());
        for ((px, (&lo, &hi)), &y) in composite
            .chunks_exact_mut(N)
            .zip(bounds)
            .zip(smoothed.iter())
        {
            if !lo.is_finite() {
                continue;
            }
            let offset = (lo - y).max(0.0) - (y - hi).max(0.0);
            if offset != 0.0 {
                for sample in &mut px[..colour] {
                    *sample = O::narrow(sample.widen() + offset);
                }
            }
        }
    }
}

/// Luma of one widened pixel of `N` samples: the first sample for grey (with
/// or without alpha), else the Rec.601 luma of the first three as an
/// elementwise `f32` sum.
fn luma_of<const N: usize>(px: [f32; N]) -> f32 {
    if N < 3 {
        px[0]
    } else {
        px[0] * 0.299 + px[1] * 0.587 + px[2] * 0.114
    }
}

/// Luma of one pixel of `N` samples.
fn luma<S: Sample, const N: usize>(px: &[S]) -> f32 {
    luma_of::<N>(std::array::from_fn(|c| px[c].widen()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn radius_setting_reads_the_entry_and_falls_back_to_its_default() {
        let mut cfg = ParamValues::new();
        assert_eq!(radius_setting(&cfg), 4);
        cfg.insert("range-projection-radius".to_string(), ParamValue::Int(7));
        assert_eq!(radius_setting(&cfg), 7);
    }
}
