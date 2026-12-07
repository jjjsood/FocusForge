// SPDX-License-Identifier: GPL-3.0-only

//! An in-memory [`TileReader`] over whole frames held as flat sample buffers.

use std::path::PathBuf;

use crate::algorithm::{AlgorithmError, TileReader};
use crate::io::{FrameError, TiffError};
use crate::tile::{Rect, SampleFormat};

/// Same-sized frames in memory, one chunky row-major buffer per frame of
/// `width * height * spp` samples. A read honours the contracts of
/// [`crate::io::TiffStack::read_tile_into`]: a frame past the last one is
/// [`AlgorithmError::FrameOutOfRange`], an empty or out-of-frame rect is
/// [`TiffError::OutOfBounds`] and an `out` of the wrong length is
/// [`TiffError::BufferSize`]. A successful read allocates nothing.
///
/// `MemStack<u16>` serves `u16` samples natively; `MemStack<f32>` serves `f32`
/// samples on the 16-bit scale and narrows with `as u16` on a `u16` read.
pub struct MemStack<S> {
    pub width: u32,
    pub height: u32,
    pub spp: u32,
    pub frames: Vec<Vec<S>>,
}

impl<S: Copy> MemStack<S> {
    /// # Panics
    ///
    /// Panics when a frame is not `width * height * spp` samples long.
    pub fn new(width: u32, height: u32, spp: u32, frames: Vec<Vec<S>>) -> Self {
        let len = width as usize * height as usize * spp as usize;
        for (i, frame) in frames.iter().enumerate() {
            assert_eq!(
                frame.len(),
                len,
                "frame {i} must hold width * height * spp samples"
            );
        }
        Self {
            width,
            height,
            spp,
            frames,
        }
    }

    fn copy_rect<T>(
        &self,
        frame: usize,
        rect: Rect,
        out: &mut [T],
        convert: impl Fn(S) -> T,
    ) -> Result<(), AlgorithmError> {
        let Some(src) = self.frames.get(frame) else {
            return Err(AlgorithmError::FrameOutOfRange {
                frame,
                frame_count: self.frames.len(),
            });
        };
        let fits = |origin: u32, extent: u32, limit: u32| {
            extent > 0 && origin.checked_add(extent).is_some_and(|end| end <= limit)
        };
        if !fits(rect.x, rect.width, self.width) || !fits(rect.y, rect.height, self.height) {
            return Err(AlgorithmError::Frame(FrameError::Tiff(
                TiffError::OutOfBounds {
                    path: PathBuf::from("<memory>"),
                    requested: rect,
                    frame: (self.width, self.height),
                },
            )));
        }
        let spp = self.spp as usize;
        let expected = rect.width as usize * rect.height as usize * spp;
        if out.len() != expected {
            return Err(AlgorithmError::Frame(FrameError::Tiff(
                TiffError::BufferSize {
                    expected,
                    got: out.len(),
                },
            )));
        }
        let row_len = rect.width as usize * spp;
        for (j, line) in out.chunks_exact_mut(row_len).enumerate() {
            let from = ((rect.y as usize + j) * self.width as usize + rect.x as usize) * spp;
            for (o, &v) in line.iter_mut().zip(&src[from..from + row_len]) {
                *o = convert(v);
            }
        }
        Ok(())
    }
}

impl TileReader for MemStack<u16> {
    fn read_plain(&self, frame: usize, rect: Rect, out: &mut [u16]) -> Result<(), AlgorithmError> {
        self.copy_rect(frame, rect, out, |v| v)
    }
}

impl TileReader for MemStack<f32> {
    fn read_plain(&self, frame: usize, rect: Rect, out: &mut [u16]) -> Result<(), AlgorithmError> {
        self.copy_rect(frame, rect, out, |v| v as u16)
    }

    fn read_plain_f32(
        &self,
        frame: usize,
        rect: Rect,
        out: &mut [f32],
    ) -> Result<(), AlgorithmError> {
        self.copy_rect(frame, rect, out, |v| v)
    }

    fn sample_format(&self) -> SampleFormat {
        SampleFormat::F32
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::algorithm::{ReadBuf, ReadReq};

    /// Unique value of frame `f` at pixel (x, y), channel `c`, in a 5 x 4 stack
    /// with `spp` samples per pixel.
    fn sample(f: usize, x: u32, y: u32, c: u32, spp: u32) -> u16 {
        (f as u32 * 1000 + (y * 5 + x) * spp + c) as u16
    }

    fn frames_u16(count: usize, spp: u32) -> Vec<Vec<u16>> {
        (0..count)
            .map(|f| {
                (0..4)
                    .flat_map(|y| (0..5).map(move |x| (x, y)))
                    .flat_map(|(x, y)| (0..spp).map(move |c| sample(f, x, y, c, spp)))
                    .collect()
            })
            .collect()
    }

    fn expected(f: usize, rect: Rect, spp: u32) -> Vec<u16> {
        (rect.y..rect.y + rect.height)
            .flat_map(|y| (rect.x..rect.x + rect.width).map(move |x| (x, y)))
            .flat_map(|(x, y)| (0..spp).map(move |c| sample(f, x, y, c, spp)))
            .collect()
    }

    #[test]
    fn mem_stack_u16_returns_an_off_origin_rect_at_one_and_three_samples_per_pixel() {
        for spp in [1, 3] {
            let stack = MemStack::new(5, 4, spp, frames_u16(2, spp));
            let rect = Rect::new(2, 1, 3, 2);
            let mut out = vec![0u16; 3 * 2 * spp as usize];
            stack
                .read(ReadReq::plain(1, rect), ReadBuf::U16(&mut out))
                .unwrap();
            assert_eq!(out, expected(1, rect, spp), "spp {spp}");
        }
    }

    #[test]
    fn mem_stack_f32_returns_an_off_origin_rect_in_both_sample_types() {
        for spp in [1, 3] {
            let frames: Vec<Vec<f32>> = frames_u16(2, spp)
                .into_iter()
                .map(|f| f.into_iter().map(|v| f32::from(v) + 0.5).collect())
                .collect();
            let stack = MemStack::new(5, 4, spp, frames);
            let rect = Rect::new(1, 2, 4, 2);
            let n = 4 * 2 * spp as usize;

            let mut wide = vec![0.0f32; n];
            stack
                .read(ReadReq::plain(0, rect), ReadBuf::F32(&mut wide))
                .unwrap();
            let want: Vec<f32> = expected(0, rect, spp)
                .into_iter()
                .map(|v| f32::from(v) + 0.5)
                .collect();
            assert_eq!(wide, want, "f32 read, spp {spp}");

            let mut narrow = vec![0u16; n];
            stack
                .read(ReadReq::plain(0, rect), ReadBuf::U16(&mut narrow))
                .unwrap();
            assert_eq!(narrow, expected(0, rect, spp), "u16 read, spp {spp}");
            assert_eq!(stack.sample_format(), SampleFormat::F32);
        }
    }

    #[test]
    fn mem_stack_f32_narrows_out_of_range_samples_like_an_as_cast() {
        let stack = MemStack::new(2, 1, 1, vec![vec![70_000.0f32, -5.0]]);
        let mut out = [1u16; 2];
        stack
            .read(
                ReadReq::plain(0, Rect::new(0, 0, 2, 1)),
                ReadBuf::U16(&mut out),
            )
            .unwrap();
        assert_eq!(out, [65_535, 0]);
    }

    #[test]
    fn mem_stack_rejects_out_of_range_reads() {
        let stack = MemStack::new(5, 4, 1, frames_u16(2, 1));
        let mut out = vec![0u16; 1];
        let one = Rect::new(0, 0, 1, 1);

        let err = stack
            .read(ReadReq::plain(2, one), ReadBuf::U16(&mut out))
            .unwrap_err();
        assert!(
            matches!(
                err,
                AlgorithmError::FrameOutOfRange {
                    frame: 2,
                    frame_count: 2
                }
            ),
            "{err:?}"
        );

        for rect in [
            Rect::new(4, 0, 2, 1),
            Rect::new(0, 3, 1, 2),
            Rect::new(0, 0, 0, 1),
        ] {
            let mut out = vec![0u16; (rect.width * rect.height) as usize];
            let err = stack
                .read(ReadReq::plain(0, rect), ReadBuf::U16(&mut out))
                .unwrap_err();
            assert!(
                matches!(
                    err,
                    AlgorithmError::Frame(FrameError::Tiff(TiffError::OutOfBounds { .. }))
                ),
                "{rect:?}: {err:?}"
            );
        }

        let mut short = vec![0u16; 5];
        let err = stack
            .read(
                ReadReq::plain(0, Rect::new(0, 0, 3, 2)),
                ReadBuf::U16(&mut short),
            )
            .unwrap_err();
        assert!(
            matches!(
                err,
                AlgorithmError::Frame(FrameError::Tiff(TiffError::BufferSize {
                    expected: 6,
                    got: 5
                }))
            ),
            "{err:?}"
        );
    }

    #[test]
    #[should_panic(expected = "frame 1 must hold")]
    fn mem_stack_new_rejects_a_frame_of_the_wrong_length() {
        let _ = MemStack::new(2, 2, 1, vec![vec![0u16; 4], vec![0u16; 3]]);
    }
}
