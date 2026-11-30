// SPDX-License-Identifier: GPL-3.0-or-later

//! The host half of the warp kernel: per-destination-pixel coordinate
//! mapping and the out-of-footprint precheck, in `f64` as `crates/core`
//! does. Names no `wgpu` type, so it is not feature-gated. [`map_coords`]
//! checks per pixel in raster order, not from the corners, so a
//! `SourceTileTooSmall` carries the CPU twin's exact `needed` rect.

use focusforge_core::align::warp::clamp_tap;
use focusforge_core::align::{AlignError, Transform};
use focusforge_core::tile::Rect;

/// Bytes of one pixel's record, matching WGSL `Coord` (`warp_bicubic.wgsl`):
/// little-endian `offset: u32` (the floored source pixel's linear index in the
/// source rect, or [`UNCOVERED_OFFSET`]), then the `f32` fractions `tx`, `ty`.
pub const COORD_BYTES: usize = 12;

/// The `offset` of a pixel the source does not cover.
pub const UNCOVERED_OFFSET: u32 = u32::MAX;

fn encode(offset: u32, tx: f32, ty: f32, out: &mut [u8]) {
    out[0..4].copy_from_slice(&offset.to_le_bytes());
    out[4..8].copy_from_slice(&tx.to_le_bytes());
    out[8..12].copy_from_slice(&ty.to_le_bytes());
}

/// `warp_from_tile_into`'s per-pixel head without sampling: encodes each
/// destination row of [`COORD_BYTES`] records and hands it to
/// `write_row(row_index, bytes)`, returning the coverage, or the CPU twin's
/// [`AlignError::SourceTileTooSmall`] at the first covered pixel that misses.
pub fn map_coords(
    src_rect: Rect,
    frame: (u32, u32),
    dst: Rect,
    t: &Transform,
    mut write_row: impl FnMut(usize, &[u8]),
) -> Result<Vec<bool>, AlignError> {
    let (frame_w, frame_h) = frame;
    if u64::from(src_rect.width) * u64::from(src_rect.height) >= u64::from(UNCOVERED_OFFSET) {
        return Err(AlignError::Backend {
            detail: format!(
                "a {}x{} source rect has more pixels than a warp coordinate offset addresses",
                src_rect.width, src_rect.height
            ),
        });
    }
    let pixel_count = dst.width as usize * dst.height as usize;
    let mut row = vec![0u8; dst.width as usize * COORD_BYTES];
    let mut covered = Vec::with_capacity(pixel_count);

    for dy in 0..dst.height {
        for (dx, record) in (0..dst.width).zip(row.chunks_exact_mut(COORD_BYTES)) {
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

            let cols0 = clamp_tap(ix - 1, frame_w);
            let cols3 = clamp_tap(ix + 2, frame_w);
            let rows0 = clamp_tap(iy - 1, frame_h);
            let rows3 = clamp_tap(iy + 2, frame_h);
            let needed = Rect {
                x: cols0 as u32,
                y: rows0 as u32,
                width: (cols3 - cols0 + 1) as u32,
                height: (rows3 - rows0 + 1) as u32,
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

#[cfg(test)]
mod tests {
    use focusforge_core::align::{AlignError, SourceFootprint, Transform};
    use focusforge_core::tile::{Rect, Tile};

    use super::{COORD_BYTES, UNCOVERED_OFFSET, map_coords};

    /// The encoded rows and coverage of one `map_coords` call.
    fn run(
        src: Rect,
        frame: (u32, u32),
        dst: Rect,
        t: &Transform,
    ) -> Result<(Vec<u8>, Vec<bool>), AlignError> {
        let mut bytes = Vec::new();
        let covered = map_coords(src, frame, dst, t, |row, record| {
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

    #[derive(Clone, Copy)]
    enum Coverage {
        All,
        Some,
        FirstColumn,
    }

    #[test]
    fn rows_decode_to_the_cpu_twins_tap_origin_fractions_and_coverage() {
        let whole = |w, h| Rect {
            x: 0,
            y: 0,
            width: w,
            height: h,
        };
        let rect = |x, y, width, height| Rect {
            x,
            y,
            width,
            height,
        };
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
                "affine",
                Transform::similarity(1.02, 0.03, 1.5, -1.0),
                (200, 160),
                rect(40, 30, 32, 16),
                None,
                Coverage::All,
            ),
            (
                "projective",
                Transform::projective([[1.0, 0.02, 3.0], [0.01, 1.0, -2.0], [0.0004, 0.0002, 1.0]]),
                (200, 160),
                rect(20, 10, 40, 24),
                None,
                Coverage::All,
            ),
            (
                "vanishing w",
                Transform::projective([[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [-1.0, 0.0, 1.0]]),
                (100, 100),
                rect(0, 0, 4, 4),
                Some(whole(10, 10)),
                Coverage::FirstColumn,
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
        ];
        for (name, t, frame, dst, src, coverage) in cases {
            let src = src.unwrap_or_else(|| match t.source_footprint(dst, frame) {
                Ok(SourceFootprint::Covers { read, .. }) => read,
                other => panic!("{name}: expected a covering footprint, got {other:?}"),
            });
            assert!(
                src.x > 0 || name == "vanishing w",
                "{name}: the source rect's origin must not be 0"
            );
            let (bytes, covered) =
                run(src, frame, dst, &t).unwrap_or_else(|e| panic!("{name}: {e}"));

            let pixels = dst.width as usize * dst.height as usize;
            assert_eq!(bytes.len(), pixels * COORD_BYTES, "{name}: bytes");
            assert_eq!(covered.len(), pixels, "{name}: coverage length");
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
            let covered_count = covered.iter().filter(|&&c| c).count();
            match coverage {
                Coverage::All => assert_eq!(covered_count, pixels, "{name}"),
                Coverage::Some => assert!(0 < covered_count && covered_count < pixels, "{name}"),
                Coverage::FirstColumn => {
                    assert_eq!(covered_count, dst.height as usize, "{name}");
                    assert!(
                        covered.iter().step_by(dst.width as usize).all(|&c| c),
                        "{name}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_coordinate_record_is_12_bytes() {
        assert_eq!(COORD_BYTES, 12);
    }

    #[test]
    fn source_too_small_matches_the_cpu_twins_payload() {
        // Same geometry as the CPU twin's own too-small-source test.
        let src = Tile {
            rect: Rect {
                x: 5,
                y: 5,
                width: 1,
                height: 1,
            },
            samples_per_pixel: 1,
            samples: vec![1000],
        };
        let dst = Rect {
            x: 5,
            y: 5,
            width: 1,
            height: 1,
        };
        let t = Transform::identity();
        let frame = (100, 100);

        let gpu_err = run(src.rect, frame, dst, &t)
            .expect_err("a source tile with no kernel margin must be refused");
        let cpu_err = focusforge_core::align::warp::warp_from_tile(&src, frame, dst, &t)
            .expect_err("the CPU twin must refuse the same geometry");

        match (gpu_err, cpu_err) {
            (
                AlignError::SourceTileTooSmall {
                    needed: gpu_needed,
                    have: gpu_have,
                },
                AlignError::SourceTileTooSmall {
                    needed: cpu_needed,
                    have: cpu_have,
                },
            ) => {
                assert_eq!(gpu_needed, cpu_needed);
                assert_eq!(gpu_have, cpu_have);
            }
            other => panic!("expected SourceTileTooSmall on both sides, got {other:?}"),
        }
    }
}
