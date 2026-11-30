// SPDX-License-Identifier: GPL-3.0-or-later

//! EXIF Orientation: how a frame as stored maps onto the upright frame the
//! pipeline sees. All eight maps send rectangles to rectangles, so an upright
//! tile reads exactly one stored rectangle.

use crate::tile::Rect;

/// The eight EXIF Orientation values, named by the transform that turns the
/// stored frame upright.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Orientation {
    /// 1: stored as displayed.
    Upright,
    /// 2: mirrored left to right.
    MirrorX,
    /// 3: rotated 180 degrees.
    Rotate180,
    /// 4: mirrored top to bottom.
    MirrorY,
    /// 5: transposed across the main diagonal.
    Transpose,
    /// 6: rotated 90 degrees clockwise to display.
    Rotate90,
    /// 7: transposed across the anti-diagonal.
    Transverse,
    /// 8: rotated 90 degrees counter-clockwise to display.
    Rotate270,
}

impl Orientation {
    /// The orientation for an EXIF tag value; anything outside 1-8 is upright.
    pub(crate) fn from_exif(value: u16) -> Self {
        match value {
            2 => Self::MirrorX,
            3 => Self::Rotate180,
            4 => Self::MirrorY,
            5 => Self::Transpose,
            6 => Self::Rotate90,
            7 => Self::Transverse,
            8 => Self::Rotate270,
            _ => Self::Upright,
        }
    }

    /// The EXIF tag value (1-8) of this orientation.
    pub(crate) fn exif(self) -> u16 {
        match self {
            Self::Upright => 1,
            Self::MirrorX => 2,
            Self::Rotate180 => 3,
            Self::MirrorY => 4,
            Self::Transpose => 5,
            Self::Rotate90 => 6,
            Self::Transverse => 7,
            Self::Rotate270 => 8,
        }
    }

    /// The upright `(width, height)` of a frame stored `stored_w` x `stored_h`.
    pub(crate) fn upright_dims(self, stored_w: u32, stored_h: u32) -> (u32, u32) {
        match self {
            Self::Transpose | Self::Rotate90 | Self::Transverse | Self::Rotate270 => {
                (stored_h, stored_w)
            }
            _ => (stored_w, stored_h),
        }
    }

    /// The stored pixel that upright pixel `(x, y)` shows.
    pub(crate) fn stored_xy(self, x: u32, y: u32, stored_w: u32, stored_h: u32) -> (u32, u32) {
        let (last_x, last_y) = (stored_w - 1, stored_h - 1);
        match self {
            Self::Upright => (x, y),
            Self::MirrorX => (last_x - x, y),
            Self::Rotate180 => (last_x - x, last_y - y),
            Self::MirrorY => (x, last_y - y),
            Self::Transpose => (y, x),
            Self::Rotate90 => (y, last_y - x),
            Self::Transverse => (last_x - y, last_y - x),
            Self::Rotate270 => (last_x - y, x),
        }
    }

    /// The stored rectangle that `upright` reads.
    pub(crate) fn stored_rect(self, upright: Rect, stored_w: u32, stored_h: u32) -> Rect {
        let (ax, ay) = self.stored_xy(upright.x, upright.y, stored_w, stored_h);
        let (bx, by) = self.stored_xy(
            upright.x + upright.width - 1,
            upright.y + upright.height - 1,
            stored_w,
            stored_h,
        );
        Rect {
            x: ax.min(bx),
            y: ay.min(by),
            width: ax.abs_diff(bx) + 1,
            height: ay.abs_diff(by) + 1,
        }
    }

    /// Writes into `out` the `upright` tile's pixels whose stored pixel lies
    /// in `source_rect`; every other `out` sample is left as it was.
    /// `source` holds `source_rect`, in stored coordinates, row-major with
    /// `samples_per_pixel` interleaved; `stored_dims` is the stored frame's
    /// size and `out` is the upright tile, row-major.
    pub(crate) fn fill_upright(
        self,
        source: &[u16],
        source_rect: Rect,
        upright: Rect,
        stored_dims: (u32, u32),
        samples_per_pixel: usize,
        out: &mut [u16],
    ) {
        /// Stored pixels per side of one transpose block.
        const BLOCK: usize = 32;
        let wanted = self.stored_rect(upright, stored_dims.0, stored_dims.1);
        let (x0, y0) = (source_rect.x.max(wanted.x), source_rect.y.max(wanted.y));
        let x1 = (source_rect.x + source_rect.width).min(wanted.x + wanted.width);
        let y1 = (source_rect.y + source_rect.height).min(wanted.y + wanted.height);
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        let (last_x, last_y) = (stored_dims.0 - 1, stored_dims.1 - 1);
        let spp = samples_per_pixel;
        let source_stride = source_rect.width as usize * spp;
        let out_stride = upright.width as usize * spp;
        // The samples of stored pixels `from_x..to_x` of stored row `y`.
        let source_row = |y: u32, from_x: u32, to_x: u32| {
            let start = (y - source_rect.y) as usize * source_stride
                + (from_x - source_rect.x) as usize * spp;
            &source[start..start + (to_x - from_x) as usize * spp]
        };
        match self {
            Self::Upright | Self::MirrorX | Self::Rotate180 | Self::MirrorY => {
                let mirror_x = matches!(self, Self::MirrorX | Self::Rotate180);
                let mirror_y = matches!(self, Self::Rotate180 | Self::MirrorY);
                for y in y0..y1 {
                    let upright_y = if mirror_y { last_y - y } else { y };
                    let row_start = (upright_y - upright.y) as usize * out_stride;
                    let row = &mut out[row_start..row_start + out_stride];
                    let samples = source_row(y, x0, x1);
                    if mirror_x {
                        for (x, pixel) in (x0..x1).zip(samples.chunks_exact(spp)) {
                            let at = (last_x - x - upright.x) as usize * spp;
                            row[at..at + spp].copy_from_slice(pixel);
                        }
                    } else {
                        let at = (x0 - upright.x) as usize * spp;
                        row[at..at + samples.len()].copy_from_slice(samples);
                    }
                }
            }
            Self::Transpose | Self::Rotate90 | Self::Transverse | Self::Rotate270 => {
                // Stored row `y` becomes upright column `column_base ± y`
                // and stored column `x` upright row `row_base ± x`.
                let (flip_column, row_base, flip_row) = match self {
                    Self::Transpose => (false, 0, false),
                    Self::Rotate90 => (true, 0, false),
                    Self::Transverse => (true, last_x, true),
                    _ => (false, last_x, true),
                };
                for block_y in (y0..y1).step_by(BLOCK) {
                    let block_end_y = (block_y + BLOCK as u32).min(y1);
                    for block_x in (x0..x1).step_by(BLOCK) {
                        let block_end_x = (block_x + BLOCK as u32).min(x1);
                        for y in block_y..block_end_y {
                            let column = if flip_column { last_y - y } else { y };
                            let column = (column - upright.x) as usize * spp;
                            let samples = source_row(y, block_x, block_end_x);
                            for (x, pixel) in (block_x..block_end_x).zip(samples.chunks_exact(spp))
                            {
                                let row = if flip_row { row_base - x } else { row_base + x };
                                let at = (row - upright.y) as usize * out_stride + column;
                                out[at..at + spp].copy_from_slice(pixel);
                            }
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: [Orientation; 8] = [
        Orientation::Upright,
        Orientation::MirrorX,
        Orientation::Rotate180,
        Orientation::MirrorY,
        Orientation::Transpose,
        Orientation::Rotate90,
        Orientation::Transverse,
        Orientation::Rotate270,
    ];
    const STORED: (u32, u32) = (7, 4);

    /// Where stored pixel `(x, y)` lands upright, written out per EXIF value.
    fn upright_position(value: u16, x: u32, y: u32) -> (u32, u32) {
        let (w, h) = STORED;
        match value {
            1 => (x, y),
            2 => (w - 1 - x, y),
            3 => (w - 1 - x, h - 1 - y),
            4 => (x, h - 1 - y),
            5 => (y, x),
            6 => (h - 1 - y, x),
            7 => (h - 1 - y, w - 1 - x),
            8 => (y, w - 1 - x),
            _ => unreachable!("EXIF orientation is 1-8"),
        }
    }

    #[test]
    fn from_exif_maps_out_of_range_values_to_upright() {
        for value in [0, 9, 255, u16::MAX] {
            assert_eq!(Orientation::from_exif(value), Orientation::Upright);
        }
        for (value, orientation) in (1..=8).zip(ALL) {
            assert_eq!(Orientation::from_exif(value), orientation);
            assert_eq!(orientation.exif(), value);
        }
    }

    #[test]
    fn upright_dims_swap_for_values_five_to_eight() {
        for (value, orientation) in (1..=8).zip(ALL) {
            let expected = if value >= 5 { (4, 7) } else { (7, 4) };
            assert_eq!(orientation.upright_dims(7, 4), expected, "value {value}");
        }
    }

    #[test]
    fn stored_xy_inverts_the_display_transform() {
        for (value, orientation) in (1..=8).zip(ALL) {
            for y in 0..STORED.1 {
                for x in 0..STORED.0 {
                    let (ux, uy) = upright_position(value, x, y);
                    assert_eq!(
                        orientation.stored_xy(ux, uy, STORED.0, STORED.1),
                        (x, y),
                        "value {value}"
                    );
                }
            }
        }
    }

    #[test]
    fn stored_rect_is_the_bounding_box_of_stored_xy() {
        for (value, orientation) in (1..=8).zip(ALL) {
            let (uw, uh) = orientation.upright_dims(STORED.0, STORED.1);
            let upright = Rect {
                x: 1,
                y: 2,
                width: uw - 2,
                height: uh - 3,
            };
            let (mut min, mut max) = ((u32::MAX, u32::MAX), (0, 0));
            for y in upright.y..upright.y + upright.height {
                for x in upright.x..upright.x + upright.width {
                    let (sx, sy) = orientation.stored_xy(x, y, STORED.0, STORED.1);
                    min = (min.0.min(sx), min.1.min(sy));
                    max = (max.0.max(sx), max.1.max(sy));
                }
            }
            assert_eq!(
                orientation.stored_rect(upright, STORED.0, STORED.1),
                Rect {
                    x: min.0,
                    y: min.1,
                    width: max.0 - min.0 + 1,
                    height: max.1 - min.1 + 1,
                },
                "value {value}"
            );
        }
    }

    #[test]
    fn fill_upright_reads_the_stored_rect_in_display_order() {
        let (w, h) = STORED;
        let spp = 2;
        let sample = |x: u32, y: u32, c: usize| (y * w + x) as u16 * 4 + c as u16;
        for (value, orientation) in (1..=8).zip(ALL) {
            let (uw, uh) = orientation.upright_dims(w, h);
            let upright = Rect {
                x: 1,
                y: 1,
                width: uw - 2,
                height: uh - 1,
            };
            let rect = orientation.stored_rect(upright, w, h);
            let mut stored = Vec::new();
            for y in rect.y..rect.y + rect.height {
                for x in rect.x..rect.x + rect.width {
                    stored.extend((0..spp).map(|c| sample(x, y, c)));
                }
            }
            let mut out = vec![0; (upright.width * upright.height) as usize * spp];
            orientation.fill_upright(&stored, rect, upright, STORED, spp, &mut out);
            for y in 0..h {
                for x in 0..w {
                    let (ux, uy) = upright_position(value, x, y);
                    let inside = (upright.x..upright.x + upright.width).contains(&ux)
                        && (upright.y..upright.y + upright.height).contains(&uy);
                    if inside {
                        let at =
                            (((uy - upright.y) * upright.width + ux - upright.x) as usize) * spp;
                        assert_eq!(out[at], sample(x, y, 0), "value {value} at {ux},{uy}");
                        assert_eq!(out[at + 1], sample(x, y, 1), "value {value} at {ux},{uy}");
                    }
                }
            }
        }
    }

    /// The per-pixel oracle for `fill_upright`: one `stored_xy` lookup per
    /// output pixel; `stored` holds exactly `stored_rect(upright, ..)`.
    fn fill_upright_per_pixel(
        orientation: Orientation,
        stored: &[u16],
        upright: Rect,
        stored_dims: (u32, u32),
        spp: usize,
        out: &mut [u16],
    ) {
        let source = orientation.stored_rect(upright, stored_dims.0, stored_dims.1);
        let mut pixels = out.chunks_exact_mut(spp);
        for y in upright.y..upright.y + upright.height {
            for x in upright.x..upright.x + upright.width {
                let (sx, sy) = orientation.stored_xy(x, y, stored_dims.0, stored_dims.1);
                let index = ((sy - source.y) as usize * source.width as usize
                    + (sx - source.x) as usize)
                    * spp;
                pixels
                    .next()
                    .expect("output holds the upright tile")
                    .copy_from_slice(&stored[index..index + spp]);
            }
        }
    }

    /// A `w` x `h` frame whose every sample is distinct and non-zero.
    fn frame_samples(w: u32, h: u32, spp: usize) -> Vec<u16> {
        (0..w as usize * h as usize * spp)
            .map(|i| i as u16 + 1)
            .collect()
    }

    /// The samples of `rect` out of a row-major frame of `dims`.
    fn crop(frame: &[u16], dims: (u32, u32), spp: usize, rect: Rect) -> Vec<u16> {
        let mut out = Vec::new();
        for y in rect.y..rect.y + rect.height {
            let start = (y as usize * dims.0 as usize + rect.x as usize) * spp;
            out.extend_from_slice(&frame[start..start + rect.width as usize * spp]);
        }
        out
    }

    /// Every sub-rectangle of a small frame; the whole frame, its edge rows
    /// and columns, corners and an interior rectangle of a larger one.
    fn rects(w: u32, h: u32) -> Vec<Rect> {
        let rect = |x, y, width, height| Rect {
            x,
            y,
            width,
            height,
        };
        if w * h <= 30 {
            let mut all = Vec::new();
            for y in 0..h {
                for x in 0..w {
                    for height in 1..=h - y {
                        for width in 1..=w - x {
                            all.push(rect(x, y, width, height));
                        }
                    }
                }
            }
            return all;
        }
        let mut some = vec![
            rect(0, 0, w, h),
            rect(0, 0, 1, 1),
            rect(w - 1, h - 1, 1, 1),
            rect(0, 0, w, 1),
            rect(0, h - 1, w, 1),
            rect(0, 0, 1, h),
            rect(w - 1, 0, 1, h),
        ];
        if w >= 3 && h >= 3 {
            some.push(rect(1, 1, w - 2, h - 2));
            some.push(rect(w / 3, h / 4, w - w / 3 - 1, h - h / 4 - 1));
        }
        some
    }

    #[test]
    fn fill_upright_equals_the_per_pixel_map() {
        let mut dims: Vec<(u32, u32)> = (1..=40).map(|n| (n, n)).collect();
        dims.extend([(7, 4), (4, 7), (40, 3), (3, 40), (33, 1), (1, 33), (35, 9)]);
        for orientation in ALL {
            for spp in 1..=4 {
                for &(w, h) in &dims {
                    let frame = frame_samples(w, h, spp);
                    let whole = Rect {
                        x: 0,
                        y: 0,
                        width: w,
                        height: h,
                    };
                    let (uw, uh) = orientation.upright_dims(w, h);
                    for upright in rects(uw, uh) {
                        let source = orientation.stored_rect(upright, w, h);
                        let len = (upright.width * upright.height) as usize * spp;
                        let mut want = vec![0; len];
                        let stored = crop(&frame, (w, h), spp, source);
                        fill_upright_per_pixel(
                            orientation,
                            &stored,
                            upright,
                            (w, h),
                            spp,
                            &mut want,
                        );
                        let context = format!(
                            "orientation {} spp {spp} stored {w}x{h} upright {upright:?}",
                            orientation.exif()
                        );
                        let mut got = vec![0; len];
                        orientation.fill_upright(&stored, source, upright, (w, h), spp, &mut got);
                        assert_eq!(got, want, "exact source: {context}");
                        let mut from_frame = vec![0; len];
                        orientation.fill_upright(
                            &frame,
                            whole,
                            upright,
                            (w, h),
                            spp,
                            &mut from_frame,
                        );
                        assert_eq!(from_frame, want, "whole-frame source: {context}");
                    }
                }
            }
        }
    }

    /// The stored frame cut into `piece_w` x `piece_h` pieces, row-major.
    fn pieces(w: u32, h: u32, piece_w: u32, piece_h: u32) -> Vec<Rect> {
        let mut all = Vec::new();
        for y in (0..h).step_by(piece_h as usize) {
            for x in (0..w).step_by(piece_w as usize) {
                all.push(Rect {
                    x,
                    y,
                    width: piece_w.min(w - x),
                    height: piece_h.min(h - y),
                });
            }
        }
        all
    }

    #[test]
    fn fill_upright_assembles_a_tile_from_pieces_of_the_stored_frame() {
        let (w, h, spp) = (11, 8, 3);
        let frame = frame_samples(w, h, spp);
        let whole = Rect {
            x: 0,
            y: 0,
            width: w,
            height: h,
        };
        for orientation in ALL {
            let (uw, uh) = orientation.upright_dims(w, h);
            let upright = Rect {
                x: 1,
                y: 1,
                width: uw - 2,
                height: uh - 2,
            };
            let len = (upright.width * upright.height) as usize * spp;
            let mut want = vec![0; len];
            orientation.fill_upright(&frame, whole, upright, (w, h), spp, &mut want);
            for (piece_w, piece_h) in [(w, 1), (w, 3), (5, 3)] {
                let mut got = vec![0; len];
                for piece in pieces(w, h, piece_w, piece_h) {
                    let samples = crop(&frame, (w, h), spp, piece);
                    orientation.fill_upright(&samples, piece, upright, (w, h), spp, &mut got);
                }
                assert_eq!(
                    got,
                    want,
                    "orientation {} pieces {piece_w}x{piece_h}",
                    orientation.exif()
                );
            }
        }
    }

    #[test]
    fn fill_upright_writes_nothing_for_a_piece_outside_the_tile() {
        let (w, h, spp) = (11, 8, 2);
        let frame = frame_samples(w, h, spp);
        for orientation in ALL {
            let (uw, uh) = orientation.upright_dims(w, h);
            let upright = Rect {
                x: 1,
                y: 1,
                width: uw - 2,
                height: uh - 2,
            };
            let stored = orientation.stored_rect(upright, w, h);
            let mut out = vec![7; (upright.width * upright.height) as usize * spp];
            for piece in pieces(w, h, 11, 1)
                .into_iter()
                .chain(pieces(w, h, 1, 8))
                .filter(|piece| {
                    piece.y + piece.height <= stored.y
                        || piece.y >= stored.y + stored.height
                        || piece.x + piece.width <= stored.x
                        || piece.x >= stored.x + stored.width
                })
            {
                let samples = crop(&frame, (w, h), spp, piece);
                orientation.fill_upright(&samples, piece, upright, (w, h), spp, &mut out);
            }
            assert!(
                out.iter().all(|&sample| sample == 7),
                "orientation {}",
                orientation.exif()
            );
        }
    }
}
