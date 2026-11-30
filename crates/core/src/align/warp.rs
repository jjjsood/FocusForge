// SPDX-License-Identifier: GPL-3.0-or-later

//! The tiled warp: a destination-driven bicubic Catmull-Rom resampler,
//! held to **1 LSB** at 16-bit against its GPU twin. Every ordering,
//! rounding and border choice below is binding for that parity test, not
//! incidental.
//!
//! # Kernel
//!
//! Bicubic Catmull-Rom, `a = -0.5`, four taps per axis, weights in Horner
//! form (`t` the `f32` fractional part of the source coordinate):
//!
//! ```text
//! w[-1] = t*(t*(-0.5*t + 1.0) - 0.5)
//! w[ 0] = t*t*(1.5*t - 2.5) + 1.0
//! w[ 1] = t*(t*(-1.5*t + 2.0) + 0.5)
//! w[ 2] = t*t*(0.5*t - 0.5)
//! ```
//!
//! The four weights sum to exactly `1` for every `t`, and are exactly
//! `[0, 1, 0, 0]` at `t == 0` -- which is what makes an identity warp and an
//! integer-pixel translation bit-exact: at `t == 0` the kernel degenerates
//! to picking the single sample at `w[0]`'s tap with no blending.
//!
//! # Accumulation order and precision
//!
//! Coordinates are `f64` (`Transform::map_point`); the fractional part `t`
//! is formed in `f64` and cast to `f32` **exactly once**. Sample
//! accumulation is `f32` throughout, in a **pinned order** because `f32`
//! addition is not associative: horizontal first, four taps in increasing
//! tap index, then the four row results combined vertically in increasing
//! tap index -- mirroring the pass order `crate::fuse::pyramid` pins.
//!
//! The parity contract this precision scheme buys is **measured, not
//! structural**: "≤ 1 LSB on the fixture," because WGSL has no `f64`, so an
//! `f64` coordinate path can never be bit-exact against its GPU twin --
//! only close enough for the fixtures actually tested. It can exceed 1 LSB
//! where large coordinates meet a steep gradient: `ulp(8192.0f32) ~= 9.8e-4`
//! px of coordinate rounding, against a ~1117 LSB/px neighbour delta (the
//! fixture's measured worst case), is already ~1 LSB of sample error from
//! rounding alone. The 512 px fixture never reaches that regime, which is
//! why the parity test (`crates/core/tests/warp.rs`,
//! `coordinate_precision_worst_case_is_measured`) uses a far-origin
//! synthetic profile instead. Re-measure this claim whenever the kernel
//! changes.
//!
//! Out-conversion to `u16` is [`Sample::narrow`]:
//!
//! ```text
//! (v.clamp(0.0, 65535.0) + 0.5).floor() as u16
//! ```
//!
//! written as that expression and **never** as the word "round" --
//! Rust's `f32::round` is half-away-from-zero, WGSL's `round()` is
//! ties-to-even, and the word alone is a **1 LSB** parity failure by
//! construction. `u16 as f32` in is lossless. An `f32` warp
//! ([`warp_samples_into`] over `f32`) keeps the accumulated value as it is:
//! overshoot above 65535 and ringing below 0 pass through unclamped.
//!
//! # Border taps and coverage
//!
//! A destination pixel's coverage is decided by its **centre**:
//! `map_point` returning `None`, or a mapped coordinate outside
//! `0.0 ..= (dim - 1) as f64` on the source frame, makes the pixel
//! uncovered and its sample `0` -- independent of the kernel radius. A
//! covered pixel's own 4x4 tap window may still reach past the source
//! frame edge; those tap *indices* are clamped to the edge exactly as
//! `crate::fuse::pyramid` clamps its reduce/expand taps, and the pixel
//! stays covered.
//!
//! An affine map whose unclamped footprint lies inside the source window skips
//! the divide (`w == 1.0`), centre test, clamps and window check: its `f64`
//! rounding is monotone per axis, so none can fire and no bit changes. A
//! warped read ([`warp_tile_samples_into`]) allocates its source buffer and,
//! only when a pixel is uncovered, the mask; it warps straight into `out`.

use std::num::NonZeroU32;

use crate::algorithm::{AlgorithmError, TileReader};
use crate::align::error::AlignError;
use crate::align::transform::{SourceFootprint, Transform};
use crate::tile::{Rect, Sample, Tile};

/// The four Catmull-Rom (`a = -0.5`) weights for fractional offset `t`
/// (`0.0 <= t < 1.0`), in tap order `[-1, 0, 1, 2]` relative to
/// `floor(coordinate)`.
///
/// Written in Horner form; sums to exactly `1.0` for every `t`, and is
/// exactly `[0.0, 1.0, 0.0, 0.0]` at `t == 0.0`.
///
/// `pub(crate)`: `crate::align::ecc`'s inner-loop sampler reuses this
/// kernel, so there is one interpolation kernel in the crate.
pub(crate) fn catmull_rom_weights(t: f32) -> [f32; 4] {
    [
        t * (t * (-0.5 * t + 1.0) - 0.5),
        t * t * (1.5 * t - 2.5) + 1.0,
        t * (t * (-1.5 * t + 2.0) + 0.5),
        t * t * (0.5 * t - 0.5),
    ]
}

/// The output of a tiled warp: the resampled [`Tile`] plus per-pixel
/// coverage beside it. `covered.len() == rect.width * rect.height`, one
/// entry per **pixel**, never per sample -- the same invariant and wording
/// as `crate::algorithm::TileOutput`'s Z-Map. `Tile` itself carries no
/// coverage; a destination pixel this warp could not cover has sample `0`
/// in `tile` and `false` at the matching index in `covered`.
#[derive(Debug, Clone, PartialEq)]
pub struct WarpedTile {
    pub tile: Tile,
    pub covered: Vec<bool>,
}

/// Clamps a signed tap coordinate to `0..dim` (clamp-to-edge), returning it
/// as `i64` for further arithmetic.
#[inline]
pub fn clamp_tap(v: i64, dim: u32) -> i64 {
    v.clamp(0, dim as i64 - 1)
}

/// Warps `dst` out of `src` (whose own `rect` is in the same absolute
/// `frame`-pixel coordinate space) through `t`, writing samples into
/// `out_samples` and coverage into `out_covered`.
///
/// `out_samples.len()` must equal exactly
/// `dst.width * dst.height * src.samples_per_pixel`
/// ([`AlignError::BufferSize`] otherwise) and `out_covered.len()` must equal
/// exactly `dst.width * dst.height`. A covered destination pixel whose
/// (edge-clamped) 4x4 tap window is not fully inside `src.rect` is
/// [`AlignError::SourceTileTooSmall`] -- never clamped to `src`, never
/// silently partial.
pub fn warp_from_tile_into(
    src: &Tile,
    frame: (u32, u32),
    dst: Rect,
    t: &Transform,
    out_samples: &mut [u16],
    out_covered: &mut [bool],
) -> Result<(), AlignError> {
    warp_samples_into(
        &src.samples,
        src.rect,
        src.samples_per_pixel,
        frame,
        dst,
        t,
        out_samples,
        out_covered,
    )
}

/// [`warp_from_tile_into`] over `samples`, the interleaved `samples_per_pixel`
/// samples of `src_rect`, in any [`Sample`] type. The result is narrowed by
/// `S::narrow`, so `f32` keeps overshoot and `u16` clips.
#[allow(clippy::too_many_arguments)] // the tile's parts, the frame, the target and the two outputs
pub fn warp_samples_into<S: Sample>(
    samples: &[S],
    src_rect: Rect,
    samples_per_pixel: u32,
    frame: (u32, u32),
    dst: Rect,
    t: &Transform,
    out_samples: &mut [S],
    out_covered: &mut [bool],
) -> Result<(), AlignError> {
    let spp = samples_per_pixel as usize;
    let pixel_count = dst.width as usize * dst.height as usize;
    let expected_samples = pixel_count * spp;
    if out_samples.len() != expected_samples {
        return Err(AlignError::BufferSize {
            expected: expected_samples,
            got: out_samples.len(),
        });
    }
    if out_covered.len() != pixel_count {
        return Err(AlignError::BufferSize {
            expected: pixel_count,
            got: out_covered.len(),
        });
    }

    let window = SourceWindow::new(samples, src_rect, spp, frame, dst, t);
    for dy in 0..dst.height {
        for dx in 0..dst.width {
            let pixel_idx = dy as usize * dst.width as usize + dx as usize;
            out_covered[pixel_idx] = window.warp_pixel(
                frame,
                t,
                dst.x + dx,
                dst.y + dy,
                &mut out_samples[pixel_idx * spp..(pixel_idx + 1) * spp],
            )?;
        }
    }

    Ok(())
}

/// The interleaved samples of `rect`, in absolute frame coordinates.
struct SourceWindow<'a, S> {
    samples: &'a [S],
    rect: Rect,
    spp: usize,
    /// Every pixel of the destination rect maps, with a constant `w`, to a
    /// covered centre whose unclamped 4x4 taps lie inside the frame and `rect`.
    interior: bool,
    /// The bottom-right matrix entry is exactly 1, so an interior pixel's `w`
    /// is 1 and needs no divide.
    unit_w: bool,
}

impl<'a, S: Sample> SourceWindow<'a, S> {
    /// The window over `samples` for warping `dst` of a `frame`-sized frame
    /// through `t`.
    fn new(
        samples: &'a [S],
        rect: Rect,
        spp: usize,
        frame: (u32, u32),
        dst: Rect,
        t: &Transform,
    ) -> Self {
        // A bottom row `[0, 0, m22]` makes `w` constant, and dividing by a constant
        // is monotone, so the footprint's corners bound every pixel's centre.
        let interior = t.m[2][0] == 0.0
            && t.m[2][1] == 0.0
            && matches!(
                t.source_footprint(dst, frame),
                Ok(SourceFootprint::Covers { read, clamped: false })
                    if read.x >= rect.x
                        && read.y >= rect.y
                        && read.x + read.width <= rect.x + rect.width
                        && read.y + read.height <= rect.y + rect.height
            );
        SourceWindow {
            samples,
            rect,
            spp,
            interior,
            unit_w: t.m[2][2] == 1.0,
        }
    }

    /// Warps destination pixel `(x, y)` through `t` into `out` (one sample
    /// per channel) and returns whether its centre is covered. An uncovered
    /// pixel writes zero samples.
    fn warp_pixel(
        &self,
        frame: (u32, u32),
        t: &Transform,
        x: u32,
        y: u32,
        out: &mut [S],
    ) -> Result<bool, AlignError> {
        let (frame_w, frame_h) = frame;
        let src_rect = self.rect;
        let spp = self.spp;
        let src_stride = src_rect.width as usize * spp;

        // Reads one sample of channel `c` at absolute frame coordinates
        // `(col, row)`, which must already be edge-clamped into `0..frame_w` /
        // `0..frame_h` and verified inside `src.rect`.
        let sample = |col: i64, row: i64, c: usize| -> f32 {
            let x = (col as u32 - src_rect.x) as usize;
            let y = (row as u32 - src_rect.y) as usize;
            self.samples[y * src_stride + x * spp + c].widen()
        };

        let (sx, sy) = if self.interior && self.unit_w {
            // `map_point` with `w == 1.0`, whose divide changes no bit.
            let m = t.m;
            let (x, y) = (x as f64, y as f64);
            (
                m[0][0] * x + m[0][1] * y + m[0][2],
                m[1][0] * x + m[1][1] * y + m[1][2],
            )
        } else if self.interior {
            t.map_point(x as f64, y as f64)
                .expect("a constant w admitted at the corners is admitted at every pixel")
        } else {
            let mapped = t.map_point(x as f64, y as f64);
            let covered_centre = mapped.is_some_and(|(sx, sy)| {
                sx >= 0.0 && sx <= (frame_w - 1) as f64 && sy >= 0.0 && sy <= (frame_h - 1) as f64
            });
            if !covered_centre {
                out.fill(S::default());
                return Ok(false);
            }
            mapped.expect("covered_centre implies mapped is Some")
        };

        let ix = sx.floor() as i64;
        let iy = sy.floor() as i64;
        let tx = (sx - ix as f64) as f32;
        let ty = (sy - iy as f64) as f32;

        let wx = catmull_rom_weights(tx);
        let wy = catmull_rom_weights(ty);

        let taps = |i: i64| [i - 1, i, i + 1, i + 2];
        let (cols, rows) = if self.interior {
            (taps(ix), taps(iy))
        } else {
            let cols = taps(ix).map(|v| clamp_tap(v, frame_w));
            let rows = taps(iy).map(|v| clamp_tap(v, frame_h));
            let needed = Rect {
                x: cols[0] as u32,
                y: rows[0] as u32,
                width: (cols[3] - cols[0] + 1) as u32,
                height: (rows[3] - rows[0] + 1) as u32,
            };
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
            (cols, rows)
        };

        for (c, slot) in out.iter_mut().enumerate() {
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
        Ok(true)
    }
}

/// Convenience over [`warp_from_tile_into`] that allocates its own output.
pub fn warp_from_tile(
    src: &Tile,
    frame: (u32, u32),
    dst: Rect,
    t: &Transform,
) -> Result<WarpedTile, AlignError> {
    let spp = src.samples_per_pixel;
    let pixel_count = dst.width as usize * dst.height as usize;
    let mut samples = vec![0u16; pixel_count * spp as usize];
    let mut covered = vec![false; pixel_count];
    warp_from_tile_into(src, frame, dst, t, &mut samples, &mut covered)?;
    Ok(WarpedTile {
        tile: Tile {
            rect: dst,
            samples_per_pixel: spp,
            samples,
        },
        covered,
    })
}

/// Warps destination tile `dst` of `frame_index` (a `frame`-sized frame)
/// through `t`, reading only the source rectangle
/// [`Transform::source_footprint`] reports.
///
/// On [`crate::align::SourceFootprint::Outside`], returns an all-uncovered,
/// all-zero [`WarpedTile`] **without reading anything**. Otherwise reads
/// exactly the reported rectangle through `reader` and resamples it. One
/// source tile, one destination tile, no whole-frame buffer anywhere.
///
/// No [`TileReader`] implementation lives here: that adapter is the
/// scheduler seam `crate::tile::scheduler` reserves.
pub fn warp_tile(
    reader: &dyn TileReader,
    frame_index: usize,
    frame: (u32, u32),
    samples_per_pixel: u32,
    dst: Rect,
    t: &Transform,
) -> Result<WarpedTile, AlignError> {
    let (samples, covered) =
        warp_tile_samples::<u16>(reader, frame_index, frame, samples_per_pixel, dst, t)?;
    Ok(WarpedTile {
        tile: Tile {
            rect: dst,
            samples_per_pixel,
            samples,
        },
        covered,
    })
}

/// [`warp_tile`] reading and warping in sample type `S`: the warped samples
/// and the per-pixel coverage.
pub fn warp_tile_samples<S: Sample>(
    reader: &dyn TileReader,
    frame_index: usize,
    frame: (u32, u32),
    samples_per_pixel: u32,
    dst: Rect,
    t: &Transform,
) -> Result<(Vec<S>, Vec<bool>), AlignError> {
    let pixel_count = dst.width as usize * dst.height as usize;
    let mut samples = vec![S::default(); pixel_count * samples_per_pixel as usize];
    let covered = warp_tile_samples_into(
        reader,
        frame_index,
        frame,
        samples_per_pixel,
        dst,
        t,
        &mut samples,
    )?
    .unwrap_or_else(|| vec![true; pixel_count]);
    Ok((samples, covered))
}

/// [`warp_tile_samples`] writing the samples into `out`
/// ([`AlignError::BufferSize`] before any read). Returns the coverage mask
/// only when some pixel is uncovered; an `Outside` footprint zero-fills `out`
/// and returns an all-uncovered mask without reading.
#[allow(clippy::too_many_arguments)] // the reader and frame, the target, the transform and the output
pub fn warp_tile_samples_into<S: Sample>(
    reader: &dyn TileReader,
    frame_index: usize,
    frame: (u32, u32),
    samples_per_pixel: u32,
    dst: Rect,
    t: &Transform,
    out: &mut [S],
) -> Result<Option<Vec<bool>>, AlignError> {
    let spp = samples_per_pixel as usize;
    let pixel_count = dst.width as usize * dst.height as usize;
    let expected = pixel_count * spp;
    if out.len() != expected {
        return Err(AlignError::BufferSize {
            expected,
            got: out.len(),
        });
    }
    let SourceFootprint::Covers { read, .. } = t.source_footprint(dst, frame)? else {
        out.fill(S::default());
        return Ok(Some(vec![false; pixel_count]));
    };
    let mut source = vec![S::default(); read.width as usize * read.height as usize * spp];
    read_source(reader, frame_index, read, &mut source)?;
    let window = SourceWindow::new(&source, read, spp, frame, dst, t);
    let mut covered: Option<Vec<bool>> = None;
    for (pixel, px) in out.chunks_exact_mut(spp).enumerate() {
        let x = dst.x + (pixel % dst.width as usize) as u32;
        let y = dst.y + (pixel / dst.width as usize) as u32;
        let hit = window.warp_pixel(frame, t, x, y, px)?;
        if !hit && covered.is_none() {
            covered = Some(vec![true; pixel_count]);
        }
        if let Some(mask) = &mut covered {
            mask[pixel] = hit;
        }
    }
    Ok(covered)
}

/// Sampled rows warped from one source read by [`warp_lattice_samples`].
const LATTICE_BAND_ROWS: u32 = 16;

/// Warps the `step`-spaced lattice of `rect` through `t` into `out`, one
/// sample per lattice point and channel, row-major ([`AlignError::BufferSize`]
/// before any read). Each sample equals the one [`warp_tile_samples`] gives
/// that point. A band of 16 sampled rows reads its
/// [`Transform::source_footprint`] once; an `Outside` band reads nothing.
/// Uncovered points are zero.
#[allow(clippy::too_many_arguments)] // the reader and frame, the lattice, the transform and the output
pub fn warp_lattice_samples<S: Sample>(
    reader: &dyn TileReader,
    frame_index: usize,
    frame: (u32, u32),
    samples_per_pixel: u32,
    rect: Rect,
    step: NonZeroU32,
    t: &Transform,
    out: &mut [S],
) -> Result<(), AlignError> {
    let step = step.get();
    let spp = samples_per_pixel as usize;
    let out_width = rect.width.div_ceil(step) as usize;
    let out_height = rect.height.div_ceil(step);
    let expected = out_width * out_height as usize * spp;
    if out.len() != expected {
        return Err(AlignError::BufferSize {
            expected,
            got: out.len(),
        });
    }
    if out.is_empty() {
        return Ok(());
    }

    let mut source = Vec::new();
    for first in (0..out_height).step_by(LATTICE_BAND_ROWS as usize) {
        let end = (first + LATTICE_BAND_ROWS).min(out_height);
        let band = Rect {
            x: rect.x,
            y: rect.y + first * step,
            width: rect.width,
            height: (end - 1 - first) * step + 1,
        };
        let band_out = &mut out[first as usize * out_width * spp..end as usize * out_width * spp];
        let SourceFootprint::Covers { read, .. } = t.source_footprint(band, frame)? else {
            band_out.fill(S::default());
            continue;
        };
        source.clear();
        source.resize(
            read.width as usize * read.height as usize * spp,
            S::default(),
        );
        read_source(reader, frame_index, read, &mut source)?;
        let window = SourceWindow::new(&source, read, spp, frame, band, t);
        for (row, out_row) in band_out.chunks_exact_mut(out_width * spp).enumerate() {
            let y = rect.y + (first + row as u32) * step;
            for (col, pixel) in out_row.chunks_exact_mut(spp).enumerate() {
                window.warp_pixel(frame, t, rect.x + col as u32 * step, y, pixel)?;
            }
        }
    }
    Ok(())
}

/// Reads `read` of `frame_index` into `source` through `reader` in sample
/// type `S`.
fn read_source<S: Sample>(
    reader: &dyn TileReader,
    frame_index: usize,
    read: Rect,
    source: &mut [S],
) -> Result<(), AlignError> {
    S::read_tile(reader, frame_index, read, source).map_err(|source: AlgorithmError| {
        AlignError::Read {
            frame: frame_index,
            rect: read,
            source: Box::new(source),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tile::Sample;

    #[test]
    fn catmull_rom_weights_sum_to_one() {
        let mut t = 0.0f32;
        while t < 1.0 {
            let w = catmull_rom_weights(t);
            let sum = w[0] + w[1] + w[2] + w[3];
            assert!(
                (sum - 1.0).abs() < 1e-5,
                "t={t}: weights {w:?} sum to {sum}"
            );
            t += 0.01;
        }
    }

    #[test]
    fn catmull_rom_weights_are_one_hot_at_t_zero() {
        assert_eq!(catmull_rom_weights(0.0), [0.0, 1.0, 0.0, 0.0]);
    }

    fn step_edge(width: u32, height: u32, edge: u32, high: f32) -> Vec<f32> {
        (0..height)
            .flat_map(|_| (0..width).map(move |x| if x < edge { 0.0 } else { high }))
            .collect()
    }

    fn whole(width: u32, height: u32) -> Rect {
        Rect {
            x: 0,
            y: 0,
            width,
            height,
        }
    }

    #[test]
    fn f32_warp_passes_overshoot_and_undershoot_through() {
        let (w, h) = (13u32, 9u32);
        let src = step_edge(w, h, 6, 100_000.0);
        let rect = whole(w, h);
        let t = Transform::similarity(1.0, 0.0, 0.5, 0.0);
        let mut out = vec![0.0f32; (w * h) as usize];
        let mut covered = vec![false; (w * h) as usize];
        warp_samples_into(&src, rect, 1, (w, h), rect, &t, &mut out, &mut covered).unwrap();
        // At t = 0.5 the weights are [-1, 9, 9, -1] / 16.
        assert!((out[6] - 106_250.0).abs() < 1.0, "{}", out[6]);
        assert!((out[4] + 6_250.0).abs() < 1.0, "{}", out[4]);
        assert!((out[5] - 50_000.0).abs() < 1.0, "{}", out[5]);
    }

    #[test]
    fn f32_warp_narrowed_is_the_u16_warp_on_in_range_input() {
        let (w, h) = (13u32, 9u32);
        let wide = step_edge(w, h, 6, 40_000.0);
        let narrow = Tile {
            rect: whole(w, h),
            samples_per_pixel: 1,
            samples: wide.iter().map(|v| *v as u16).collect(),
        };
        let t = Transform::similarity(1.0, 0.0, 0.37, -0.21);
        let rect = whole(w, h);
        let mut out = vec![0.0f32; (w * h) as usize];
        let mut covered = vec![false; (w * h) as usize];
        warp_samples_into(&wide, rect, 1, (w, h), rect, &t, &mut out, &mut covered).unwrap();
        let expected = warp_from_tile(&narrow, (w, h), rect, &t).unwrap();
        assert_eq!(expected.covered, covered);
        let narrowed: Vec<u16> = out.iter().map(|v| u16::narrow(*v)).collect();
        assert_eq!(expected.tile.samples, narrowed);
    }

    /// A whole frame of `spp` samples a pixel in memory; a `u16` read casts.
    struct InMemory {
        width: u32,
        spp: usize,
        samples: Vec<f32>,
    }

    impl InMemory {
        fn copy<T>(&self, r: Rect, out: &mut [T], convert: impl Fn(f32) -> T) {
            let row = r.width as usize * self.spp;
            for (j, line) in out.chunks_exact_mut(row).enumerate() {
                let from = ((r.y as usize + j) * self.width as usize + r.x as usize) * self.spp;
                for (o, &v) in line.iter_mut().zip(&self.samples[from..from + row]) {
                    *o = convert(v);
                }
            }
        }
    }

    impl TileReader for InMemory {
        fn read_tile_into(&self, _: usize, r: Rect, out: &mut [u16]) -> Result<(), AlgorithmError> {
            self.copy(r, out, |v| v as u16);
            Ok(())
        }

        fn read_tile_f32_into(
            &self,
            _: usize,
            r: Rect,
            out: &mut [f32],
        ) -> Result<(), AlgorithmError> {
            self.copy(r, out, |v| v);
            Ok(())
        }

        fn sample_format(&self) -> crate::tile::SampleFormat {
            crate::tile::SampleFormat::F32
        }
    }

    /// The warped samples of `dst` and whether each pixel is covered.
    fn warped<S: Sample>(
        reader: &InMemory,
        frame: (u32, u32),
        dst: Rect,
        t: &Transform,
    ) -> (Vec<S>, Vec<bool>) {
        let pixels = dst.width as usize * dst.height as usize;
        let mut out = vec![S::default(); pixels * reader.spp];
        let covered = warp_tile_samples_into(reader, 0, frame, reader.spp as u32, dst, t, &mut out)
            .unwrap()
            .unwrap_or_else(|| vec![true; pixels]);
        (out, covered)
    }

    /// Whether `dst` takes the interior path through `t`.
    fn interior(frame: (u32, u32), dst: Rect, t: &Transform) -> bool {
        match t.source_footprint(dst, frame).unwrap() {
            SourceFootprint::Covers { read, .. } => {
                SourceWindow::<u16>::new(&[], read, 1, frame, dst, t).interior
            }
            SourceFootprint::Outside => false,
        }
    }

    /// Tier: synthetic; layer: core unit.
    #[test]
    fn near_unit_w_takes_the_interior_path() {
        let frame = (101u32, 73u32);
        let inside = Rect {
            x: 30,
            y: 20,
            width: 25,
            height: 18,
        };
        let clamped = |dst: Rect, t: &Transform| match t.source_footprint(dst, frame).unwrap() {
            SourceFootprint::Covers { clamped, .. } => clamped,
            SourceFootprint::Outside => panic!("{dst:?} is outside the frame"),
        };
        let one = 1.0f64.to_bits();
        for m22 in [f64::from_bits(one - 7), f64::from_bits(one + 5)] {
            let mut m = Transform::similarity(1.01, 0.02, 1.3, -0.7).m;
            m[2][2] = m22;
            let t = Transform::projective(m);
            assert!(!clamped(inside, &t), "m22 {m22:?}");
            assert!(interior(frame, inside, &t), "m22 {m22:?}: inside dst");
            let edge = whole(frame.0, frame.1);
            assert!(clamped(edge, &t), "m22 {m22:?}");
            assert!(!interior(frame, edge, &t), "m22 {m22:?}: clamped dst");
        }
        let projective = Transform::projective([
            [1.01, 0.02, 1.5],
            [-0.015, 0.99, -2.0],
            [0.0004, 0.0003, 1.0],
        ]);
        assert!(!clamped(inside, &projective));
        assert!(!interior(frame, inside, &projective), "projective");
    }

    fn sub_rects_match_their_enclosing_read<S: Sample + PartialEq + std::fmt::Debug>(
        reader: &InMemory,
        frame: (u32, u32),
    ) -> [usize; 2] {
        let transforms = [
            Transform::translation(3.37, -2.61),
            Transform::similarity(1.05, 0.12, -4.0, 6.0),
            Transform::projective([
                [1.01, 0.02, 1.5],
                [-0.015, 0.99, -2.0],
                [0.0004, 0.0003, 1.0],
            ]),
            Transform::translation(-9.5, -11.25),
            Transform::translation(25.5, 30.25),
            Transform::translation(0.0, 500.0),
        ];
        let (w, h) = frame;
        let outers = [
            Rect {
                x: 0,
                y: 0,
                width: w,
                height: h,
            },
            Rect {
                x: w / 2,
                y: h / 3,
                width: w,
                height: h,
            },
        ];
        // Interior sub-rects of a read that is not interior, and fully
        // uncovered sub-rects.
        let mut seen = [0usize; 2];
        for t in &transforms {
            for outer in outers {
                let (samples, covered) = warped::<S>(reader, frame, outer, t);
                let spp = reader.spp;
                for (dx, dy, sw, sh) in [
                    (12, 10, 9, 7),
                    (0, 0, 5, 4),
                    (outer.width - 6, outer.height - 5, 6, 5),
                    (3, outer.height / 2, outer.width - 3, 2),
                    (outer.width / 2, 1, 1, outer.height - 1),
                ] {
                    let inner = Rect {
                        x: outer.x + dx,
                        y: outer.y + dy,
                        width: sw,
                        height: sh,
                    };
                    let (got, got_covered) = warped::<S>(reader, frame, inner, t);
                    for row in 0..sh as usize {
                        let at = (dy as usize + row) * outer.width as usize + dx as usize;
                        let want = &samples[at * spp..(at + sw as usize) * spp];
                        let have = &got[row * sw as usize * spp..(row + 1) * sw as usize * spp];
                        let label = format!("{t:?}, {outer:?}, {inner:?}, row {row}");
                        assert_eq!(have, want, "{label}: samples");
                        assert_eq!(
                            got_covered[row * sw as usize..(row + 1) * sw as usize],
                            covered[at..at + sw as usize],
                            "{label}: coverage"
                        );
                    }
                    if interior(frame, inner, t) && !interior(frame, outer, t) {
                        seen[0] += 1;
                    }
                    if !got_covered.contains(&true) {
                        seen[1] += 1;
                    }
                }
            }
        }
        seen
    }

    #[test]
    fn a_warped_sub_rect_is_the_same_pixels_of_an_enclosing_read() {
        let frame = (60u32, 48u32);
        let spp = 3;
        let reader = InMemory {
            width: frame.0,
            spp,
            samples: (0..frame.0 * frame.1 * spp as u32)
                .map(|i| (i.wrapping_mul(2_654_435_761) >> 16) as f32)
                .collect(),
        };
        let seen = sub_rects_match_their_enclosing_read::<u16>(&reader, frame);
        assert!(
            seen.iter().all(|&n| n > 0),
            "interior sub-rects of edge reads and uncovered rects ran: {seen:?}"
        );
        sub_rects_match_their_enclosing_read::<f32>(&reader, frame);
    }
}
