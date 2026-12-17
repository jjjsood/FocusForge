// SPDX-License-Identifier: GPL-3.0-only

//! Range projection after a collapse: where the composite leaves the range
//! its covering source frames span in luma over a wide enough region, the
//! sample of the frame holding the violated bound is blended back in.
//!
//! Stacks of 1, 2, 3 and 4 samples per pixel are supported. The luma of a
//! grey pixel, with or without alpha, is its first sample; of an RGB or RGBA
//! pixel, the Rec.601 luma of its first three. Alpha never enters the luma and
//! is blended like any other sample.

use crate::algorithm::{AlgorithmError, TileCtx};
use crate::params::{ParamValue, ParamValues};
use crate::tile::Sample;
use crate::timing::{TimingCounter, range_second_pass_scope, record_timing};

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

/// Default radius of the circular structuring element that opens the
/// violation mask, in pixels: the `range-projection-radius` parameter's
/// default. Regions narrower than twice the radius plus one are left alone.
///
/// 4 px removes more of the dark halo than 8 px, while 2 px alters more
/// halo-free values under sensor noise.
pub const RANGE_OPEN_RADIUS: u32 = 4;

/// Smallest and largest radius the `range-projection-radius` parameter takes.
pub(crate) const RANGE_OPEN_RADIUS_BOUNDS: (i64, i64) = (2, 8);

/// The opening radius `cfg` asks for, in pixels.
pub(crate) fn opening_radius(cfg: &ParamValues) -> u32 {
    cfg.get("range-projection-radius")
        .and_then(ParamValue::as_i64)
        .map_or(RANGE_OPEN_RADIUS, |radius| radius as u32)
}

/// Violation, in 16-bit counts, at which a pixel takes its chosen frame's
/// sample outright; smaller violations blend linearly.
pub const RANGE_FEATHER: f32 = 257.0;

/// Violation, in 16-bit counts, a pixel must exceed to join the violation mask.
///
/// A luma a driver evaluates with fused multiply-adds moves a bound by up to
/// 3 ulp at 16-bit magnitudes (0.0117 on a luma near 60000); the threshold is
/// that error doubled and rounded up to a power of two, so frames that differ
/// by ulps in a flat region open nothing on either implementation.
pub const RANGE_VIOLATION_THRESHOLD: f32 = 0.03125;

/// Per pixel, the lowest and highest Rec.601 luma over the frames covering it
/// and the first frame holding each. A pixel no frame covers keeps `lo = +inf`.
pub struct LumaRange {
    pub lo: Vec<f32>,
    pub hi: Vec<f32>,
    pub ilo: Vec<u16>,
    pub ihi: Vec<u16>,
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

/// Moves a pixel's bounds to the luma `y` of `frame` where `y` is strictly
/// beyond them. A bound keeps its frame unless `y` is beyond it by more than
/// [`RANGE_VIOLATION_THRESHOLD`], so frames whose luma differ by less hold a
/// bound in the order they are folded.
fn move_bounds(y: f32, frame: u16, ((lo, hi), (ilo, ihi)): Bounds<'_>) {
    if y < *lo {
        if y < *lo - RANGE_VIOLATION_THRESHOLD {
            *ilo = frame;
        }
        *lo = y;
    }
    if y > *hi {
        if y > *hi + RANGE_VIOLATION_THRESHOLD {
            *ihi = frame;
        }
        *hi = y;
    }
}

impl LumaRange {
    /// An empty range over `pixels` pixels.
    pub fn new(pixels: usize) -> Self {
        Self {
            lo: vec![f32::INFINITY; pixels],
            hi: vec![f32::NEG_INFINITY; pixels],
            ilo: vec![0; pixels],
            ihi: vec![0; pixels],
        }
    }

    /// Folds one frame in, its samples per pixel taken from `samples`. A later
    /// frame moves a bound only when strictly beyond it and takes its frame
    /// only when beyond by more than [`RANGE_VIOLATION_THRESHOLD`], so the
    /// first frame holding a luma keeps it against ulp-level differences; a
    /// pixel outside `covered` is skipped.
    pub fn fold<S: Sample>(&mut self, frame: usize, samples: &[S], covered: Option<&[bool]>) {
        let Some(spp) = samples.len().checked_div(self.lo.len()) else {
            return;
        };
        by_samples!(spp, N => self.fold_n::<S, N>(frame, samples, covered));
    }

    fn fold_n<S: Sample, const N: usize>(
        &mut self,
        frame: usize,
        samples: &[S],
        covered: Option<&[bool]>,
    ) {
        let frame = frame as u16;
        let Self { lo, hi, ilo, ihi } = self;
        let bounds = lo
            .iter_mut()
            .zip(hi.iter_mut())
            .zip(ilo.iter_mut().zip(ihi.iter_mut()));
        let fold_pixel =
            |px: &[S], bounds: Bounds<'_>| move_bounds(luma::<S, N>(px), frame, bounds);
        let pixels = samples.chunks_exact(N).zip(bounds);
        match covered {
            None => pixels.for_each(|(px, bounds)| fold_pixel(px, bounds)),
            Some(covered) => pixels
                .zip(covered)
                .filter(|&(_, &covered)| covered)
                .for_each(|((px, bounds), _)| fold_pixel(px, bounds)),
        }
    }

    /// [`Self::fold`] of `samples`, which also writes them widened into `out`
    /// (resized to their count) in the same pass; every pixel is widened,
    /// only covered ones are folded.
    pub(crate) fn fold_widening<S: Sample>(
        &mut self,
        frame: usize,
        samples: &[S],
        covered: Option<&[bool]>,
        out: &mut Vec<f32>,
    ) {
        let Some(spp) = samples.len().checked_div(self.lo.len()) else {
            return;
        };
        by_samples!(spp, N => self.fold_widening_n::<S, N>(frame, samples, covered, out));
    }

    fn fold_widening_n<S: Sample, const N: usize>(
        &mut self,
        frame: usize,
        samples: &[S],
        covered: Option<&[bool]>,
        out: &mut Vec<f32>,
    ) {
        out.resize(samples.len(), 0.0);
        let frame = frame as u16;
        let Self { lo, hi, ilo, ihi } = self;
        let bounds = lo
            .iter_mut()
            .zip(hi.iter_mut())
            .zip(ilo.iter_mut().zip(ihi.iter_mut()));
        let widen = |px: &[S], out: &mut [f32]| {
            let wide: [f32; N] = std::array::from_fn(|c| px[c].widen());
            out.copy_from_slice(&wide);
            wide
        };
        let pixels = samples
            .chunks_exact(N)
            .zip(out.chunks_exact_mut(N))
            .zip(bounds);
        match covered {
            None => pixels.for_each(|((px, out), bounds)| {
                move_bounds(luma_of(widen(px, out)), frame, bounds);
            }),
            Some(covered) => pixels
                .zip(covered)
                .for_each(|(((px, out), bounds), &covered)| {
                    let wide = widen(px, out);
                    if covered {
                        move_bounds(luma_of(wide), frame, bounds);
                    }
                }),
        }
    }
}

/// One pixel's `(lo, hi)` and `(ilo, ihi)` entries.
type Bounds<'a> = ((&'a mut f32, &'a mut f32), (&'a mut u16, &'a mut u16));

/// Row half-widths of the elliptical structuring element of radius `r`: the
/// widths OpenCV's `MORPH_ELLIPSE` gives a `(2r + 1)` square kernel.
pub fn ellipse_half_widths(r: u32) -> Vec<usize> {
    let r = r as i64;
    (-r..=r)
        .map(|dy| {
            (r as f64 * (((r * r - dy * dy) as f64) / (r * r) as f64).sqrt()).round() as usize
        })
        .collect()
}

/// Per pixel, whether any in-image pixel of the ellipse around it equals
/// `target`. Outside the image never matches.
fn any_in_ellipse(
    flags: &[bool],
    w: usize,
    h: usize,
    half_widths: &[usize],
    target: bool,
) -> Vec<bool> {
    let stride = w + 1;
    let mut count = vec![0u32; stride * h];
    for y in 0..h {
        for x in 0..w {
            count[y * stride + x + 1] =
                count[y * stride + x] + u32::from(flags[y * w + x] == target);
        }
    }
    let r = half_widths.len() / 2;
    let mut out = vec![false; w * h];
    for y in 0..h {
        for x in 0..w {
            out[y * w + x] = half_widths.iter().enumerate().any(|(k, &half)| {
                let Some(row) = (y + k).checked_sub(r).filter(|&row| row < h) else {
                    return false;
                };
                let lo = x.saturating_sub(half);
                let hi = (x + half + 1).min(w);
                count[row * stride + hi] > count[row * stride + lo]
            });
        }
    }
    out
}

/// Morphological opening of `mask` with the ellipse: outside the image
/// erodes nothing and dilates nothing.
fn open(mask: &[bool], w: usize, h: usize, half_widths: &[usize]) -> Vec<bool> {
    let eroded: Vec<bool> = any_in_ellipse(mask, w, h, half_widths, false)
        .into_iter()
        .map(|touches_unset| !touches_unset)
        .collect();
    any_in_ellipse(&eroded, w, h, half_widths, true)
}

/// The decision stage of range projection over a `w x h` tile, per pixel.
pub struct Choice {
    /// The violation `max(0, lo - Y) + max(0, Y - hi)`; 0 where no frame covers.
    pub violation: Vec<f32>,
    /// The frame holding the violated bound (the high one when `Y` is not
    /// below `lo`).
    pub own: Vec<u16>,
    /// The violation mask after the opening.
    pub opened: Vec<bool>,
    /// The frame the 3 x 3 vote picks; 0 where `opened` is false.
    pub chosen: Vec<u16>,
}

/// Decides which pixels of a `composite` leave `range` over a region
/// at least as wide as the opening, and which frame each takes its sample from.
///
/// The violation is `v = max(0, lo - Y) + max(0, Y - hi)` on the composite's
/// luma `Y`; the pixels with `v` above [`RANGE_VIOLATION_THRESHOLD`] are opened
/// with the ellipse of `radius`. Each opened pixel names the frame holding its
/// violated bound, which a 3 x 3 vote over the opened pixels settles: a tie
/// with the leader keeps the pixel's own frame, else the lowest frame with the
/// largest count wins.
pub fn choose<O: Sample>(
    composite: &[O],
    w: usize,
    h: usize,
    range: &LumaRange,
    radius: u32,
) -> Choice {
    let pixels = w * h;
    let spp = composite.len().checked_div(pixels).unwrap_or(1);
    let luma_at: fn(&[O]) -> f32 = by_samples!(spp, N => luma::<O, N>);
    let mut violation = vec![0f32; pixels];
    let mut idx = vec![0u16; pixels];
    let mut violated = vec![false; pixels];
    for p in 0..pixels {
        let (lo, hi) = (range.lo[p], range.hi[p]);
        if lo == f32::INFINITY {
            continue;
        }
        let y = luma_at(&composite[p * spp..(p + 1) * spp]);
        violation[p] = (lo - y).max(0.0) + (y - hi).max(0.0);
        violated[p] = violation[p] > RANGE_VIOLATION_THRESHOLD;
        idx[p] = if y < lo { range.ilo[p] } else { range.ihi[p] };
    }
    let opened = open(&violated, w, h, &ellipse_half_widths(radius));

    let vote = |p: usize| -> u16 {
        let (x, y) = (p % w, p / w);
        let mut seen = [0u16; 9];
        let mut n = 0;
        for ny in y.saturating_sub(1)..=(y + 1).min(h - 1) {
            for nx in x.saturating_sub(1)..=(x + 1).min(w - 1) {
                let q = ny * w + nx;
                if opened[q] {
                    seen[n] = idx[q];
                    n += 1;
                }
            }
        }
        let seen = &seen[..n];
        let count = |u: u16| seen.iter().filter(|&&s| s == u).count();
        let top = seen
            .iter()
            .map(|&u| count(u))
            .max()
            .expect("a pixel counts itself");
        if count(idx[p]) == top {
            idx[p]
        } else {
            seen.iter()
                .copied()
                .filter(|&u| count(u) == top)
                .min()
                .expect("some frame holds the top count")
        }
    };
    let chosen = (0..pixels)
        .map(|p| if opened[p] { vote(p) } else { 0 })
        .collect();
    Choice {
        violation,
        own: idx,
        opened,
        chosen,
    }
}

/// Projects a `composite` toward the range its frames span, re-reading
/// only the frames the opened pixels vote for or hold their bound in, and none
/// if no pixel is opened. Each pixel [`choose`] opens blends toward
/// its chosen frame's sample with weight `clamp(v / RANGE_FEATHER, 0, 1)`; its own
/// frame stands in when the chosen one does not cover it. `range` must have been
/// folded over this context's frames.
pub fn project<S: Sample, O: Sample>(
    ctx: &TileCtx<'_>,
    composite: &mut [O],
    range: &LumaRange,
    radius: u32,
) -> Result<(), AlgorithmError> {
    let spp = ctx.samples_per_pixel()?;
    check_channels(spp)?;
    let spp = spp as usize;
    let rect = ctx.rect();
    let (w, h) = (rect.width as usize, rect.height as usize);
    let Choice {
        violation,
        own: idx,
        opened,
        chosen,
    } = choose(composite, w, h, range, radius);
    let list: Vec<usize> = (0..w * h).filter(|&p| opened[p]).collect();
    if list.is_empty() {
        return Ok(());
    }

    // Only a voted frame or a pixel's own frame supplies a sample; each frame
    // visits the opened pixels that name it.
    let mut slot = vec![usize::MAX; usize::from(u16::MAX) + 1];
    for &p in &list {
        slot[usize::from(chosen[p])] = 0;
        slot[usize::from(idx[p])] = 0;
    }
    let frames: Vec<usize> = (0..slot.len()).filter(|&f| slot[f] == 0).collect();
    for (i, &f) in frames.iter().enumerate() {
        slot[f] = i;
    }
    let mut buckets = vec![Vec::new(); frames.len()];
    for (k, &p) in list.iter().enumerate() {
        let (voted, own) = (slot[usize::from(chosen[p])], slot[usize::from(idx[p])]);
        buckets[voted].push(k);
        if own != voted {
            buckets[own].push(k);
        }
    }

    let mut samples = vec![[0f32; 4]; list.len()];
    let mut from_voted = vec![false; list.len()];
    let reads_before = ctx.frames_read();
    let second_pass = range_second_pass_scope();
    ctx.for_each_listed_frame_as::<S>(&frames, |f, frame, covered| {
        for &k in &buckets[slot[f]] {
            let p = list[k];
            let take = |dst: &mut [f32; 4]| {
                for (c, out) in dst[..spp].iter_mut().enumerate() {
                    *out = frame[p * spp + c].widen();
                }
            };
            if f == usize::from(chosen[p]) && covered.is_none_or(|covered| covered[p]) {
                take(&mut samples[k]);
                from_voted[k] = true;
            } else if f == usize::from(idx[p]) && !from_voted[k] {
                take(&mut samples[k]);
            }
        }
        Ok(())
    })?;
    drop(second_pass);
    record_timing(
        TimingCounter::RangeSecondPassFrameTiles,
        (ctx.frames_read() - reads_before) as u64,
    );

    for (k, &p) in list.iter().enumerate() {
        let a = (violation[p] / RANGE_FEATHER).clamp(0.0, 1.0);
        for c in 0..spp {
            let own = composite[p * spp + c].widen();
            composite[p * spp + c] = O::narrow(a * samples[k][c] + (1.0 - a) * own);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fuse::test_support::tile_of;
    use crate::test_algorithms::MemStack;
    use crate::tile::{Rect, Tile};

    /// A 3-channel frame with `value(x, y)` in every channel.
    fn gray(w: u32, h: u32, value: impl Fn(u32, u32) -> u16) -> Vec<u16> {
        (0..h)
            .flat_map(|y| (0..w).map(move |x| (x, y)))
            .flat_map(|(x, y)| [value(x, y); 3])
            .collect()
    }

    fn tiles(w: u32, h: u32, frames: Vec<Vec<u16>>) -> Vec<Tile> {
        frames.into_iter().map(|f| tile_of(w, h, 3, f)).collect()
    }

    fn range_of(ctx: &TileCtx<'_>, pixels: usize) -> LumaRange {
        let mut range = LumaRange::new(pixels);
        ctx.for_each_frame_as::<u16>(|f, samples, covered| {
            range.fold(f, samples, covered);
            Ok(())
        })
        .unwrap();
        range
    }

    /// Projects a `u16` composite over `frames` at the default radius.
    fn projected(
        w: u32,
        h: u32,
        frames: Vec<Vec<u16>>,
        coverage: &[Option<Vec<bool>>],
        composite: Vec<u16>,
    ) -> Vec<u16> {
        projected_at(RANGE_OPEN_RADIUS, w, h, frames, coverage, composite)
    }

    /// Projects a `u16` composite over `frames` with opening `radius`.
    fn projected_at(
        radius: u32,
        w: u32,
        h: u32,
        frames: Vec<Vec<u16>>,
        coverage: &[Option<Vec<bool>>],
        mut composite: Vec<u16>,
    ) -> Vec<u16> {
        let tiles = tiles(w, h, frames);
        let ctx = TileCtx::new(Rect::new(0, 0, w, h), &tiles).with_coverage(coverage);
        let range = range_of(&ctx, (w * h) as usize);
        project::<u16, u16>(&ctx, &mut composite, &range, radius).unwrap();
        composite
    }

    fn assert_all_gray(frame: &[u16], w: u32, expect: impl Fn(u32, u32) -> u16, what: &str) {
        for (p, px) in frame.chunks(3).enumerate() {
            let (x, y) = (p as u32 % w, p as u32 / w);
            assert_eq!(px, [expect(x, y); 3], "{what} at ({x}, {y})");
        }
    }

    #[test]
    fn opening_radius_reads_the_entry_and_falls_back_to_its_default() {
        let mut cfg = ParamValues::new();
        assert_eq!(opening_radius(&cfg), 4);
        cfg.insert("range-projection-radius".to_string(), ParamValue::Int(7));
        assert_eq!(opening_radius(&cfg), 7);
    }

    #[test]
    fn range_projection_feather_and_vote() {
        // Weight below and above the feather: a violation of 100 blends,
        // one of 1000 takes the frame's sample outright.
        let (w, h) = (16, 16);
        let out = projected(
            w,
            h,
            vec![gray(w, h, |_, _| 10000), gray(w, h, |_, _| 20000)],
            &[],
            gray(w, h, |x, _| if x < 8 { 9900 } else { 9000 }),
        );
        assert_all_gray(&out, w, |x, _| if x < 8 { 9939 } else { 10000 }, "feather");

        // A pixel whose neighbourhood is led by frame 0 takes frame 0's
        // sample although frame 2 holds its violated bound.
        let island = |frame_2_at_island| {
            gray(w, h, move |x, y| {
                if (x, y) == (8, 8) {
                    frame_2_at_island
                } else {
                    20000
                }
            })
        };
        let out = projected(
            w,
            h,
            vec![
                gray(w, h, |_, _| 10000),
                gray(w, h, |_, _| 20000),
                island(5000),
            ],
            &[],
            gray(w, h, |_, _| 1000),
        );
        assert_all_gray(&out, w, |_, _| 10000, "vote");

        // On a tied count the pixel keeps its own frame; the pixel one step
        // along the diagonal is outvoted.
        let (w, h) = (4, 4);
        let spots = |x: u32, y: u32| x == y && x < 2;
        let out = projected(
            w,
            h,
            vec![
                gray(w, h, |x, y| if spots(x, y) { 20000 } else { 10000 }),
                gray(w, h, |x, y| if spots(x, y) { 15000 } else { 12000 }),
            ],
            &[],
            gray(w, h, |_, _| 1000),
        );
        assert_all_gray(
            &out,
            w,
            |x, y| match (x, y) {
                (0, 0) => 15000,
                (1, 1) => 20000,
                _ => 10000,
            },
            "tie",
        );

        // The voted frame does not cover the pixel: the pixel's own frame
        // gives the sample.
        let mut uncovered = vec![true; 16];
        uncovered[(w + 1) as usize] = false;
        let out = projected(
            w,
            h,
            vec![
                gray(w, h, |_, _| 10000),
                gray(w, h, |_, _| 20000),
                gray(w, h, |x, y| if (x, y) == (1, 1) { 5000 } else { 20000 }),
            ],
            &[Some(uncovered), None, None],
            gray(w, h, |_, _| 1000),
        );
        assert_all_gray(
            &out,
            w,
            |x, y| if (x, y) == (1, 1) { 5000 } else { 10000 },
            "coverage",
        );
    }

    #[test]
    fn range_projection_opens_only_violations_as_wide_as_the_opening_disc() {
        // Row half-widths of the `MORPH_ELLIPSE` kernel of each declared
        // radius, computed outside the crate.
        let discs: [(u32, &[i32]); 7] = [
            (2, &[0, 2, 2, 2, 0]),
            (3, &[0, 2, 3, 3, 3, 2, 0]),
            (4, &[0, 3, 3, 4, 4, 4, 3, 3, 0]),
            (5, &[0, 3, 4, 5, 5, 5, 5, 5, 4, 3, 0]),
            (6, &[0, 3, 4, 5, 6, 6, 6, 6, 6, 5, 4, 3, 0]),
            (7, &[0, 4, 5, 6, 6, 7, 7, 7, 7, 7, 6, 6, 5, 4, 0]),
            (8, &[0, 4, 5, 6, 7, 7, 8, 8, 8, 8, 8, 7, 7, 6, 5, 4, 0]),
        ];
        let (w, h, centre) = (32u32, 32u32, 16i32);
        for (radius, half_widths) in discs {
            let r = radius as i32;
            let run = |inside: &dyn Fn(u32, u32) -> bool, violated: u16| {
                let composite = gray(w, h, |x, y| if inside(x, y) { violated } else { 25000 });
                let out = projected_at(
                    radius,
                    w,
                    h,
                    vec![gray(w, h, |_, _| 20000), gray(w, h, |_, _| 30000)],
                    &[],
                    composite.clone(),
                );
                (composite, out)
            };
            let ellipse = |x: u32, y: u32, skip_top: bool| {
                let (dx, dy) = (x as i32 - centre, y as i32 - centre);
                (-r..=r).contains(&dy)
                    && dx.abs() <= half_widths[(dy + r) as usize]
                    && !(skip_top && (dx, dy) == (0, -r))
            };

            let (_, out) = run(&|x, y| ellipse(x, y, false), 19000);
            assert_all_gray(
                &out,
                w,
                |x, y| if ellipse(x, y, false) { 20000 } else { 25000 },
                &format!("ellipse, radius {radius}"),
            );

            let (composite, out) = run(&|x, y| ellipse(x, y, true), 19000);
            assert_eq!(
                out, composite,
                "radius {radius}: the region less its top pixel is not opened"
            );

            let side = 2 * radius - 1;
            let start = centre as u32 - radius + 1;
            let (composite, out) = run(
                &|x, y| (start..start + side).contains(&x) && (start..start + side).contains(&y),
                18000,
            );
            assert_eq!(
                out, composite,
                "radius {radius}: a square of side {side} is not opened"
            );
        }
    }

    const SIZE: u32 = 64;
    const BLOCK: (u32, u32) = (9, 13);
    const LINE: (u32, u32) = (50, 12);

    fn textured(frame: u32) -> Vec<u16> {
        gray(SIZE, SIZE, |x, y| {
            let h = (x * 7919 + y * 104_729 + frame * 1_299_709).wrapping_mul(2_654_435_761);
            10000 + ((h >> 16) % 40000) as u16
        })
    }

    /// `base` with a 24 x 24 block and a 1 x 40 line 4096 counts below each
    /// pixel's lowest source luma.
    fn planted(base: &[u16], range: &LumaRange) -> Vec<u16> {
        let mut out = base.to_vec();
        let below = |out: &mut Vec<u16>, x: u32, y: u32| {
            let p = (y * SIZE + x) as usize;
            out[p * 3..p * 3 + 3].fill((range.lo[p] - 4096.0).round() as u16);
        };
        for y in BLOCK.0..BLOCK.0 + 24 {
            for x in BLOCK.1..BLOCK.1 + 24 {
                below(&mut out, x, y);
            }
        }
        for x in LINE.1..LINE.1 + 40 {
            below(&mut out, x, LINE.0);
        }
        out
    }

    fn violation(composite: &[u16], range: &LumaRange, p: usize) -> f32 {
        let y = luma::<u16, 3>(&composite[p * 3..p * 3 + 3]);
        (range.lo[p] - y).max(0.0) + (y - range.hi[p]).max(0.0)
    }

    #[test]
    fn range_projection_identity_plants() {
        let frames: Vec<Vec<u16>> = (0..3).map(textured).collect();
        let tiles = tiles(SIZE, SIZE, frames.clone());
        let ctx = TileCtx::new(Rect::new(0, 0, SIZE, SIZE), &tiles);
        let range = range_of(&ctx, (SIZE * SIZE) as usize);

        let mut first = frames[0].clone();
        project::<u16, u16>(&ctx, &mut first, &range, RANGE_OPEN_RADIUS).unwrap();
        assert_eq!(
            first, frames[0],
            "a composite equal to frame 0 comes back unchanged"
        );

        let before = planted(&frames[0], &range);
        let mut after = before.clone();
        project::<u16, u16>(&ctx, &mut after, &range, RANGE_OPEN_RADIUS).unwrap();
        let inner = || {
            (BLOCK.0 + 4..BLOCK.0 + 20)
                .flat_map(|y| (BLOCK.1 + 4..BLOCK.1 + 20).map(move |x| (y * SIZE + x) as usize))
        };
        let min_before = inner()
            .map(|p| violation(&before, &range, p))
            .fold(f32::MAX, f32::min);
        let max_after = inner()
            .map(|p| violation(&after, &range, p))
            .fold(0.0, f32::max);
        assert!(
            min_before > 4000.0,
            "the planted block violates: {min_before}"
        );
        assert_eq!(
            max_after, 0.0,
            "the block's interior is back inside the range"
        );

        let line =
            (LINE.0 * SIZE + LINE.1) as usize * 3..(LINE.0 * SIZE + LINE.1 + 40) as usize * 3;
        assert_ne!(
            before[line.clone()],
            frames[0][line.clone()],
            "the line is planted"
        );
        assert_eq!(
            after[line.clone()],
            before[line],
            "the 1 px line is left alone"
        );
    }

    /// `project` as a visit of every frame, the reference the subset visit
    /// must reproduce.
    fn project_over_every_frame<S: Sample, O: Sample>(
        ctx: &TileCtx<'_>,
        composite: &mut [O],
        range: &LumaRange,
        radius: u32,
    ) {
        let rect = ctx.rect();
        let (w, h) = (rect.width as usize, rect.height as usize);
        let Choice {
            violation,
            own,
            opened,
            chosen,
        } = choose(composite, w, h, range, radius);
        let list: Vec<usize> = (0..w * h).filter(|&p| opened[p]).collect();
        let mut samples = vec![[0f32; 3]; list.len()];
        let mut from_voted = vec![false; list.len()];
        ctx.for_each_frame_as::<S>(|f, frame, covered| {
            for (k, &p) in list.iter().enumerate() {
                let take = |dst: &mut [f32; 3]| {
                    for (c, out) in dst.iter_mut().enumerate() {
                        *out = frame[p * 3 + c].widen();
                    }
                };
                if f == usize::from(chosen[p]) && covered.is_none_or(|covered| covered[p]) {
                    take(&mut samples[k]);
                    from_voted[k] = true;
                } else if f == usize::from(own[p]) && !from_voted[k] {
                    take(&mut samples[k]);
                }
            }
            Ok(())
        })
        .unwrap();
        for (k, &p) in list.iter().enumerate() {
            let a = (violation[p] / RANGE_FEATHER).clamp(0.0, 1.0);
            for c in 0..3 {
                let before = composite[p * 3 + c].widen();
                composite[p * 3 + c] = O::narrow(a * samples[k][c] + (1.0 - a) * before);
            }
        }
    }

    /// Frames 2 to 5 sit strictly between frame 0 (the lowest luma) and frame
    /// 1 (the highest), so a composite below the range is voted to frame 0
    /// and, at (8, 8), to frame 2 as the island's own frame.
    fn island_frames(w: u32, h: u32) -> Vec<Vec<u16>> {
        let mut frames = vec![gray(w, h, |_, _| 10000), gray(w, h, |_, _| 30000)];
        frames.push(gray(
            w,
            h,
            |x, y| if (x, y) == (8, 8) { 5000 } else { 20000 },
        ));
        frames.extend((3..6).map(|k| gray(w, h, move |_, _| 12000 + 1000 * k as u16)));
        frames
    }

    fn voted_frames(composite: &[u16], range: &LumaRange, w: u32, h: u32) -> Vec<usize> {
        let Choice {
            own,
            opened,
            chosen,
            ..
        } = choose(composite, w as usize, h as usize, range, RANGE_OPEN_RADIUS);
        let mut frames: Vec<usize> = (0..opened.len())
            .filter(|&p| opened[p])
            .flat_map(|p| [usize::from(own[p]), usize::from(chosen[p])])
            .collect();
        frames.sort_unstable();
        frames.dedup();
        frames
    }

    #[test]
    fn range_projection_second_pass_reads_only_voted_frames() {
        let (w, h) = (16, 16);
        let rect = Rect::new(0, 0, w, h);
        let frames = island_frames(w, h);
        let resident_tiles = tiles(w, h, frames.clone());
        let resident = TileCtx::new(rect, &resident_tiles);
        let range = range_of(&resident, (w * h) as usize);
        let composite = gray(w, h, |_, _| 1000);
        assert_eq!(
            voted_frames(&composite, &range, w, h),
            [0, 2],
            "the scene votes for two of six frames"
        );

        let wide: Vec<Vec<f32>> = frames
            .iter()
            .map(|f| f.iter().map(|&v| f32::from(v)).collect())
            .collect();
        let as_u16 = MemStack::new(w, h, 3, frames);
        let as_f32 = MemStack::new(w, h, 3, wide);
        let on_demand_u16 = TileCtx::on_demand(rect, 6, 3, &as_u16);
        let on_demand_f32 = TileCtx::on_demand(rect, 6, 3, &as_f32);

        let reads = |ctx: &TileCtx<'_>| {
            let before = ctx.frames_read();
            let mut out = composite.clone();
            project::<u16, u16>(ctx, &mut out, &range, RANGE_OPEN_RADIUS).unwrap();
            (out, ctx.frames_read() - before)
        };
        let (from_resident, read) = reads(&resident);
        assert_eq!(read, 2, "resident: frames 0 and 2 only");
        let (from_u16, read) = reads(&on_demand_u16);
        assert_eq!(read, 2, "on demand: frames 0 and 2 only");
        assert_eq!(from_u16, from_resident);

        let mut every = composite.clone();
        project_over_every_frame::<u16, u16>(&resident, &mut every, &range, RANGE_OPEN_RADIUS);
        assert_eq!(from_resident, every, "u16 output equals the full visit");
        assert_ne!(every, composite, "the projection changes the composite");

        let wide_composite: Vec<f32> = composite.iter().map(|&v| f32::from(v) - 0.25).collect();
        let before = on_demand_f32.frames_read();
        let mut subset = wide_composite.clone();
        project::<f32, f32>(&on_demand_f32, &mut subset, &range, RANGE_OPEN_RADIUS).unwrap();
        assert_eq!(on_demand_f32.frames_read() - before, 2);
        let mut every = wide_composite.clone();
        project_over_every_frame::<f32, f32>(&on_demand_f32, &mut every, &range, RANGE_OPEN_RADIUS);
        let bits = |v: &[f32]| v.iter().map(|x| x.to_bits()).collect::<Vec<_>>();
        assert_eq!(
            bits(&subset),
            bits(&every),
            "f32 output equals the full visit"
        );
        assert_ne!(subset, wide_composite);

        // Textured frames spread the votes over many frames: the reads equal
        // the distinct frames the vote and the pixels' own frames name.
        let textured_frames: Vec<Vec<u16>> = (0..8).map(textured).collect();
        let textured_tiles = tiles(SIZE, SIZE, textured_frames);
        let ctx = TileCtx::new(Rect::new(0, 0, SIZE, SIZE), &textured_tiles);
        let range = range_of(&ctx, (SIZE * SIZE) as usize);
        let composite = planted(&textured_tiles[0].samples, &range);
        let wanted = voted_frames(&composite, &range, SIZE, SIZE);
        assert!(wanted.len() >= 2, "the planted block spans frames");
        let before = ctx.frames_read();
        let mut subset = composite.clone();
        project::<u16, u16>(&ctx, &mut subset, &range, RANGE_OPEN_RADIUS).unwrap();
        assert_eq!(ctx.frames_read() - before, wanted.len());
        let mut every = composite.clone();
        project_over_every_frame::<u16, u16>(&ctx, &mut every, &range, RANGE_OPEN_RADIUS);
        assert_eq!(subset, every);
    }

    #[test]
    fn range_projection_with_coverage_matches_the_every_frame_visit() {
        let frames: Vec<Vec<u16>> = (0..8).map(textured).collect();
        let tiles = tiles(SIZE, SIZE, frames.clone());
        let pixels = (SIZE * SIZE) as usize;
        let coverage: Vec<Option<Vec<bool>>> = (0..8)
            .map(|f| (f % 3 != 0).then(|| (0..pixels).map(|p| (p + f) % 5 != 0).collect()))
            .collect();
        let ctx = TileCtx::new(Rect::new(0, 0, SIZE, SIZE), &tiles).with_coverage(&coverage);
        let range = range_of(&ctx, pixels);
        let composite = planted(&frames[0], &range);
        assert!(
            !voted_frames(&composite, &range, SIZE, SIZE).is_empty(),
            "the planted block opens"
        );

        let mut subset = composite.clone();
        project::<u16, u16>(&ctx, &mut subset, &range, RANGE_OPEN_RADIUS).unwrap();
        let mut every = composite.clone();
        project_over_every_frame::<u16, u16>(&ctx, &mut every, &range, RANGE_OPEN_RADIUS);
        assert_eq!(subset, every, "u16 output");
        assert_ne!(subset, composite);

        let wide: Vec<f32> = composite.iter().map(|&v| f32::from(v) + 0.5).collect();
        let mut subset = wide.clone();
        project::<u16, f32>(&ctx, &mut subset, &range, RANGE_OPEN_RADIUS).unwrap();
        let mut every = wide.clone();
        project_over_every_frame::<u16, f32>(&ctx, &mut every, &range, RANGE_OPEN_RADIUS);
        let bits = |v: &[f32]| v.iter().map(|x| x.to_bits()).collect::<Vec<_>>();
        assert_eq!(bits(&subset), bits(&every), "f32 output");
        assert_ne!(subset, wide);
    }

    /// Folds `frames` (odd ones restricted to `mask`) with `LumaRange::fold`
    /// and with a per-pixel reference, and asserts the two agree bit for bit.
    fn assert_fold_matches_reference<S: Sample>(
        frames: &[Vec<S>],
        pixels: usize,
        mask: Option<&[bool]>,
    ) {
        let mut folded = LumaRange::new(pixels);
        let mut direct = LumaRange::new(pixels);
        for (f, samples) in frames.iter().enumerate() {
            let covered = mask.filter(|_| f % 2 == 1);
            folded.fold(f, samples, covered);
            for p in 0..pixels {
                if covered.is_some_and(|covered| !covered[p]) {
                    continue;
                }
                let y = luma::<S, 3>(&samples[p * 3..p * 3 + 3]);
                if y < direct.lo[p] {
                    (direct.lo[p], direct.ilo[p]) = (y, f as u16);
                }
                if y > direct.hi[p] {
                    (direct.hi[p], direct.ihi[p]) = (y, f as u16);
                }
            }
        }
        let bits = |v: &[f32]| v.iter().map(|x| x.to_bits()).collect::<Vec<_>>();
        assert_eq!(bits(&folded.lo), bits(&direct.lo), "{pixels} px: lo");
        assert_eq!(bits(&folded.hi), bits(&direct.hi), "{pixels} px: hi");
        assert_eq!(folded.ilo, direct.ilo, "{pixels} px: ilo");
        assert_eq!(folded.ihi, direct.ihi, "{pixels} px: ihi");
    }

    /// Five frames of `pixels` pixels on a nine-level grid, so lumas tie
    /// across frames; frames 3 and 4 are identical.
    fn tying_frames<S: Sample>(pixels: usize, sample: impl Fn(u32) -> S) -> Vec<Vec<S>> {
        (0..5u32)
            .map(|f| {
                (0..pixels * 3)
                    .map(|i| {
                        let h =
                            (i as u32 * 7919 + f.min(3) * 1_299_709).wrapping_mul(2_654_435_761);
                        sample((h >> 16) % 9)
                    })
                    .collect()
            })
            .collect()
    }

    #[test]
    fn luma_range_fold_matches_a_direct_reference() {
        let pixels = (SIZE * SIZE) as usize;
        let frames: Vec<Vec<u16>> = (0..6)
            .map(|f| {
                // Frames 3 to 5 are identical, so a bound they hold is a tie.
                let mut samples = textured(f.min(3));
                if f == 2 {
                    samples[..300].fill(0);
                }
                samples
            })
            .collect();
        let masks: [Option<Vec<bool>>; 3] = [
            None,
            Some((0..pixels).map(|p| p % 3 != 1).collect()),
            Some(vec![false; pixels]),
        ];
        for mask in &masks {
            assert_fold_matches_reference(&frames, pixels, mask.as_deref());
        }

        // Pixel counts 1, 7, 8 and 9, and a non-square tile.
        for pixels in [1, 7, 8, 9, 37 * 23] {
            let mask: Vec<bool> = (0..pixels).map(|p| p % 4 != 2).collect();
            let u16_frames = tying_frames(pixels, |v| 1000 * v as u16);
            let mut f32_frames = tying_frames(pixels, |v| 0.5 * 1000.0 * v as f32);
            f32_frames[2][pixels * 3 / 2] = f32::NAN;
            for mask in [None, Some(mask.as_slice())] {
                assert_fold_matches_reference(&u16_frames, pixels, mask);
                assert_fold_matches_reference(&f32_frames, pixels, mask);
            }
        }
    }

    /// Folds `frames` (odd ones restricted to `mask`) with the widen followed
    /// by `fold` and with `fold_widening`, and asserts planes and ranges agree
    /// bit for bit; `out` starts as another frame's longer samples or empty.
    fn assert_fold_widening_matches<S: Sample>(
        frames: &[Vec<S>],
        pixels: usize,
        mask: Option<&[bool]>,
    ) {
        let bits = |v: &[f32]| v.iter().map(|x| x.to_bits()).collect::<Vec<_>>();
        for stale in [vec![7.5f32; pixels * 3 + 11], Vec::new()] {
            let mut separate = LumaRange::new(pixels);
            let mut fused = LumaRange::new(pixels);
            let mut out = stale;
            for (f, samples) in frames.iter().enumerate() {
                let covered = mask.filter(|_| f % 2 == 1);
                separate.fold(f, samples, covered);
                let widened: Vec<f32> = samples.iter().map(|&s| s.widen()).collect();
                fused.fold_widening(f, samples, covered, &mut out);
                assert_eq!(bits(&out), bits(&widened), "{pixels} px, frame {f}: plane");
            }
            assert_eq!(bits(&fused.lo), bits(&separate.lo), "{pixels} px: lo");
            assert_eq!(bits(&fused.hi), bits(&separate.hi), "{pixels} px: hi");
            assert_eq!(fused.ilo, separate.ilo, "{pixels} px: ilo");
            assert_eq!(fused.ihi, separate.ihi, "{pixels} px: ihi");
        }
    }

    #[test]
    fn fold_widening_matches_the_widen_then_fold() {
        for pixels in [1, 7, 37 * 23] {
            let mask: Vec<bool> = (0..pixels).map(|p| p % 4 != 2).collect();
            let u16_frames = tying_frames(pixels, |v| 1000 * v as u16);
            let mut f32_frames = tying_frames(pixels, |v| 0.5 * 1000.0 * v as f32);
            f32_frames[2][pixels * 3 / 2] = f32::NAN;
            for mask in [None, Some(mask.as_slice())] {
                assert_fold_widening_matches(&u16_frames, pixels, mask);
                assert_fold_widening_matches(&f32_frames, pixels, mask);
            }
        }
    }

    #[test]
    fn range_projection_keeps_the_f32_output() {
        let frames: Vec<Vec<u16>> = (0..3).map(textured).collect();
        let tiles = tiles(SIZE, SIZE, frames.clone());
        let ctx = TileCtx::new(Rect::new(0, 0, SIZE, SIZE), &tiles);
        let range = range_of(&ctx, (SIZE * SIZE) as usize);

        let mut composite: Vec<f32> = planted(&frames[0], &range)
            .iter()
            .map(|&v| f32::from(v))
            .collect();
        let (high, low) = ((60 * SIZE + 40) as usize, (58 * SIZE + 4) as usize);
        composite[high * 3..high * 3 + 3].fill(70000.0);
        composite[low * 3..low * 3 + 3].fill(-500.0);
        let planted_block = composite.clone();
        project::<u16, f32>(&ctx, &mut composite, &range, RANGE_OPEN_RADIUS).unwrap();

        for p in [high, low] {
            for c in 0..3 {
                assert_eq!(
                    composite[p * 3 + c].to_bits(),
                    planted_block[p * 3 + c].to_bits(),
                    "pixel {p}"
                );
            }
        }
        let centre = ((BLOCK.0 + 12) * SIZE + BLOCK.1 + 12) as usize * 3;
        assert!(
            frames
                .iter()
                .any(|f| (0..3).all(|c| composite[centre + c] == f32::from(f[centre + c]))),
            "the planted block takes a source sample"
        );
        let untouched = (0..SIZE * SIZE).map(|p| p as usize).filter(|&p| {
            let (x, y) = (p as u32 % SIZE, p as u32 / SIZE);
            !(BLOCK.0..BLOCK.0 + 24).contains(&y) || !(BLOCK.1..BLOCK.1 + 24).contains(&x)
        });
        for p in untouched {
            assert_eq!(
                composite[p * 3..p * 3 + 3]
                    .iter()
                    .map(|v| v.to_bits())
                    .collect::<Vec<_>>(),
                planted_block[p * 3..p * 3 + 3]
                    .iter()
                    .map(|v| v.to_bits())
                    .collect::<Vec<_>>(),
                "pixel {p}"
            );
        }
    }

    /// A flat 12 x 12 region of `sample` whose range's upper bound sits
    /// `RANGE_VIOLATION_THRESHOLD` below its luma opens nothing; the next bound
    /// down opens all of it.
    fn assert_threshold_edge<O: Sample>(label: &str, sample: O) {
        let (w, h) = (12usize, 12usize);
        let composite = vec![sample; w * h * 3];
        let y = luma::<O, 3>(&composite[..3]);
        let choose_with_bound = |hi: f32| {
            let mut range = LumaRange::new(w * h);
            range.lo.fill(0.0);
            range.hi.fill(hi);
            choose::<O>(&composite, w, h, &range, 2)
        };
        let at = choose_with_bound(y - RANGE_VIOLATION_THRESHOLD);
        assert_eq!(
            at.violation[0], RANGE_VIOLATION_THRESHOLD,
            "{label}: the violation at the threshold"
        );
        assert!(
            at.opened.iter().all(|&o| !o),
            "{label}: a violation at the threshold must not open"
        );
        let above = choose_with_bound((y - RANGE_VIOLATION_THRESHOLD).next_down());
        assert!(
            above.violation[0] > RANGE_VIOLATION_THRESHOLD,
            "{label}: the violation above the threshold"
        );
        assert!(
            above.opened.iter().all(|&o| o),
            "{label}: a violation above the threshold must open the region"
        );
    }

    #[test]
    fn violation_at_the_threshold_does_not_open() {
        assert_threshold_edge("u16 near 1000", 1000u16);
        assert_threshold_edge("u16 near 60000", 60000u16);
        assert_threshold_edge("f32 near 1000", 1000.5f32);
        assert_threshold_edge("f32 near 60000", 60000.25f32);
    }

    #[test]
    fn a_bound_keeps_its_frame_against_a_luma_within_the_threshold() {
        // One pixel whose luma is `value` in each frame, folded in order.
        let fold = |values: &[f32], covered: &[bool]| {
            let mut range = LumaRange::new(1);
            for (f, (&v, &covered)) in values.iter().zip(covered).enumerate() {
                range.fold(f, &[v; 3], Some(&[covered]));
            }
            range
        };
        let all = [true; 3];
        // Falling by 0.01 stays in frame 0, a further 0.04 takes frame 2;
        // the bound itself follows the lowest luma.
        let low = fold(&[1000.0, 999.99, 999.95], &all);
        assert_eq!((low.ilo[0], low.ihi[0]), (2, 0), "low bound frames");
        let held = fold(&[1000.0, 999.99, 999.99], &all);
        assert_eq!(held.ilo[0], 0, "a drop within the threshold keeps frame 0");
        assert!(
            held.lo[0] < luma::<f32, 3>(&[1000.0f32; 3]),
            "the bound still moves"
        );
        // The mirror image on the high bound.
        let high = fold(&[1000.0, 1000.01, 1000.05], &all);
        assert_eq!((high.ilo[0], high.ihi[0]), (0, 2), "high bound frames");
        assert_eq!(fold(&[1000.0, 1000.01, 1000.01], &all).ihi[0], 0);
        // The first covered frame takes a bound outright.
        let late = fold(&[1000.0, 1000.0, 1000.0], &[false, true, true]);
        assert_eq!((late.ilo[0], late.ihi[0]), (1, 1), "first covered frame");
    }
}
