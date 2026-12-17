// SPDX-License-Identifier: GPL-3.0-only

//! The host half of the warp kernel: coverage and the out-of-footprint
//! precheck, in `f64` as `crates/core` does, without any `wgpu` type.
//!
//! An affine transform takes [`map_rows`] (one record per destination row),
//! any other [`map_coords`] (one per pixel). Both report the CPU twin's first
//! miss in raster order.

use focusforge_core::align::warp::clamp_tap;
use focusforge_core::align::{AlignError, Transform};
use focusforge_core::tile::Rect;

/// Bytes of one pixel's record, matching [`map_coords`]'s layout:
/// little-endian `offset: u32` (the floored source pixel's linear index in the
/// source rect, or [`UNCOVERED_OFFSET`]), then the `f32` fractions `tx`, `ty`.
pub const COORD_BYTES: usize = 12;

/// The `offset` of a pixel the source does not cover.
pub const UNCOVERED_OFFSET: u32 = u32::MAX;

/// Bytes of one destination row's record, matching [`map_rows`]'s layout, all
/// little-endian: the source position of the row's first pixel relative to the
/// source rect with 47 fraction bits, as whole pixels (`i32` x, y) and
/// fractions in units of `2^-32` (`u32` x, y), then the covered column interval
/// (`u32` start, end exclusive), each in the low 17 bits below the 15 bits of
/// that axis' fraction under `2^-32` (start: x, end: y).
pub const ROW_BYTES: usize = 24;

/// The widest destination the kernel's 16-bit column multiply covers.
const MAX_ROW_WIDTH: u32 = 1 << 16;

/// The source distance of one destination column per axis (x, y) with 47
/// fraction bits: whole pixels (rounded down), the fraction in units of `2^-32`
/// and the 15 bits below it. With fewer bits the positions of a wide frame
/// leave the CPU twin's `f32` fractions.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ColumnStep {
    pub whole: [i32; 2],
    pub frac: [u32; 2],
    pub low: [u16; 2],
}

/// `v` source pixels in units of `2^-47`.
fn fixed(v: f64) -> i128 {
    (v * 140_737_488_355_328.0).round() as i128
}

fn encode(offset: u32, tx: f32, ty: f32, out: &mut [u8]) {
    out[0..4].copy_from_slice(&offset.to_le_bytes());
    out[4..8].copy_from_slice(&tx.to_le_bytes());
    out[8..12].copy_from_slice(&ty.to_le_bytes());
}

fn contains(rect: Rect, x: u32, y: u32) -> bool {
    (rect.x..rect.x + rect.width).contains(&x) && (rect.y..rect.y + rect.height).contains(&y)
}

fn within(inner: Rect, outer: Rect) -> bool {
    inner.x >= outer.x
        && inner.y >= outer.y
        && inner.x + inner.width <= outer.x + outer.width
        && inner.y + inner.height <= outer.y + outer.height
}

/// Refuses a source rect whose pixels a `u32` index cannot address.
fn check_addressable(src_rect: Rect) -> Result<(), AlignError> {
    if u64::from(src_rect.width) * u64::from(src_rect.height) >= u64::from(UNCOVERED_OFFSET) {
        return Err(AlignError::Backend {
            detail: format!(
                "a {}x{} source rect has more pixels than a warp coordinate offset addresses",
                src_rect.width, src_rect.height
            ),
        });
    }
    Ok(())
}

/// Refuses a covered pixel at floored source position `(ix, iy)` whose tap
/// window, edge-clamped into the frame, leaves `src_rect`.
fn check_taps(src_rect: Rect, frame: (u32, u32), ix: i64, iy: i64) -> Result<(), AlignError> {
    let cols0 = clamp_tap(ix - 1, frame.0);
    let cols3 = clamp_tap(ix + 2, frame.0);
    let rows0 = clamp_tap(iy - 1, frame.1);
    let rows3 = clamp_tap(iy + 2, frame.1);
    let needed = Rect::new(
        cols0 as u32,
        rows0 as u32,
        (cols3 - cols0 + 1) as u32,
        (rows3 - rows0 + 1) as u32,
    );
    let fits = needed.x >= src_rect.x
        && needed.y >= src_rect.y
        && needed.x + needed.width <= src_rect.x + src_rect.width
        && needed.y + needed.height <= src_rect.y + src_rect.height;
    if fits {
        Ok(())
    } else {
        Err(AlignError::SourceTileTooSmall {
            needed,
            have: src_rect,
        })
    }
}

/// `warp_from_tile_into`'s per-pixel head without sampling: encodes each
/// destination row of [`COORD_BYTES`] records and hands it to
/// `write_row(row_index, bytes)`, returning the coverage, or the CPU twin's
/// [`AlignError::SourceTileTooSmall`] at the first covered pixel that misses.
///
/// Only `cone`, a rect inside `dst`, is mapped: the ring around it gets
/// [`UNCOVERED_OFFSET`] records, which the kernel answers with zero, and counts
/// as covered. `src_rect` need hold the cone's taps only.
pub fn map_coords(
    src_rect: Rect,
    frame: (u32, u32),
    dst: Rect,
    cone: Rect,
    t: &Transform,
    mut write_row: impl FnMut(usize, &[u8]),
) -> Result<Vec<bool>, AlignError> {
    let (frame_w, frame_h) = frame;
    check_addressable(src_rect)?;
    assert!(within(cone, dst), "the cone {cone:?} lies inside {dst:?}");
    let pixel_count = dst.width as usize * dst.height as usize;
    let mut row = vec![0u8; dst.width as usize * COORD_BYTES];
    let mut covered = Vec::with_capacity(pixel_count);

    for dy in 0..dst.height {
        for (dx, record) in (0..dst.width).zip(row.chunks_exact_mut(COORD_BYTES)) {
            if !contains(cone, dst.x + dx, dst.y + dy) {
                encode(UNCOVERED_OFFSET, 0.0, 0.0, record);
                covered.push(true);
                continue;
            }
            let ddx = (dst.x + dx) as f64;
            let ddy = (dst.y + dy) as f64;

            let mapped = t.map_point(ddx, ddy);
            let covered_centre = mapped.is_some_and(|(sx, sy)| {
                sx >= 0.0 && sx <= (frame_w - 1) as f64 && sy >= 0.0 && sy <= (frame_h - 1) as f64
            });

            if !covered_centre {
                encode(UNCOVERED_OFFSET, 0.0, 0.0, record);
                covered.push(false);
                continue;
            }

            let (sx, sy) = mapped.expect("covered_centre implies mapped is Some");
            let ix = sx.floor() as i64;
            let iy = sy.floor() as i64;
            let tx = (sx - ix as f64) as f32;
            let ty = (sy - iy as f64) as f32;

            check_taps(src_rect, frame, ix, iy)?;

            let offset = (iy - i64::from(src_rect.y)) * i64::from(src_rect.width)
                + (ix - i64::from(src_rect.x));
            let offset = u32::try_from(offset)
                .expect("a covered pixel's floored position lies inside the source rect");
            encode(offset, tx, ty, record);
            covered.push(true);
        }
        write_row(dy as usize, &row);
    }

    Ok(covered)
}

/// The columns of `0..width` where `holds` is true, as `[start, end)`, for a
/// `holds` that is true on a prefix or on a suffix of them.
fn monotone_interval(width: u32, holds: impl Fn(u32) -> bool) -> (u32, u32) {
    let first = width > 0 && holds(0);
    // The first column that disagrees with column 0.
    let (mut lo, mut hi) = (width.min(1), width);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if holds(mid) == first {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    if first { (0, lo) } else { (lo, width) }
}

/// [`map_coords`] for an affine `t`: writes one [`ROW_BYTES`] record per
/// destination row and returns the column step and the per-pixel coverage.
///
/// Both coordinates are monotone along a row, so its covered columns are one
/// interval. A position is column 0's plus column times step in integers,
/// hence the same in every tile.
///
/// Only `cone`, a rect inside `dst`, is mapped: a row outside it gets an empty
/// span, a row through it the span clipped to the cone's columns, and every
/// pixel outside the cone counts as covered. `src_rect` need hold the cone's
/// taps only.
pub fn map_rows(
    src_rect: Rect,
    frame: (u32, u32),
    dst: Rect,
    cone: Rect,
    t: &Transform,
    mut write_row: impl FnMut(usize, &[u8]),
) -> Result<(ColumnStep, Vec<bool>), AlignError> {
    check_addressable(src_rect)?;
    assert!(within(cone, dst), "the cone {cone:?} lies inside {dst:?}");
    if dst.width > MAX_ROW_WIDTH {
        return Err(AlignError::Backend {
            detail: format!(
                "a {} px wide warp destination exceeds {MAX_ROW_WIDTH} px",
                dst.width
            ),
        });
    }
    let max = [f64::from(frame.0) - 1.0, f64::from(frame.1) - 1.0];
    let per_column = [0, 1].map(|axis| fixed(t.m[axis][0] / t.m[2][2]));
    let step = ColumnStep {
        whole: per_column.map(|s| (s >> 47) as i32),
        frac: per_column.map(|s| (s >> 15) as u32),
        low: per_column.map(|s| (s & 0x7fff) as u16),
    };
    let origin = [i128::from(src_rect.x) << 47, i128::from(src_rect.y) << 47];

    let width = dst.width as usize;
    let mut covered = vec![false; width * dst.height as usize];
    for dy in 0..dst.height {
        let at = |dx: u32| {
            t.map_point(f64::from(dst.x + dx), f64::from(dst.y + dy))
                .map(<[f64; 2]>::from)
        };

        let in_cone_rows = contains(cone, cone.x, dst.y + dy);
        let (mut lo, mut hi) = (0, dst.width);
        if in_cone_rows {
            for (axis, &last) in max.iter().enumerate() {
                for (start, end) in [
                    monotone_interval(dst.width, |dx| at(dx).is_some_and(|p| p[axis] >= 0.0)),
                    monotone_interval(dst.width, |dx| at(dx).is_some_and(|p| p[axis] <= last)),
                ] {
                    lo = lo.max(start);
                    hi = hi.min(end);
                }
            }
            lo = lo.max(cone.x - dst.x);
            hi = hi.min(cone.x + cone.width - dst.x);
        } else {
            (lo, hi) = (0, 0);
        }
        let hi = hi.max(lo);

        let fits = |dx: u32| {
            let [sx, sy] = at(dx).expect("a covered column maps");
            check_taps(src_rect, frame, sx.floor() as i64, sy.floor() as i64)
        };
        // On a miss at either end, the scan finds the first in raster order.
        if lo < hi && (fits(lo).is_err() || fits(hi - 1).is_err()) {
            (lo..hi).try_for_each(fits)?;
        }

        // A row that does not map is empty, so its anchor is never read.
        let column_0 = t
            .map_point(0.0, f64::from(dst.y + dy))
            .map_or([0.0; 2], <[f64; 2]>::from);
        let anchor = [0, 1].map(|axis| {
            fixed(column_0[axis])
                .saturating_add(per_column[axis].saturating_mul(i128::from(dst.x)))
                .saturating_sub(origin[axis])
        });
        // `lo` and `hi` are at most `MAX_ROW_WIDTH`, 17 bits.
        let below = anchor.map(|a| ((a & 0x7fff) as u32) << 17);
        let words = [
            ((anchor[0] >> 47) as i32).to_le_bytes(),
            ((anchor[1] >> 47) as i32).to_le_bytes(),
            ((anchor[0] >> 15) as u32).to_le_bytes(),
            ((anchor[1] >> 15) as u32).to_le_bytes(),
            (lo | below[0]).to_le_bytes(),
            (hi | below[1]).to_le_bytes(),
        ];
        write_row(dy as usize, words.as_flattened());

        let row = &mut covered[dy as usize * width..][..width];
        row.fill(true);
        if in_cone_rows {
            let (from, to) = (
                (cone.x - dst.x) as usize,
                (cone.x + cone.width - dst.x) as usize,
            );
            row[from..to].fill(false);
            row[lo as usize..hi as usize].fill(true);
        }
    }

    Ok((step, covered))
}

#[cfg(test)]
mod tests {
    use focusforge_core::align::{AlignError, SourceFootprint, Transform};
    use focusforge_core::tile::{Rect, Tile};

    use super::{COORD_BYTES, ColumnStep, ROW_BYTES, UNCOVERED_OFFSET, map_coords, map_rows};

    /// The encoded rows and coverage of one `map_coords` call.
    fn run(
        src: Rect,
        frame: (u32, u32),
        dst: Rect,
        cone: Rect,
        t: &Transform,
    ) -> Result<(Vec<u8>, Vec<bool>), AlignError> {
        let mut bytes = Vec::new();
        let covered = map_coords(src, frame, dst, cone, t, |row, record| {
            assert_eq!(row, bytes.len() / record.len(), "rows arrive in order");
            assert_eq!(record.len(), dst.width as usize * COORD_BYTES);
            bytes.extend_from_slice(record);
        })?;
        Ok((bytes, covered))
    }

    fn word(bytes: &[u8], at: usize) -> [u8; 4] {
        bytes[at..at + 4].try_into().expect("4 bytes")
    }

    /// What the CPU twin decides for one destination pixel, from `map_point`
    /// in `f64`: the floored source pixel and the `f32` fractions.
    fn expected(t: &Transform, frame: (u32, u32), x: u32, y: u32) -> Option<(i64, i64, f32, f32)> {
        let (sx, sy) = t.map_point(f64::from(x), f64::from(y))?;
        let inside =
            sx >= 0.0 && sx <= f64::from(frame.0 - 1) && sy >= 0.0 && sy <= f64::from(frame.1 - 1);
        inside.then(|| {
            let (ix, iy) = (sx.floor(), sy.floor());
            (ix as i64, iy as i64, (sx - ix) as f32, (sy - iy) as f32)
        })
    }

    /// The kernel's arithmetic: the source position of column `dx` of a row
    /// record, per axis, relative to the source rect, in 32.32 fixed point with
    /// any lower bit folded into the last one.
    fn kernel_position(record: &[u8], step: ColumnStep, dx: u32) -> [i64; 2] {
        [0, 1].map(|axis| {
            let int = |at: usize| u32::from_le_bytes(word(record, at));
            let fixed = |whole: u32, frac: u32, low: u32| {
                (i64::from(whole as i32) << 47) + (i64::from(frac) << 15) + i64::from(low)
            };
            let anchor = fixed(int(4 * axis), int(8 + 4 * axis), int(16 + 4 * axis) >> 17);
            let step = fixed(
                step.whole[axis] as u32,
                step.frac[axis],
                step.low[axis].into(),
            );
            let at = anchor + i64::from(dx) * step;
            (at >> 15) | i64::from(at & 0x7fff != 0)
        })
    }

    #[derive(Clone, Copy)]
    enum Coverage {
        All,
        Some,
        None,
        FirstColumn,
    }

    /// The source rect a case names, or its destination's footprint.
    fn source_rect(
        name: &str,
        t: &Transform,
        frame: (u32, u32),
        dst: Rect,
        src: Option<Rect>,
    ) -> Rect {
        src.unwrap_or_else(|| match t.source_footprint(dst, frame) {
            Ok(SourceFootprint::Covers { read, .. }) => read,
            other => panic!("{name}: expected a covering footprint, got {other:?}"),
        })
    }

    fn assert_covered_count(name: &str, coverage: Coverage, dst: Rect, covered: &[bool]) {
        let pixels = dst.width as usize * dst.height as usize;
        assert_eq!(covered.len(), pixels, "{name}: coverage length");
        let count = covered.iter().filter(|&&c| c).count();
        match coverage {
            Coverage::All => assert_eq!(count, pixels, "{name}"),
            Coverage::Some => assert!(0 < count && count < pixels, "{name}: {count}"),
            Coverage::None => assert_eq!(count, 0, "{name}"),
            Coverage::FirstColumn => {
                assert_eq!(count, dst.height as usize, "{name}");
                assert!(
                    covered.iter().step_by(dst.width as usize).all(|&c| c),
                    "{name}"
                );
            }
        }
    }

    #[test]
    fn row_records_reconstruct_the_cpu_twins_taps_and_coverage() {
        let rect = Rect::new;
        // (name, transform, frame, destination, source rect or its footprint, coverage)
        let cases = [
            (
                "identity",
                Transform::identity(),
                (100, 80),
                rect(30, 20, 16, 8),
                None,
                Coverage::All,
            ),
            (
                "similarity",
                Transform::similarity(1.02, 0.03, 1.5, -1.0),
                (200, 160),
                rect(40, 30, 32, 16),
                None,
                Coverage::All,
            ),
            (
                "frame edge",
                Transform::translation(30.5, 0.25),
                (200, 100),
                rect(150, 20, 40, 8),
                None,
                Coverage::Some,
            ),
            (
                "far origin",
                Transform::similarity(1.0001, 0.0001, 3.2, 1.7),
                (50_000, 64),
                rect(49_920, 5, 64, 16),
                None,
                Coverage::All,
            ),
            (
                "wide rotated",
                Transform::similarity(0.97, 0.02, 12.3, 7.9),
                (4096, 2048),
                rect(300, 200, 2048, 16),
                None,
                Coverage::All,
            ),
            (
                "rows cross the top and bottom edges",
                Transform::similarity(1.0, 0.1, 5.0, -8.0),
                (120, 40),
                rect(0, 0, 100, 48),
                None,
                Coverage::Some,
            ),
            (
                "half turn, with rows wholly outside",
                Transform::similarity(1.0, std::f64::consts::PI, 100.0, 60.0),
                (80, 80),
                rect(0, 0, 128, 70),
                None,
                Coverage::Some,
            ),
            (
                "wholly outside",
                Transform::translation(600.0, 0.0),
                (200, 100),
                rect(0, 0, 32, 8),
                Some(Rect::new(1, 1, 8, 8)),
                Coverage::None,
            ),
        ];
        for (name, t, frame, dst, src, coverage) in cases {
            let src = source_rect(name, &t, frame, dst, src);
            let mut rows = Vec::new();
            let (step, covered) = map_rows(src, frame, dst, dst, &t, |row, record| {
                assert_eq!(row, rows.len() / ROW_BYTES, "rows arrive in order");
                assert_eq!(record.len(), ROW_BYTES);
                rows.extend_from_slice(record);
            })
            .unwrap_or_else(|e| panic!("{name}: {e}"));

            assert_eq!(rows.len(), dst.height as usize * ROW_BYTES, "{name}: bytes");
            assert_covered_count(name, coverage, dst, &covered);
            for (i, &is_covered) in covered.iter().enumerate() {
                let (dx, dy) = (i as u32 % dst.width, i as u32 / dst.width);
                let record = &rows[dy as usize * ROW_BYTES..][..ROW_BYTES];
                let int = |n: usize| u32::from_le_bytes(word(record, 4 * n));
                let inside = (int(4) & 0x1_ffff) <= dx && dx < (int(5) & 0x1_ffff);
                let want = expected(&t, frame, dst.x + dx, dst.y + dy);
                assert_eq!(is_covered, want.is_some(), "{name}: pixel {i} coverage");
                assert_eq!(inside, want.is_some(), "{name}: pixel {i} interval");
                let Some((ix, iy, tx, ty)) = want else {
                    continue;
                };
                let position = kernel_position(record, step, dx);
                for (axis, origin, want_i, want_t) in [(0, src.x, ix, tx), (1, src.y, iy, ty)] {
                    let got_i = i64::from(origin) + (position[axis] >> 32);
                    let got_t = position[axis] as u32 as f32 / 4_294_967_296.0;
                    let near = |a: f32, b: f32| (a - b).abs() <= 1e-5;
                    let ok = match got_i - want_i {
                        0 => near(got_t, want_t),
                        1 => near(got_t, 0.0) && near(want_t, 1.0),
                        -1 => near(got_t, 1.0) && near(want_t, 0.0),
                        _ => false,
                    };
                    assert!(
                        ok,
                        "{name}: pixel {i} axis {axis}: {got_i} + {got_t}, want {want_i} + {want_t}"
                    );
                }
            }
        }
    }

    /// The kernel interpolates with the CPU twin's `f32` fractions, far from
    /// column 0 too.
    #[test]
    fn row_fractions_are_the_cpu_twins_across_a_wide_frame() {
        // Multiples of 2^-36: the CPU twin's `f64` positions are exact.
        let bits = |v: f64| (v * 68_719_476_736.0).round() / 68_719_476_736.0;
        let (a, b) = (bits(1.0364), bits(0.0017));
        let t =
            Transform::projective([[a, -b, bits(-14.1)], [b, a, bits(-168.7)], [0.0, 0.0, 1.0]]);
        let frame = (50_000, 4096);
        let src = Rect::new(7, 5, 49_000, 4000);
        let dst = Rect::new(40_000, 1000, 2048, 4);
        let mut rows = Vec::new();
        let (step, _) = map_rows(src, frame, dst, dst, &t, |_, record| {
            rows.extend_from_slice(record);
        })
        .expect("the source holds the destination's taps");
        for (dy, record) in (0..).zip(rows.chunks_exact(ROW_BYTES)) {
            for dx in 0..dst.width {
                let (sx, sy) = t
                    .map_point(f64::from(dst.x + dx), f64::from(dst.y + dy))
                    .expect("affine");
                let got = kernel_position(record, step, dx);
                for (got, want) in got.into_iter().zip([sx, sy]) {
                    let want = (want - want.floor()) as f32;
                    // A smaller fraction keeps bits below the kernel's 2^-32.
                    if want >= 1.0 / 64.0 {
                        let got = got as u32 as f32 / 4_294_967_296.0;
                        assert_eq!(got.to_bits(), want.to_bits(), "({dx}, {dy}): {got} {want}");
                    }
                }
            }
        }
    }

    /// A tile's pixels carry the positions the same pixels carry in any other
    /// tile, bit for bit, so the warped output does not depend on tiling.
    #[test]
    fn row_positions_do_not_depend_on_the_destination_origin() {
        let t = Transform::similarity(0.97, 0.02, 12.3, 7.9);
        let frame = (4096, 2048);
        let src = Rect::new(0, 0, 4096, 2048);
        // The kernel's position of absolute pixel `(x, y)` in a tile at `dst`.
        let position = |dst: Rect, x: u32, y: u32| {
            let mut rows = Vec::new();
            let (step, _) = map_rows(src, frame, dst, dst, &t, |_, record| {
                rows.extend_from_slice(record);
            })
            .expect("the source holds the whole frame");
            let at = (y - dst.y) as usize * ROW_BYTES;
            kernel_position(&rows[at..at + ROW_BYTES], step, x - dst.x)
        };
        let whole = Rect::new(256, 128, 1024, 8);
        let inner = Rect::new(963, 131, 129, 2);
        for x in inner.x..inner.x + inner.width {
            assert_eq!(position(whole, x, 132), position(inner, x, 132), "x {x}");
        }
    }

    #[test]
    fn pixel_records_decode_to_the_cpu_twins_tap_origin_fractions_and_coverage() {
        // (name, transform, frame, destination, source rect or its footprint, coverage)
        let cases = [
            (
                "projective",
                Transform::projective([[1.0, 0.02, 3.0], [0.01, 1.0, -2.0], [0.0004, 0.0002, 1.0]]),
                (200, 160),
                Rect::new(20, 10, 40, 24),
                None,
                Coverage::All,
            ),
            (
                "vanishing w",
                Transform::projective([[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [-1.0, 0.0, 1.0]]),
                (100, 100),
                Rect::new(0, 0, 4, 4),
                Some(Rect::new(0, 0, 10, 10)),
                Coverage::FirstColumn,
            ),
        ];
        for (name, t, frame, dst, src, coverage) in cases {
            let src = source_rect(name, &t, frame, dst, src);
            assert!(
                src.x > 0 || name == "vanishing w",
                "{name}: the source rect's origin must not be 0"
            );
            let (bytes, covered) =
                run(src, frame, dst, dst, &t).unwrap_or_else(|e| panic!("{name}: {e}"));

            let pixels = dst.width as usize * dst.height as usize;
            assert_eq!(bytes.len(), pixels * COORD_BYTES, "{name}: bytes");
            assert_covered_count(name, coverage, dst, &covered);
            for (i, &is_covered) in covered.iter().enumerate() {
                let (x, y) = (dst.x + i as u32 % dst.width, dst.y + i as u32 / dst.width);
                let at = i * COORD_BYTES;
                let offset = u32::from_le_bytes(word(&bytes, at));
                let (tx, ty) = (word(&bytes, at + 4), word(&bytes, at + 8));
                match expected(&t, frame, x, y) {
                    Some((ix, iy, ex_tx, ex_ty)) => {
                        assert!(is_covered, "{name}: pixel {i} covered");
                        assert_eq!(
                            i64::from(src.x) + i64::from(offset % src.width),
                            ix,
                            "{name}: pixel {i} tap column"
                        );
                        assert_eq!(
                            i64::from(src.y) + i64::from(offset / src.width),
                            iy,
                            "{name}: pixel {i} tap row"
                        );
                        assert_eq!(tx, ex_tx.to_le_bytes(), "{name}: pixel {i} tx bits");
                        assert_eq!(ty, ex_ty.to_le_bytes(), "{name}: pixel {i} ty bits");
                    }
                    None => {
                        assert!(!is_covered, "{name}: pixel {i} uncovered");
                        assert_eq!(offset, UNCOVERED_OFFSET, "{name}: pixel {i} sentinel");
                        assert_eq!((tx, ty), ([0; 4], [0; 4]), "{name}: pixel {i} fractions");
                    }
                }
            }
        }
    }

    /// The `[start, end)` columns a row record covers.
    fn span(record: &[u8]) -> (u32, u32) {
        let int = |n: usize| u32::from_le_bytes(word(record, 4 * n)) & 0x1_ffff;
        (int(4), int(5))
    }

    /// `map_rows` over `cone` inside `dst`, against the same call over the whole
    /// of `dst`: the ring is covered with empty spans, and the cone's rows keep
    /// the whole run's anchors, spans clipped to the cone's columns and coverage.
    #[test]
    fn row_records_over_a_cone_leave_the_ring_empty_and_covered() {
        let rect = Rect::new;
        // (name, transform, frame, destination, cone)
        let cases = [
            (
                "inside",
                Transform::similarity(1.02, 0.03, 1.5, -1.0),
                (200, 160),
                rect(40, 30, 32, 16),
                rect(48, 34, 16, 8),
            ),
            (
                "across the frame edge",
                Transform::translation(30.5, 0.25),
                (200, 100),
                rect(150, 20, 40, 8),
                rect(160, 21, 20, 5),
            ),
            (
                "touching every side",
                Transform::similarity(1.0, 0.1, 5.0, -8.0),
                (120, 40),
                rect(0, 0, 100, 48),
                rect(0, 0, 100, 48),
            ),
        ];
        for (name, t, frame, dst, cone) in cases {
            let src = source_rect(name, &t, frame, dst, None);
            let rows_of = |cone: Rect| {
                let mut rows = Vec::new();
                let (_, covered) = map_rows(src, frame, dst, cone, &t, |_, record| {
                    rows.extend_from_slice(record);
                })
                .unwrap_or_else(|e| panic!("{name}: {e}"));
                (rows, covered)
            };
            let (whole_rows, whole_covered) = rows_of(dst);
            let (rows, covered) = rows_of(cone);
            let (cx0, cx1) = (cone.x - dst.x, cone.x + cone.width - dst.x);
            for dy in 0..dst.height {
                let at = dy as usize * ROW_BYTES;
                let (record, whole) = (&rows[at..at + ROW_BYTES], &whole_rows[at..at + ROW_BYTES]);
                let in_rows = (cone.y - dst.y..cone.y + cone.height - dst.y).contains(&dy);
                let (lo, hi) = span(record);
                if in_rows {
                    let (whole_lo, whole_hi) = span(whole);
                    assert_eq!(record[..16], whole[..16], "{name}: row {dy} anchor");
                    let want = (whole_lo.max(cx0), whole_hi.min(cx1));
                    if want.0 < want.1 {
                        assert_eq!((lo, hi), want, "{name}: row {dy} span");
                    } else {
                        assert!(lo >= hi, "{name}: row {dy} span {lo}..{hi} must be empty");
                    }
                } else {
                    assert_eq!((lo, hi), (0, 0), "{name}: ring row {dy} span");
                }
                for dx in 0..dst.width {
                    let i = (dy * dst.width + dx) as usize;
                    let in_cone = in_rows && (cx0..cx1).contains(&dx);
                    let want = !in_cone || whole_covered[i];
                    assert_eq!(covered[i], want, "{name}: pixel ({dx}, {dy}) coverage");
                }
            }
        }
    }

    /// The per-pixel records of a cone: ring pixels carry the uncovered
    /// sentinel and count as covered, cone pixels are the whole run's, and the
    /// source rect needs to hold only the cone's taps.
    #[test]
    fn pixel_records_over_a_cone_are_uncovered_to_the_kernel_and_covered_to_fusion() {
        let t = Transform::projective([[1.0, 0.02, 3.0], [0.01, 1.0, -2.0], [0.0004, 0.0002, 1.0]]);
        let frame = (200, 160);
        let dst = Rect::new(20, 10, 40, 24);
        let cone = Rect::new(28, 14, 20, 12);
        let wide = source_rect("whole", &t, frame, dst, None);
        let (whole_bytes, whole_covered) = run(wide, frame, dst, dst, &t).expect("whole run");
        let (bytes, covered) = run(wide, frame, dst, cone, &t).expect("cone run");
        for dy in 0..dst.height {
            for dx in 0..dst.width {
                let i = (dy * dst.width + dx) as usize;
                let at = i * COORD_BYTES..(i + 1) * COORD_BYTES;
                let in_cone = (cone.x - dst.x..cone.x + cone.width - dst.x).contains(&dx)
                    && (cone.y - dst.y..cone.y + cone.height - dst.y).contains(&dy);
                if in_cone {
                    assert_eq!(
                        bytes[at.clone()],
                        whole_bytes[at],
                        "pixel ({dx}, {dy}) record"
                    );
                    assert_eq!(covered[i], whole_covered[i], "pixel ({dx}, {dy}) coverage");
                } else {
                    let mut sentinel = [0u8; COORD_BYTES];
                    sentinel[..4].copy_from_slice(&UNCOVERED_OFFSET.to_le_bytes());
                    assert_eq!(bytes[at], sentinel, "ring pixel ({dx}, {dy}) record");
                    assert!(covered[i], "ring pixel ({dx}, {dy}) covered");
                }
            }
        }
        // The ring's taps are not checked: the cone's own footprint serves the
        // cone run and is too small for the whole destination.
        let narrow = source_rect("cone", &t, frame, cone, None);
        run(narrow, frame, dst, cone, &t).expect("a source rect holding only the cone's taps");
        run(narrow, frame, dst, dst, &t).expect_err("the whole destination needs more");
    }

    #[test]
    fn source_too_small_matches_the_cpu_twins_payload() {
        // (name, source rect, destination, transform). The first is the CPU
        // twin's own too-small-source geometry; the others miss mid-row.
        let cases = [
            (
                "no kernel margin",
                Rect::new(5, 5, 1, 1),
                Rect::new(5, 5, 1, 1),
                Transform::identity(),
            ),
            (
                "right of the source",
                Rect::new(0, 0, 10, 20),
                Rect::new(2, 2, 16, 4),
                Transform::identity(),
            ),
            (
                "below the source, on a sloped row",
                Rect::new(0, 0, 60, 9),
                Rect::new(2, 2, 40, 4),
                Transform::similarity(1.0, 0.1, 0.0, 0.0),
            ),
        ];
        let frame = (100, 100);
        for (name, src_rect, dst, t) in cases {
            let src = Tile {
                rect: src_rect,
                samples_per_pixel: 1,
                samples: vec![1000; src_rect.width as usize * src_rect.height as usize],
            };
            let cpu = focusforge_core::align::warp::warp_from_tile(&src, frame, dst, &t)
                .expect_err("the CPU twin must refuse this geometry");
            let AlignError::SourceTileTooSmall { needed, have } = cpu else {
                panic!("{name}: expected SourceTileTooSmall, got {cpu:?}");
            };
            let per_pixel = run(src_rect, frame, dst, dst, &t).map(|_| ());
            let per_row = map_rows(src_rect, frame, dst, dst, &t, |_, _| {}).map(|_| ());
            for (path, got) in [("per pixel", per_pixel), ("per row", per_row)] {
                match got {
                    Err(AlignError::SourceTileTooSmall {
                        needed: got_needed,
                        have: got_have,
                    }) => assert_eq!((got_needed, got_have), (needed, have), "{name}: {path}"),
                    other => panic!("{name}: {path}: expected SourceTileTooSmall, got {other:?}"),
                }
            }
        }
    }
}
