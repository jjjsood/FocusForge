// SPDX-License-Identifier: GPL-3.0-only

//! The alignment pyramid: a per-frame single-channel luminance Gaussian
//! pyramid of levels `1..=depth`, built from full-width row bands so the
//! full-resolution plane is never resident.
//!
//! Level sizing (`ceil(dim / 2^k)`) and clamp-to-edge are inherited from
//! [`crate::fuse::pyramid`] and are not restated here -- see that module's
//! docs for the kernel, pass order and border rule. The single channel is
//! **luminance**, the arithmetic mean of a pixel's samples
//! ([`crate::fuse::metrics::luma`]), never a perceptual (Rec.709) weighting.
//!
//! # Residency
//!
//! A frame's pyramid holds levels 1..N only: 59.7 MB at 8192 x 5464 `f32`
//! (a third of the 179 MB level-0 plane). Level 1 is built row by row from
//! bands of input rows, each read once, and level 0 is only ever read as a
//! bounded window around the solve region.
//!
//! An anchored run holds one *shared* term for the whole run
//! ([`crate::align::driver::bytes_shared_reference`]): the reference pyramid
//! plus the reference templates the solver retains per level. Each concurrent
//! registration adds its own frame pyramid, a streaming band or the solve
//! scratch ([`crate::align::driver::bytes_per_registration`]). At the
//! reference scale that is about 254 MB shared and 233 MB per registration.

use crate::align::error::AlignError;
use crate::fuse::PyramidError;
pub use crate::fuse::pyramid::max_levels;
use crate::fuse::pyramid::{Plane, gaussian_levels, reduce_sum};
#[cfg(feature = "test-algorithms")]
use crate::tile::Tile;
use crate::tile::{Rect, Sample, SampleFormat};
use crate::timing::{TimingCounter, record_timing};

/// Assembles a single-channel luminance [`Plane`] out of tiles pushed in
/// any order: one `f32` per pixel, the arithmetic mean of that pixel's
/// samples ([`crate::fuse::metrics::luma`], computed in `f64` then cast
/// once).
pub struct LumaAssembler {
    width: u32,
    height: u32,
    data: Vec<f32>,
}

impl LumaAssembler {
    pub fn new(width: u32, height: u32) -> Self {
        LumaAssembler {
            width,
            height,
            data: vec![0.0f32; width as usize * height as usize],
        }
    }

    /// Writes `tile`'s luminance into this assembler at `tile.rect`'s
    /// absolute position. [`AlignError::TileOutsideFrame`] when `tile.rect`
    /// is not fully inside `(width, height)` -- never clamped.
    #[cfg(feature = "test-algorithms")]
    pub fn push_tile(&mut self, tile: &Tile) -> Result<(), AlignError> {
        self.push_samples(tile.rect, tile.samples_per_pixel, &tile.samples)
    }

    /// `Self::push_tile` for the interleaved `samples` of `rect`, in any
    /// [`Sample`] type.
    pub fn push_samples<S: Sample>(
        &mut self,
        rect: Rect,
        samples_per_pixel: u32,
        samples: &[S],
    ) -> Result<(), AlignError> {
        let in_bounds = rect.width > 0
            && rect.height > 0
            && rect
                .x
                .checked_add(rect.width)
                .is_some_and(|xw| xw <= self.width)
            && rect
                .y
                .checked_add(rect.height)
                .is_some_and(|yh| yh <= self.height);
        if !in_bounds {
            return Err(AlignError::TileOutsideFrame {
                tile: rect,
                frame: (self.width, self.height),
            });
        }

        let spp = samples_per_pixel as usize;
        let row_len = rect.width as usize * spp;
        for (y, row) in (rect.y as usize..).zip(samples.chunks_exact(row_len)) {
            let start = y * self.width as usize + rect.x as usize;
            luma_row(row, spp, &mut self.data[start..start + rect.width as usize]);
        }
        Ok(())
    }

    /// Finalizes assembly into a single-channel [`Plane`]
    /// ([`Plane::from_f32_vec`], `samples_per_pixel = 1`): the plane owns the
    /// assembler's buffer, no second copy is made.
    pub fn finish(self) -> Result<Plane, PyramidError> {
        Plane::from_f32_vec(self.data, self.width, self.height, 1)
    }
}

/// Why [`AlignPyramid::stream`] failed: the caller's reader, or the pyramid
/// geometry itself.
#[derive(Debug)]
pub enum StreamError<E> {
    Read(E),
    Pyramid(PyramidError),
}

/// A per-frame Gaussian luminance pyramid for alignment: levels `1..=depth`
/// only. Level 0 is never resident.
pub struct AlignPyramid {
    /// `levels[k - 1]` is level `k`.
    levels: Vec<Plane>,
    width: u32,
    height: u32,
}

/// Luminance of each `spp`-sample pixel of `row` into `out`, bit-equal to
/// `fuse::metrics::luma(pixel, spp) as f32`. For `u16` samples the sum is an
/// exact integer in `f32` and one correctly rounded `f32` division matches
/// the `f64` quotient rounded once; `f32` samples keep the `f64` arithmetic.
fn luma_row<S: Sample>(row: &[S], spp: usize, out: &mut [f32]) {
    // A literal `spp` lets each pixel loop unroll and vectorise.
    match spp {
        1 => luma_pixels(row, 1, out),
        2 => luma_pixels(row, 2, out),
        3 => luma_pixels(row, 3, out),
        4 => luma_pixels(row, 4, out),
        _ => luma_pixels(row, spp, out),
    }
}

#[inline(always)]
fn luma_pixels<S: Sample>(row: &[S], spp: usize, out: &mut [f32]) {
    match S::FORMAT {
        SampleFormat::U16 => {
            let divisor = spp as f32;
            for (o, pixel) in out.iter_mut().zip(row.chunks_exact(spp)) {
                let mut sum = 0.0f32;
                for &s in pixel {
                    sum += s.widen();
                }
                *o = sum / divisor;
            }
        }
        SampleFormat::F32 => {
            let divisor = spp as f64;
            for (o, pixel) in out.iter_mut().zip(row.chunks_exact(spp)) {
                // The start of `Iterator::sum`: an all `-0.0` pixel stays `-0.0`.
                let mut sum = -0.0f64;
                for &s in pixel {
                    sum += f64::from(s.widen());
                }
                *o = (sum / divisor) as f32;
            }
        }
    }
}

/// Horizontal 5-tap reduce of one luma row into `ceil(w / 2)` samples:
/// clamp-to-edge taps summed by [`reduce_sum`], as
/// [`crate::fuse::pyramid::reduce`]'s first pass. Only the outputs whose taps
/// leave the row clamp; the interior reads five shifted slices.
fn reduce_row(src: &[f32], dst: &mut [f32]) {
    let last = src.len() - 1;
    let clamped = |x: usize| {
        reduce_sum(std::array::from_fn(|k| {
            src[(2 * x + k).saturating_sub(2).min(last)]
        }))
    };
    // Output `x` reads `2x - 2 ..= 2x + 2`: inside the row for `1 <= x < hi`.
    let hi = if src.len() >= 3 {
        (src.len() - 3) / 2 + 1
    } else {
        0
    }
    .max(1);
    dst[0] = clamped(0);
    let (interior, edge) = dst[1..].split_at_mut(hi - 1);
    for (d, w) in interior.iter_mut().zip(src.windows(5).step_by(2)) {
        *d = reduce_sum([w[0], w[1], w[2], w[3], w[4]]);
    }
    for (x, d) in (hi..).zip(edge) {
        *d = clamped(x);
    }
}

impl AlignPyramid {
    /// Output rows of level 1 per streamed band.
    pub const BAND_ROWS: u32 = 64;

    /// Builds levels `1..=depth` of a `width x height`, `spp`-sample frame
    /// from `read`, which fills a full-width rect of `S` samples. Each input
    /// row is read once, in order, in rects of at most `2 * band_rows + 5`
    /// rows. Level 1 comes from a ring of horizontally reduced rows that the
    /// vertical reduce drains `band_rows` output rows at a time; levels 2..
    /// follow with [`gaussian_levels`]. Each level is bit-identical to a
    /// whole-frame `reduce` chain's. `depth == 0` reads nothing.
    pub fn stream<S: Sample, E>(
        extent: (u32, u32, u32),
        depth: u32,
        band_rows: u32,
        read: impl FnMut(Rect, &mut [S]) -> Result<(), E>,
    ) -> Result<Self, StreamError<E>> {
        Self::stream_with_window(extent, depth, band_rows, None, read).map(|(pyramid, _)| pyramid)
    }

    /// [`Self::stream`], also returning the luma of `window`, a rect inside
    /// the frame, taken from the rows the stream reads anyway: the plane
    /// [`LumaAssembler`] gives for that rect, with no second read. `None` when
    /// no window is asked for, and for `depth == 0`, which reads nothing.
    pub fn stream_with_window<S: Sample, E>(
        (width, height, spp): (u32, u32, u32),
        depth: u32,
        band_rows: u32,
        window: Option<Rect>,
        mut read: impl FnMut(Rect, &mut [S]) -> Result<(), E>,
    ) -> Result<(Self, Option<Plane>), StreamError<E>> {
        if let Some(w) = window {
            assert!(
                w.width > 0
                    && w.height > 0
                    && w.x.checked_add(w.width).is_some_and(|x| x <= width)
                    && w.y.checked_add(w.height).is_some_and(|y| y <= height),
                "the luma window {w:?} lies inside the {width}x{height} frame"
            );
        }
        if width == 0 || height == 0 {
            return Err(StreamError::Pyramid(PyramidError::EmptyExtent {
                width,
                height,
            }));
        }
        let max = max_levels(width, height);
        if depth > max {
            return Err(StreamError::Pyramid(PyramidError::LevelsTooDeep {
                requested: depth,
                max,
                width,
                height,
            }));
        }
        if depth == 0 {
            let empty = AlignPyramid {
                levels: Vec::new(),
                width,
                height,
            };
            return Ok((empty, None));
        }

        let (w1, h1) = (width.div_ceil(2), height.div_ceil(2));
        // A band taller than the level changes neither the result nor the reads.
        let band_rows = band_rows.clamp(1, h1);
        let mut level1 = vec![0.0f32; w1 as usize * h1 as usize];

        let (wu, w1u, spp_u) = (width as usize, w1 as usize, spp as usize);
        // The first band reads `2 * band_rows + 3` rows, later ones
        // `2 * band_rows`; the ring holds the reduced rows `[lo, hi)` a band's
        // taps span.
        let mut raw = vec![S::default(); (2 * band_rows + 3).min(height) as usize * wu * spp_u];
        let mut ring = vec![0.0f32; (2 * band_rows + 5).min(height) as usize * w1u];
        let mut luma_buf = vec![0.0f32; wu];
        let mut window_luma = window.map(|w| vec![0.0f32; w.width as usize * w.height as usize]);
        record_timing(
            TimingCounter::AllocationBytes,
            (raw.capacity() * std::mem::size_of::<S>()
                + (ring.capacity()
                    + luma_buf.capacity()
                    + window_luma.as_ref().map_or(0, Vec::capacity))
                    * std::mem::size_of::<f32>()) as u64,
        );
        record_timing(TimingCounter::AllocationOperations, 1);

        let (mut lo, mut hi) = (0u32, 0u32);
        let mut r0 = 0u32;
        while r0 < h1 {
            let r1 = (r0 + band_rows).min(h1);
            let need_lo = (2 * r0).saturating_sub(2);
            let need_hi = (2 * r1 + 3).min(height);

            // Reduced rows of the previous band that this band still needs.
            let kept = hi.saturating_sub(need_lo);
            if kept > 0 {
                ring.copy_within((need_lo - lo) as usize * w1u..(hi - lo) as usize * w1u, 0);
            }
            let start = need_lo.max(hi);
            let new_rows = need_hi - start;
            if new_rows > 0 {
                let rows = &mut raw[..new_rows as usize * wu * spp_u];
                read(Rect::new(0, start, width, new_rows), rows).map_err(StreamError::Read)?;
                for (i, raw_row) in rows.chunks_exact(wu * spp_u).enumerate() {
                    luma_row(raw_row, spp_u, &mut luma_buf);
                    if let (Some(w), Some(out)) = (window, window_luma.as_mut()) {
                        let y = start + i as u32;
                        if (w.y..w.y + w.height).contains(&y) {
                            let from = w.x as usize;
                            out[(y - w.y) as usize * w.width as usize..][..w.width as usize]
                                .copy_from_slice(&luma_buf[from..from + w.width as usize]);
                        }
                    }
                    reduce_row(&luma_buf, &mut ring[(kept as usize + i) * w1u..][..w1u]);
                }
            }
            (lo, hi) = (need_lo, need_hi);

            for r in r0..r1 {
                let tap = |k: u32| {
                    let y = (2 * r + k).saturating_sub(2).min(height - 1);
                    &ring[(y - lo) as usize * w1u..][..w1u]
                };
                let (t0, t1, t2, t3, t4) = (tap(0), tap(1), tap(2), tap(3), tap(4));
                for (x, out) in level1[r as usize * w1u..][..w1u].iter_mut().enumerate() {
                    *out = reduce_sum([t0[x], t1[x], t2[x], t3[x], t4[x]]);
                }
            }
            r0 = r1;
        }

        let level1 = Plane::from_f32_vec(level1, w1, h1, 1).map_err(StreamError::Pyramid)?;
        let levels = gaussian_levels(level1, depth - 1).map_err(StreamError::Pyramid)?;
        let pyramid = AlignPyramid {
            levels,
            width,
            height,
        };
        let window_plane = match (window, window_luma) {
            (Some(w), Some(data)) => Some(
                Plane::from_f32_vec(data, w.width, w.height, 1).map_err(StreamError::Pyramid)?,
            ),
            _ => None,
        };
        Ok((pyramid, window_plane))
    }

    /// Level `k`, `1 <= k <= depth`.
    pub fn level(&self, k: usize) -> &Plane {
        &self.levels[k - 1]
    }

    /// The deepest level this pyramid holds; `0` when it holds none.
    pub fn depth(&self) -> u32 {
        self.levels.len() as u32
    }

    /// The base image's `(width, height)` -- level 0's, which is not held.
    pub fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fuse::metrics::luma;
    use crate::fuse::pyramid::KERNEL;
    use crate::tile::Rect;

    fn constant_tile(rect: Rect, spp: u32, value: u16) -> Tile {
        Tile {
            rect,
            samples_per_pixel: spp,
            samples: vec![value; rect.width as usize * rect.height as usize * spp as usize],
        }
    }

    /// Seeded `u16` noise, `width * height * spp` samples.
    fn noise(width: u32, height: u32, spp: u32, seed: u64) -> Vec<u16> {
        let mut state = seed;
        (0..width as usize * height as usize * spp as usize)
            .map(|_| {
                state = state
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                (state >> 48) as u16
            })
            .collect()
    }

    fn read_from(
        samples: &[u16],
        (width, spp): (u32, u32),
    ) -> impl FnMut(Rect, &mut [u16]) -> Result<(), ()> + '_ {
        move |rect, out| {
            assert_eq!((rect.x, rect.width), (0, width), "bands are full width");
            let row = width as usize * spp as usize;
            let start = rect.y as usize * row;
            out.copy_from_slice(&samples[start..start + rect.height as usize * row]);
            Ok(())
        }
    }

    /// Five-tap horizontal reduce that clamps every tap: the definition the
    /// split `reduce_row` must equal.
    fn reduce_row_clamped(src: &[f32], dst: &mut [f32]) {
        let last = src.len() - 1;
        for (x, d) in dst.iter_mut().enumerate() {
            let at = |k: usize| src[(2 * x + k).saturating_sub(2).min(last)];
            let mut acc = 0.0f32;
            acc += KERNEL[0] * at(0);
            acc += KERNEL[1] * at(1);
            acc += KERNEL[2] * at(2);
            acc += KERNEL[3] * at(3);
            acc += KERNEL[4] * at(4);
            *d = acc;
        }
    }

    /// `n` seeded `f32` values that carry rounding: fractions, values above
    /// 65535, mixed magnitudes, subnormals and `-0.0`.
    fn awkward_f32(n: usize, seed: u64) -> Vec<f32> {
        let mut state = seed;
        (0..n)
            .map(|i| {
                state = state
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                let r = (state >> 40) as u32;
                match i % 7 {
                    0 => r as f32 / 7.0,
                    1 => 65535.0 + r as f32 / 3.0,
                    2 => -0.0,
                    3 => f32::from_bits(r & 0x007f_ffff),
                    4 => r as f32 * 1.0e3,
                    5 => r as f32 * 1.0e-6,
                    _ => -(r as f32) / 11.0,
                }
            })
            .collect()
    }

    /// The pixel-by-pixel plane of [`luma`], independent of `LumaAssembler`
    /// and of the row path under test.
    fn oracle_plane<S: Sample>(samples: &[S], (width, height, spp): (u32, u32, u32)) -> Plane {
        let data = samples
            .chunks_exact(spp as usize)
            .map(|pixel| luma(pixel, spp) as f32)
            .collect();
        Plane::from_f32_vec(data, width, height, 1).unwrap()
    }

    #[test]
    fn split_reduce_row_equals_the_clamped_reduce() {
        let widths = (1usize..=64).chain([8192]);
        for width in widths {
            let integral: Vec<f32> = noise(width as u32, 1, 1, width as u64)
                .iter()
                .map(|s| f32::from(*s))
                .collect();
            for (kind, src) in [
                ("integral", integral),
                ("awkward", awkward_f32(width, width as u64)),
                ("all -0.0", vec![-0.0; width]),
            ] {
                let mut expected = vec![0.0f32; width.div_ceil(2)];
                let mut actual = vec![f32::NAN; width.div_ceil(2)];
                reduce_row_clamped(&src, &mut expected);
                reduce_row(&src, &mut actual);
                for (x, (a, e)) in actual.iter().zip(&expected).enumerate() {
                    assert_eq!(a.to_bits(), e.to_bits(), "{kind} width {width} output {x}");
                }
            }
        }
    }

    #[test]
    fn luma_path_equals_the_pinned_luma() {
        for spp in 1u32..=4 {
            // Every attainable sum of `spp` `u16` samples, as one pixel each.
            let sums = spp * u32::from(u16::MAX);
            let mut row = Vec::new();
            for sum in 0..=sums {
                let mut left = sum;
                for _ in 0..spp {
                    let part = left.min(u32::from(u16::MAX));
                    row.push(part as u16);
                    left -= part;
                }
            }
            let mut out = vec![f32::NAN; row.len() / spp as usize];
            luma_row(&row, spp as usize, &mut out);
            for (i, (pixel, got)) in row.chunks_exact(spp as usize).zip(&out).enumerate() {
                assert_eq!(
                    got.to_bits(),
                    (luma(pixel, spp) as f32).to_bits(),
                    "u16 spp {spp} sum {i}"
                );
            }

            let mut pixels = awkward_f32(4096 * spp as usize, u64::from(spp));
            pixels.extend(std::iter::repeat_n(-0.0f32, 8 * spp as usize));
            pixels.extend(std::iter::repeat_n(f32::from_bits(1), 8 * spp as usize));
            let mut out = vec![f32::NAN; pixels.len() / spp as usize];
            luma_row(&pixels, spp as usize, &mut out);
            for (i, (pixel, got)) in pixels.chunks_exact(spp as usize).zip(&out).enumerate() {
                assert_eq!(
                    got.to_bits(),
                    (luma(pixel, spp) as f32).to_bits(),
                    "f32 spp {spp} pixel {i}"
                );
            }
        }
    }

    #[test]
    fn streamed_levels_equal_the_whole_frame_reduce_chain() {
        let mut sizes: Vec<(u32, u32)> =
            (1..=9).flat_map(|w| (1..=9).map(move |h| (w, h))).collect();
        sizes.extend([
            (64, 9),
            (31, 70),
            (63, 65),
            (64, 64),
            (65, 63),
            (64, 130),
            (129, 128),
            (64, 1030),
            (131, 777),
        ]);
        for (width, height) in sizes {
            let depth = max_levels(width, height).min(4);
            if depth == 0 {
                let refused = AlignPyramid::stream::<u16, ()>((width, height, 1), 1, 4, |_, _| {
                    panic!("a refused depth must not read")
                });
                assert!(
                    matches!(
                        refused,
                        Err(StreamError::Pyramid(PyramidError::LevelsTooDeep { .. }))
                    ),
                    "{width}x{height} streams no level"
                );
                continue;
            }
            for spp in [1u32, 3, 4] {
                let seed = u64::from(width) * 31 + u64::from(spp);
                let count = width as usize * height as usize * spp as usize;
                let samples = noise(width, height, spp, seed);
                let wide: Vec<f32> = samples.iter().map(|s| f32::from(*s)).collect();
                let awkward = awkward_f32(count, seed);
                let row = width as usize * spp as usize;

                let expected_u16 =
                    gaussian_levels(oracle_plane(&samples, (width, height, spp)), depth).unwrap();
                let expected_wide =
                    gaussian_levels(oracle_plane(&wide, (width, height, spp)), depth).unwrap();
                let expected_awkward =
                    gaussian_levels(oracle_plane(&awkward, (width, height, spp)), depth).unwrap();

                for band_rows in [1u32, 2, 3, 5, 32, 64, 256] {
                    let narrow = AlignPyramid::stream(
                        (width, height, spp),
                        depth,
                        band_rows,
                        read_from(&samples, (width, spp)),
                    )
                    .unwrap_or_else(|_| panic!("{width}x{height} spp {spp} band {band_rows}"));
                    let from_f32 = |source: &[f32]| {
                        AlignPyramid::stream::<_, ()>(
                            (width, height, spp),
                            depth,
                            band_rows,
                            |rect, out: &mut [f32]| {
                                out.copy_from_slice(&source[rect.y as usize * row..][..out.len()]);
                                Ok(())
                            },
                        )
                        .unwrap_or_else(|_| {
                            panic!("f32 {width}x{height} spp {spp} band {band_rows}")
                        })
                    };
                    let widened = from_f32(&wide);
                    let unrounded = from_f32(&awkward);
                    for (pyramid, expected) in [
                        (&narrow, &expected_u16),
                        (&widened, &expected_wide),
                        (&unrounded, &expected_awkward),
                    ] {
                        assert_eq!(pyramid.depth(), depth);
                        assert_eq!(pyramid.dimensions(), (width, height));
                        for (k, level) in expected.iter().enumerate().skip(1) {
                            let got: Vec<u32> = pyramid
                                .level(k)
                                .data()
                                .iter()
                                .map(|v| v.to_bits())
                                .collect();
                            let want: Vec<u32> = level.data().iter().map(|v| v.to_bits()).collect();
                            assert_eq!(
                                got, want,
                                "{width}x{height} spp {spp} band {band_rows} level {k}"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn stream_reads_every_input_row_exactly_once_in_order() {
        for width in [8u32, 9] {
            for height in [8u32, 9, 70, 200] {
                for band_rows in [1u32, 2, 5, 32, 64] {
                    let mut reads: Vec<Rect> = Vec::new();
                    AlignPyramid::stream::<u16, ()>(
                        (width, height, 1),
                        1,
                        band_rows,
                        |rect, out| {
                            reads.push(rect);
                            out.fill(7);
                            Ok(())
                        },
                    )
                    .unwrap_or_else(|e| panic!("{width}x{height} band {band_rows}: {e:?}"));

                    let mut next = 0u32;
                    for rect in &reads {
                        assert_eq!(
                            (rect.x, rect.width, rect.y),
                            (0, width, next),
                            "{width}x{height} band {band_rows}: reads abut in order"
                        );
                        assert!(
                            rect.height >= 1 && rect.height <= 2 * band_rows + 5,
                            "{width}x{height} band {band_rows}: read of {} rows",
                            rect.height
                        );
                        next += rect.height;
                    }
                    assert_eq!(next, height, "{width}x{height} band {band_rows}: rows read");
                }
            }
        }
    }

    #[test]
    fn frames_narrower_than_eight_are_refused_before_any_read() {
        for width in 1u32..=7 {
            let refused = AlignPyramid::stream::<u16, ()>((width, 200, 1), 1, 4, |_, _| {
                panic!("a refused frame must not read")
            });
            assert!(
                matches!(
                    refused,
                    Err(StreamError::Pyramid(PyramidError::LevelsTooDeep { .. }))
                ),
                "width {width}"
            );
        }
    }

    #[test]
    fn a_failing_later_band_surfaces_as_a_read_error() {
        let mut calls = 0u32;
        let result = AlignPyramid::stream((13, 40, 1), 1, 2, |_: Rect, out: &mut [u16]| {
            calls += 1;
            out.fill(1);
            if calls == 2 { Err("disk") } else { Ok(()) }
        });
        assert!(matches!(result, Err(StreamError::Read("disk"))));
        assert_eq!(calls, 2, "no read follows the failed one");
    }

    /// The `window` rect of the interleaved `frame`, through `LumaAssembler`.
    fn assembled_window<S: Sample>(frame: &[S], (width, spp): (u32, u32), window: Rect) -> Plane {
        let (w, s) = (width as usize, spp as usize);
        let samples: Vec<S> = (window.y..window.y + window.height)
            .flat_map(|y| {
                let start = (y as usize * w + window.x as usize) * s;
                frame[start..start + window.width as usize * s]
                    .iter()
                    .copied()
            })
            .collect();
        let mut assembler = LumaAssembler::new(window.width, window.height);
        let local = Rect::new(0, 0, window.width, window.height);
        assembler.push_samples(local, spp, &samples).unwrap();
        assembler.finish().unwrap()
    }

    fn bits(data: &[f32]) -> Vec<u32> {
        data.iter().map(|v| v.to_bits()).collect()
    }

    #[test]
    fn streamed_window_equals_the_assembled_luma_window() {
        let (width, height) = (37u32, 29u32);
        let band_rows = 3;
        let depth = max_levels(width, height).min(3);
        let windows = [
            Rect::new(3, 0, 20, 6),
            Rect::new(10, 20, 27, 9),
            Rect::new(5, 8, 30, 10),
            Rect::new(0, 0, width, height),
            Rect::new(36, 28, 1, 1),
        ];
        for spp in [1u32, 3, 4] {
            let count = width as usize * height as usize * spp as usize;
            let narrow = noise(width, height, spp, u64::from(spp));
            let wide = awkward_f32(count, u64::from(spp));
            for window in windows {
                let tag = format!("spp {spp} window {window:?}");
                let mut reads = Vec::new();
                let (windowed, plane) = AlignPyramid::stream_with_window(
                    (width, height, spp),
                    depth,
                    band_rows,
                    Some(window),
                    |rect, out: &mut [u16]| -> Result<(), ()> {
                        reads.push(rect);
                        read_from(&narrow, (width, spp))(rect, out)
                    },
                )
                .unwrap_or_else(|_| panic!("u16 {tag}"));
                let plain = AlignPyramid::stream(
                    (width, height, spp),
                    depth,
                    band_rows,
                    read_from(&narrow, (width, spp)),
                )
                .unwrap();
                for k in 1..=depth as usize {
                    assert_eq!(
                        bits(windowed.level(k).data()),
                        bits(plain.level(k).data()),
                        "u16 {tag} level {k}"
                    );
                }
                let want = assembled_window(&narrow, (width, spp), window);
                let plane = plane.expect("a window was asked for");
                assert_eq!(
                    (plane.width(), plane.height()),
                    (window.width, window.height)
                );
                assert_eq!(bits(plane.data()), bits(want.data()), "u16 {tag}");
                let rows: u32 = reads.iter().map(|r| r.height).sum();
                assert_eq!(rows, height, "u16 {tag}: every row read once");

                let row = width as usize * spp as usize;
                let (windowed, plane) = AlignPyramid::stream_with_window::<f32, ()>(
                    (width, height, spp),
                    depth,
                    band_rows,
                    Some(window),
                    |rect, out| {
                        out.copy_from_slice(&wide[rect.y as usize * row..][..out.len()]);
                        Ok(())
                    },
                )
                .unwrap_or_else(|_| panic!("f32 {tag}"));
                let plain = AlignPyramid::stream::<f32, ()>(
                    (width, height, spp),
                    depth,
                    band_rows,
                    |rect, out| {
                        out.copy_from_slice(&wide[rect.y as usize * row..][..out.len()]);
                        Ok(())
                    },
                )
                .unwrap();
                for k in 1..=depth as usize {
                    assert_eq!(
                        bits(windowed.level(k).data()),
                        bits(plain.level(k).data()),
                        "f32 {tag} level {k}"
                    );
                }
                let want = assembled_window(&wide, (width, spp), window);
                assert_eq!(
                    bits(plane.expect("a window was asked for").data()),
                    bits(want.data()),
                    "f32 {tag}"
                );
            }
        }
    }

    #[test]
    fn no_window_is_asked_for_none_is_returned() {
        let samples = noise(16, 16, 1, 3);
        let (_, plane) =
            AlignPyramid::stream_with_window((16, 16, 1), 1, 4, None, read_from(&samples, (16, 1)))
                .unwrap();
        assert!(plane.is_none());
    }

    #[test]
    fn a_failing_band_inside_the_window_returns_the_read_error() {
        let result = AlignPyramid::stream_with_window(
            (13, 40, 1),
            1,
            2,
            Some(Rect::new(2, 10, 8, 12)),
            |rect: Rect, out: &mut [u16]| {
                out.fill(1);
                if rect.y + rect.height > 12 {
                    Err("disk")
                } else {
                    Ok(())
                }
            },
        );
        assert!(matches!(result, Err(StreamError::Read("disk"))));
    }

    #[test]
    fn depth_zero_reads_nothing_and_too_deep_is_refused() {
        let never = |_: Rect, _: &mut [u16]| -> Result<(), ()> { panic!("depth 0 must not read") };
        let pyramid = AlignPyramid::stream((13, 13, 1), 0, 4, never).unwrap();
        assert_eq!((pyramid.depth(), pyramid.dimensions()), (0, (13, 13)));

        let too_deep = AlignPyramid::stream((13, 13, 1), 2, 4, never);
        assert!(matches!(
            too_deep,
            Err(StreamError::Pyramid(PyramidError::LevelsTooDeep { .. }))
        ));
    }

    #[test]
    fn a_failing_read_surfaces_as_a_read_error() {
        let failing = |_: Rect, _: &mut [u16]| Err("disk");
        let result = AlignPyramid::stream((13, 13, 1), 1, 4, failing);
        assert!(matches!(result, Err(StreamError::Read("disk"))));
    }

    #[test]
    fn constant_image_survives_downsampling() {
        // Both `reduce` passes' taps sum to exactly 1 in `f32`, so this is
        // an equality assertion, not a tolerance.
        let samples = vec![1234u16; 32 * 32];
        assert_eq!(max_levels(32, 32), 3);
        let pyramid =
            AlignPyramid::stream((32, 32, 1), 3, 4, read_from(&samples, (32, 1))).unwrap();
        for k in 1..=3 {
            for &v in pyramid.level(k).data() {
                assert_eq!(v, 1234.0f32, "level {k} did not survive as a constant");
            }
        }
    }

    #[test]
    fn finish_moves_the_assembler_buffer_into_the_plane() {
        for (width, height) in [(13u32, 13u32), (7, 5)] {
            let assembler = LumaAssembler::new(width, height);
            let buffer = assembler.data.as_ptr();
            let plane = assembler.finish().unwrap();
            assert_eq!(plane.data().as_ptr(), buffer, "{width}x{height} was copied");
        }
    }

    #[test]
    fn luma_matches_fuse_metrics() {
        let (width, height) = (13u32, 7u32);
        let rect = Rect::new(0, 0, width, height);
        for spp in 1u32..=4 {
            let count = width as usize * height as usize * spp as usize;
            let shapes = [
                (
                    "u16",
                    noise(width, height, spp, 5)
                        .iter()
                        .map(|s| f32::from(*s))
                        .collect(),
                ),
                ("f32", awkward_f32(count, 9)),
            ];
            for (kind, values) in shapes {
                let mut assembler = LumaAssembler::new(width, height);
                if kind == "u16" {
                    let samples: Vec<u16> = values.iter().map(|v| *v as u16).collect();
                    assembler.push_samples(rect, spp, &samples).unwrap();
                } else {
                    assembler.push_samples(rect, spp, &values).unwrap();
                }
                let plane = assembler.finish().unwrap();
                let expected = oracle_plane(&values, (width, height, spp));
                for (i, (got, want)) in plane.data().iter().zip(expected.data()).enumerate() {
                    assert_eq!(got.to_bits(), want.to_bits(), "{kind} spp {spp} pixel {i}");
                }
            }
        }
    }

    #[test]
    fn tiles_assemble_into_the_same_plane() {
        let (width, height) = (13u32, 9u32);
        let tile_rects = [
            Rect::new(0, 0, 5, 2),
            Rect::new(5, 0, 8, 2),
            Rect::new(0, 2, 5, 7),
            Rect::new(5, 2, 8, 7),
        ];
        fn crop<S: Sample>(frame: &[S], (width, spp): (u32, u32), rect: Rect) -> Vec<S> {
            let (width, spp) = (width as usize, spp as usize);
            (rect.y..rect.y + rect.height)
                .flat_map(|y| {
                    let start = (y as usize * width + rect.x as usize) * spp;
                    frame[start..start + rect.width as usize * spp]
                        .iter()
                        .copied()
                })
                .collect()
        }
        fn assemble<S: Sample>(
            frame: &[S],
            (width, height, spp): (u32, u32, u32),
            rects: &[Rect],
        ) -> Plane {
            let mut assembler = LumaAssembler::new(width, height);
            for rect in rects {
                assembler
                    .push_samples(*rect, spp, &crop(frame, (width, spp), *rect))
                    .unwrap();
            }
            assembler.finish().unwrap()
        }
        let whole = [Rect::new(0, 0, width, height)];
        let reversed: Vec<Rect> = tile_rects.iter().rev().copied().collect();

        for spp in [1u32, 3, 4] {
            let dims = (width, height, spp);
            let samples = noise(width, height, spp, 17);
            let expected = oracle_plane(&samples, dims);
            assert_eq!(
                assemble(&samples, dims, &whole),
                expected,
                "u16 spp {spp} whole"
            );
            assert_eq!(
                assemble(&samples, dims, &reversed),
                expected,
                "u16 spp {spp} tiles"
            );

            let values = awkward_f32(width as usize * height as usize * spp as usize, 3);
            let expected = oracle_plane(&values, dims);
            let bits = |plane: &Plane| plane.data().iter().map(|v| v.to_bits()).collect::<Vec<_>>();
            assert_eq!(
                bits(&assemble(&values, dims, &whole)),
                bits(&expected),
                "f32 spp {spp} whole"
            );
            assert_eq!(
                bits(&assemble(&values, dims, &reversed)),
                bits(&expected),
                "f32 spp {spp} tiles"
            );
        }
    }

    #[test]
    fn tile_outside_frame_is_rejected() {
        let mut assembler = LumaAssembler::new(4, 4);
        let rect = Rect::new(2, 2, 4, 4);
        let tile = constant_tile(rect, 1, 100);
        match assembler.push_tile(&tile) {
            Err(AlignError::TileOutsideFrame { tile: t, frame }) => {
                assert_eq!(t, rect);
                assert_eq!(frame, (4, 4));
            }
            other => panic!("expected TileOutsideFrame, got {other:?}"),
        }
    }

    #[test]
    fn stream_of_f32_equals_the_u16_stream_on_integral_input() {
        let (width, height, spp) = (37u32, 23u32, 3u32);
        let samples = noise(width, height, spp, 11);
        let wide: Vec<f32> = samples.iter().map(|s| f32::from(*s)).collect();
        let source = |rect: Rect| {
            let mut rows = Vec::new();
            for y in rect.y..rect.y + rect.height {
                let start = (y * width + rect.x) as usize * spp as usize;
                rows.push(start..start + rect.width as usize * spp as usize);
            }
            rows
        };
        let narrow = AlignPyramid::stream::<_, ()>((width, height, spp), 2, 3, |rect, out| {
            let mut at = 0;
            for range in source(rect) {
                out[at..at + range.len()].copy_from_slice(&samples[range.clone()]);
                at += range.len();
            }
            Ok(())
        })
        .unwrap_or_else(|_| panic!("u16 stream"));
        let widened =
            AlignPyramid::stream::<_, ()>((width, height, spp), 2, 3, |rect, out: &mut [f32]| {
                let mut at = 0;
                for range in source(rect) {
                    out[at..at + range.len()].copy_from_slice(&wide[range.clone()]);
                    at += range.len();
                }
                Ok(())
            })
            .unwrap_or_else(|_| panic!("f32 stream"));
        for k in 1..=2 {
            assert_eq!(narrow.level(k), widened.level(k), "level {k}");
        }
    }

    #[test]
    fn stream_of_f32_keeps_values_above_65535() {
        let pyramid = AlignPyramid::stream::<_, ()>((16, 12, 1), 1, 2, |_, out: &mut [f32]| {
            out.fill(98_304.0);
            Ok(())
        })
        .unwrap_or_else(|_| panic!("f32 stream"));
        assert!(pyramid.level(1).data().iter().all(|v| *v == 98_304.0));
    }
}
