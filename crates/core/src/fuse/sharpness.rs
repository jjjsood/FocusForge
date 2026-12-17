// SPDX-License-Identifier: GPL-3.0-only

//! The one thing `weighted_average` and `depth_map` genuinely share: the
//! level-0 detail plane both take their per-pixel sharpness measure from
//! (via [`crate::fuse::laplacian::score_plane`], `pub` so `crates/gpu`'s
//! parity tests can call it too), and its pinned reach constant. Nothing
//! algorithm-specific lives here -- no weight formula, no tie-break, no
//! degenerate-input rule.

use crate::fuse::PyramidError;
use crate::fuse::pyramid::Plane;
use crate::tile::Sample;

/// How far a pixel of the detail plane reads in the source: the one-level
/// reduce (`2`) plus the expand it is subtracted from (`2`). Coverage erosion
/// and tile planning both start from this reach.
pub(crate) const DETAIL_REACH: u32 = 4;

/// For every pixel of a `width x height` tile, the Chebyshev (chessboard)
/// distance to the nearest uncovered pixel inside the tile, `u32::MAX` where
/// the tile has none. Two row-major raster passes, each reading only the
/// current row and its neighbour row.
pub(crate) fn uncovered_distance(covered: &[bool], width: u32, height: u32) -> Vec<u32> {
    let (w, h) = (width as usize, height as usize);
    debug_assert_eq!(covered.len(), w * h);
    let relax = |value: u32, neighbour: u32| value.min(neighbour.saturating_add(1));
    let mut distance: Vec<u32> = covered
        .iter()
        .map(|&c| if c { u32::MAX } else { 0 })
        .collect();
    for y in 0..h {
        let (above, rest) = distance.split_at_mut(y * w);
        let row = &mut rest[..w];
        let above = (y > 0).then(|| &above[(y - 1) * w..]);
        for x in 0..w {
            let mut value = row[x];
            if x > 0 {
                value = relax(value, row[x - 1]);
            }
            if let Some(above) = above {
                value = relax(value, above[x]);
                if x > 0 {
                    value = relax(value, above[x - 1]);
                }
                if x + 1 < w {
                    value = relax(value, above[x + 1]);
                }
            }
            row[x] = value;
        }
    }
    for y in (0..h).rev() {
        let (head, below) = distance.split_at_mut((y + 1) * w);
        let row = &mut head[y * w..];
        let below = (y + 1 < h).then(|| &below[..w]);
        for x in (0..w).rev() {
            let mut value = row[x];
            if x + 1 < w {
                value = relax(value, row[x + 1]);
            }
            if let Some(below) = below {
                value = relax(value, below[x]);
                if x > 0 {
                    value = relax(value, below[x - 1]);
                }
                if x + 1 < w {
                    value = relax(value, below[x + 1]);
                }
            }
            row[x] = value;
        }
    }
    distance
}

/// Which pixels of a `width x height` tile keep a frame eligible: those with
/// no uncovered pixel within `reach` (Chebyshev) of them, i.e. the coverage
/// mask eroded by a `(2 * reach + 1)`-square box. Pixels past the tile's
/// edge are not looked at; the scheduler's margin already holds real samples
/// there.
pub(crate) fn eligible(covered: &[bool], width: u32, height: u32, reach: u32) -> Vec<bool> {
    uncovered_distance(covered, width, height)
        .into_iter()
        .map(|distance| distance > reach)
        .collect()
}

/// The level-0 Laplacian detail plane of one frame's tile: `build(samples,
/// width, height, spp, 1).levels()[0]`. `L_0 = base - expand(reduce(base))`
/// is the whole detail plane, with reach [`DETAIL_REACH`], so one level
/// suffices. The level is moved out of the pyramid and the residual is
/// dropped.
pub(crate) fn detail_plane<S: Sample>(
    samples: &[S],
    width: u32,
    height: u32,
    spp: u32,
) -> Result<Plane, PyramidError> {
    let mut levels = crate::fuse::build(samples, width, height, spp, 1)?.into_levels();
    Ok(levels.swap_remove(0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eligible_erodes_by_exactly_the_reach() {
        let (w, h) = (40u32, 23u32);
        for reach in [0u32, 3, 14] {
            let mut covered = vec![true; (w * h) as usize];
            covered[(7 * w + 10) as usize] = false;
            covered[((h - 1) * w) as usize] = false;
            let got = eligible(&covered, w, h, reach);
            for y in 0..h {
                for x in 0..w {
                    let near =
                        |cx: u32, cy: u32| x.abs_diff(cx) <= reach && y.abs_diff(cy) <= reach;
                    let expected = !(near(10, 7) || near(0, h - 1));
                    assert_eq!(
                        got[(y * w + x) as usize],
                        expected,
                        "reach {reach} at ({x}, {y})"
                    );
                }
            }
        }
    }

    /// The definition: a pixel stays when every pixel within `reach`
    /// (Chebyshev) of it inside the tile is covered.
    fn naive_eligible(covered: &[bool], w: u32, h: u32, reach: u32) -> Vec<bool> {
        (0..h)
            .flat_map(|y| (0..w).map(move |x| (x, y)))
            .map(|(x, y)| {
                (0..h).filter(|&cy| cy.abs_diff(y) <= reach).all(|cy| {
                    (0..w)
                        .filter(|&cx| cx.abs_diff(x) <= reach)
                        .all(|cx| covered[(cy * w + cx) as usize])
                })
            })
            .collect()
    }

    #[test]
    fn eligible_matches_a_naive_erosion_on_random_masks() {
        let mut state = 0x9e37_79b9u32;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state
        };
        for (w, h) in [(1u32, 17u32), (17, 1), (23, 40), (64, 9)] {
            let len = (w * h) as usize;
            let mut masks = vec![vec![true; len], vec![false; len]];
            for uncovered_in_64 in [1u32, 4, 20] {
                masks.push((0..len).map(|_| next() % 64 >= uncovered_in_64).collect());
            }
            for covered in &masks {
                for reach in [0u32, 1, 5, 64] {
                    assert!(
                        eligible(covered, w, h, reach) == naive_eligible(covered, w, h, reach),
                        "{w}x{h} reach {reach}"
                    );
                }
            }
        }
    }

    fn flat(width: u32, height: u32, spp: u32, value: u16) -> Vec<u16> {
        vec![value; width as usize * height as usize * spp as usize]
    }

    #[test]
    fn detail_plane_of_flat_input_is_zero() {
        let (width, height, spp) = (8u32, 8u32, 3u32);
        let samples = flat(width, height, spp, 12345);
        let plane = detail_plane(&samples, width, height, spp).unwrap();
        assert_eq!(plane.width(), width);
        assert_eq!(plane.height(), height);
        assert_eq!(plane.samples_per_pixel(), spp);
        assert!(
            plane.data().iter().all(|&v| v == 0.0),
            "a flat frame's level-0 Laplacian must be exactly zero everywhere"
        );
    }

    #[test]
    fn detail_plane_matches_a_direct_one_level_build() {
        // `max_levels(width, height)` must be at least 1 for a direct
        // one-level `build` to succeed at all -- `floor(log2(min(w, h) / 4))`
        // needs `min(w, h) >= 8`.
        let (width, height, spp) = (16u32, 12u32, 1u32);
        let samples: Vec<u16> = (0..(width * height * spp))
            .map(|i| (i * 37) as u16)
            .collect();
        let plane = detail_plane(&samples, width, height, spp).unwrap();
        let direct = crate::fuse::build(&samples, width, height, spp, 1).unwrap();
        assert_eq!(plane.data(), direct.levels()[0].data());
    }

    #[test]
    fn detail_plane_matches_a_direct_one_level_build_on_odd_multichannel_input() {
        let (width, height, spp) = (21u32, 13u32, 3u32);
        let samples: Vec<u16> = (0..(width * height * spp))
            .map(|i| (i * 7919) as u16)
            .collect();
        let plane = detail_plane(&samples, width, height, spp).unwrap();
        let direct = crate::fuse::build(&samples, width, height, spp, 1).unwrap();
        let moved = direct.clone().into_levels();
        assert_eq!(moved.len(), 1);
        assert_eq!(plane, direct.levels()[0]);
        assert_eq!(plane, moved[0]);
    }

    #[test]
    fn detail_plane_propagates_a_buffer_size_error() {
        let err = detail_plane(&[0u16; 3], 4, 4, 1).unwrap_err();
        assert!(matches!(err, PyramidError::BufferSize { .. }));
    }
}
