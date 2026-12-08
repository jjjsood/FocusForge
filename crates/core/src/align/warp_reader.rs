// SPDX-License-Identifier: GPL-3.0-only

//! [`WarpingReader`]: the [`TileReader`] decorator that warps each read by
//! a per-frame transform without touching the scheduler.

use std::num::NonZeroU32;

use serde::{Deserialize, Serialize};

use crate::algorithm::{AlgorithmError, ReadBuf, ReadReq, TileReader, derived_read};
use crate::align::warp::{warp_lattice_samples, warp_tile_samples_into};
use crate::align::{SourceFootprint, Transform};
use crate::equalize::{Equalization, UNIT_GAIN};
use crate::job::stage_cache::{transform_from_bits, transform_to_bits};
use crate::tile::{Rect, Sample, SampleFormat};
use crate::timing::{TimingCounter, measurement_scope, record_timing};

/// A stack's alignment: every frame's reference-to-frame [`Transform`] and
/// the crop rect the fuse applied, if any. `transforms` is stored as each
/// entry's `f64::to_bits()` projection, since JSON does not round-trip
/// `f64` bit-for-bit by default.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Registration {
    #[serde(with = "transform_bits")]
    pub transforms: Vec<Transform>,
    pub crop: Option<Rect>,
    /// The brightness gains the fuse applied to each frame, `None` when
    /// equalization was off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub equalization: Option<Equalization>,
}

impl Registration {
    /// Every frame's Q16 brightness gain, empty when the fuse applied none.
    pub fn gains(&self) -> &[u32] {
        self.equalization
            .as_ref()
            .map_or(&[], |e| e.gains.as_slice())
    }

    /// Frame `i`'s Q16 brightness gain, unit when the fuse applied none.
    pub fn gain(&self, i: usize) -> u32 {
        self.gains().get(i).copied().unwrap_or(UNIT_GAIN)
    }

    /// Frame `i`'s transform, [`Transform::identity`] past the end.
    pub fn transform(&self, i: usize) -> Transform {
        self.transforms
            .get(i)
            .copied()
            .unwrap_or_else(Transform::identity)
    }

    /// Every frame's transform, index == frame index, padded with
    /// [`Transform::identity`] up to `frame_count`.
    pub fn transforms(&self, frame_count: usize) -> Vec<Transform> {
        (0..frame_count).map(|i| self.transform(i)).collect()
    }

    /// The crop's top-left corner in frame coordinates, `(0, 0)` when there
    /// is no crop.
    pub fn origin(&self) -> (u32, u32) {
        self.crop.map(|r| (r.x, r.y)).unwrap_or((0, 0))
    }

    /// The composite's extent: the crop's size, or `frame` when there is no
    /// crop.
    #[cfg(feature = "test-algorithms")]
    pub fn extent(&self, frame: (u32, u32)) -> (u32, u32) {
        self.crop.map(|r| (r.width, r.height)).unwrap_or(frame)
    }
}

mod transform_bits {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    use super::{Transform, transform_from_bits, transform_to_bits};

    pub fn serialize<S: Serializer>(transforms: &[Transform], s: S) -> Result<S::Ok, S::Error> {
        let bits: Vec<[[u64; 3]; 3]> = transforms.iter().map(transform_to_bits).collect();
        bits.serialize(s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<Transform>, D::Error> {
        let bits: Vec<[[u64; 3]; 3]> = Vec::deserialize(d)?;
        Ok(bits.into_iter().map(transform_from_bits).collect())
    }
}

/// Warps every read through `inner` by a per-frame [`Transform`]
/// (reference coordinates in, `inner`'s own frame coordinates out). Index
/// `i` of `transforms` is frame `i`'s reference-to-frame transform, the
/// same convention and the same per-frame ordering
/// [`crate::align::StackAlignment::frames`] already carries.
///
/// Adds no clamping of its own: [`Transform::source_footprint`] already
/// grows by [`crate::align::KERNEL_RADIUS`] and clamps to the frame
/// (`crate::align::transform`'s module docs), returning
/// [`crate::align::SourceFootprint::Outside`] when the clamp empties the
/// interval, which the warp answers with an all-zero, all-uncovered
/// tile without reading. This decorator only ever hands `inner` an
/// already-clamped rect.
pub struct WarpingReader<'a> {
    inner: &'a dyn TileReader,
    frame: (u32, u32),
    samples_per_pixel: u32,
    /// Index == frame index.
    transforms: Vec<Transform>,
}

impl<'a> WarpingReader<'a> {
    pub fn new(
        inner: &'a dyn TileReader,
        frame: (u32, u32),
        samples_per_pixel: u32,
        transforms: Vec<Transform>,
    ) -> Self {
        WarpingReader {
            inner,
            frame,
            samples_per_pixel,
            transforms,
        }
    }
}

impl WarpingReader<'_> {
    /// A coverage [`TileReader::read`] in sample type `S`: `None` for an
    /// identity transform and for a warp that covered every pixel of `rect`,
    /// otherwise the mask the warp produced.
    fn read_coverage<S: Sample>(
        &self,
        frame: usize,
        rect: Rect,
        out: &mut [S],
    ) -> Result<Option<Vec<bool>>, AlgorithmError> {
        let _scope = measurement_scope("warp_read");
        let t = self.transform(frame)?;

        // Identity short-circuit: bit-identical to a direct read, because
        // the Catmull-Rom kernel is exactly `[0, 1, 0, 0]` at `t == 0`
        // (`crate::align::warp`'s module docs) -- proved by
        // `warping_reader_identity_matches_a_direct_read`
        // (`crates/core/tests/it/warp.rs`), not merely asserted here. This is
        // what keeps a `--no-align` run, and every reference-frame read
        // during an aligned one, bit-identical to a direct `TiffStack`
        // read.
        if *t == Transform::identity() {
            return self.inner.read(ReadReq::plain(frame, rect), S::buf(out));
        }

        let covered = warp_tile_samples_into(
            self.inner,
            frame,
            self.frame,
            self.samples_per_pixel,
            rect,
            t,
            out,
        )
        .map_err(|source| AlgorithmError::Failed {
            algorithm: "warp".to_string(),
            detail: source.to_string(),
        })?;
        record_timing(TimingCounter::WarpBytes, std::mem::size_of_val(out) as u64);
        Ok(covered)
    }

    /// An ungained [`TileReader::read`] in sample type `S`.
    fn read_warped<S: Sample>(
        &self,
        req: ReadReq,
        out: &mut [S],
    ) -> Result<Option<Vec<bool>>, AlgorithmError> {
        if req.step.get() == 1 {
            let mask = self.read_coverage(req.frame, req.rect, out)?;
            return Ok(mask.filter(|_| req.coverage));
        }
        self.read_step(req.frame, req.rect, req.step, out, |out| {
            self.inner.read(req, S::buf(out)).map(drop)
        })?;
        Ok(None)
    }

    /// A stepped read in sample type `S`: `identity` serves a unit transform
    /// from the inner reader, any other transform warps only the lattice.
    fn read_step<S: Sample>(
        &self,
        frame: usize,
        rect: Rect,
        step: NonZeroU32,
        out: &mut [S],
        identity: impl FnOnce(&mut [S]) -> Result<(), AlgorithmError>,
    ) -> Result<(), AlgorithmError> {
        let _scope = measurement_scope("warp_read");
        let t = self.transform(frame)?;
        if *t == Transform::identity() {
            return identity(out);
        }
        warp_lattice_samples(
            self.inner,
            frame,
            self.frame,
            self.samples_per_pixel,
            rect,
            step,
            t,
            out,
        )
        .map_err(|source| AlgorithmError::Failed {
            algorithm: "warp".to_string(),
            detail: source.to_string(),
        })?;
        record_timing(TimingCounter::WarpBytes, std::mem::size_of_val(out) as u64);
        Ok(())
    }

    fn transform(&self, frame: usize) -> Result<&Transform, AlgorithmError> {
        self.transforms
            .get(frame)
            .ok_or(AlgorithmError::FrameOutOfRange {
                frame,
                frame_count: self.transforms.len(),
            })
    }

    /// The `width x height` rect centred in the frame, clamped to it.
    fn centred(&self, width: u32, height: u32) -> Rect {
        let (width, height) = (width.min(self.frame.0), height.min(self.frame.1));
        Rect::new(
            (self.frame.0 - width) / 2,
            (self.frame.1 - height) / 2,
            width,
            height,
        )
    }

    /// The inner read rect of every non-identity transform whose source
    /// footprint for `dst` lies in the frame.
    fn source_reads(&self, dst: Rect) -> impl Iterator<Item = Rect> + '_ {
        self.transforms
            .iter()
            .filter(|transform| **transform != Transform::identity())
            .filter_map(
                move |transform| match transform.source_footprint(dst, self.frame) {
                    Ok(SourceFootprint::Covers { read, .. }) => Some(read),
                    _ => None,
                },
            )
    }
}

impl TileReader for WarpingReader<'_> {
    fn sample_format(&self) -> SampleFormat {
        self.inner.sample_format()
    }

    /// The inner reader's own scratch, or for a non-identity transform the
    /// source buffer over the footprint of a centred rect this size at the
    /// inner reader's sample width, one coverage byte per destination pixel
    /// and the inner scratch at that footprint. The warp writes into the
    /// caller's buffer, so the warped samples are not counted.
    fn read_scratch_bytes(&self, width: u32, height: u32) -> u64 {
        let sample_bytes = u64::from(self.samples_per_pixel) * self.inner.sample_format().bytes();
        let dst = self.centred(width, height);
        let mask = u64::from(dst.width) * u64::from(dst.height);
        let mut largest = self.inner.read_scratch_bytes(dst.width, dst.height);
        for read in self.source_reads(dst) {
            let pixels = u64::from(read.width) * u64::from(read.height);
            let inner = self.inner.read_scratch_bytes(read.width, read.height);
            largest = largest.max(pixels * sample_bytes + mask + inner);
        }
        largest
    }

    /// The inner reader's working set over the rect, or over the widest
    /// source footprint a non-identity transform reads for a centred rect
    /// this size.
    fn read_page_cache_bytes(&self, width: u32, height: u32) -> u64 {
        let dst = self.centred(width, height);
        self.source_reads(dst)
            .map(|read| self.inner.read_page_cache_bytes(read.width, read.height))
            .fold(
                self.inner.read_page_cache_bytes(dst.width, dst.height),
                u64::max,
            )
    }

    fn read_plain(&self, frame: usize, rect: Rect, out: &mut [u16]) -> Result<(), AlgorithmError> {
        self.read_coverage(frame, rect, out).map(drop)
    }

    fn read_plain_f32(
        &self,
        frame: usize,
        rect: Rect,
        out: &mut [f32],
    ) -> Result<(), AlgorithmError> {
        self.read_coverage(frame, rect, out).map(drop)
    }

    /// A stepped read takes the sampled lattice's source footprint once per
    /// band of rows and warps only the lattice points, instead of one
    /// full-width warped row per sampled row; under the identity transform it
    /// is the inner reader's own stepped read. Gained requests are
    /// [`derived_read`]'s.
    fn read(&self, req: ReadReq, out: ReadBuf<'_>) -> Result<Option<Vec<bool>>, AlgorithmError> {
        req.check()?;
        if req.gain.is_some() {
            return derived_read(self, req, out);
        }
        match out {
            ReadBuf::U16(out) => self.read_warped(req, out),
            ReadBuf::F32(out) => {
                let samples_per_pixel = self.samples_per_pixel;
                self.read_warped(
                    ReadReq {
                        samples_per_pixel,
                        ..req
                    },
                    out,
                )
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A reader serving only `f32`: a step edge from 0 to 100000 at column 6.
    struct Edge;

    impl TileReader for Edge {
        fn sample_format(&self) -> SampleFormat {
            SampleFormat::F32
        }

        fn read_plain(&self, _: usize, _: Rect, _: &mut [u16]) -> Result<(), AlgorithmError> {
            Err(AlgorithmError::Failed {
                algorithm: "edge".to_string(),
                detail: "serves f32 only".to_string(),
            })
        }

        fn read_plain_f32(
            &self,
            _: usize,
            rect: Rect,
            out: &mut [f32],
        ) -> Result<(), AlgorithmError> {
            for (i, sample) in out.iter_mut().enumerate() {
                let x = rect.x + (i % rect.width as usize) as u32;
                *sample = if x < 6 { 0.0 } else { 100_000.0 };
            }
            Ok(())
        }
    }

    struct Plain;

    impl TileReader for Plain {
        fn read_plain(&self, _: usize, _: Rect, _: &mut [u16]) -> Result<(), AlgorithmError> {
            Ok(())
        }
    }

    #[test]
    fn f32_warp_reader_passes_headroom_and_the_inner_format_through() {
        let shifted = Transform::similarity(1.0, 0.0, 0.5, 0.0);
        let reader = WarpingReader::new(&Edge, (13, 9), 1, vec![Transform::identity(), shifted]);
        assert_eq!(reader.sample_format(), SampleFormat::F32);
        let rect = Rect::new(0, 0, 13, 9);
        let mut straight = vec![0.0f32; 13 * 9];
        reader
            .read(ReadReq::plain(0, rect), ReadBuf::F32(&mut straight))
            .unwrap();
        assert_eq!(straight[5], 0.0);
        assert_eq!(straight[6], 100_000.0);
        let mut warped = vec![0.0f32; 13 * 9];
        let coverage = reader
            .read(ReadReq::plain(1, rect).covered(), ReadBuf::F32(&mut warped))
            .unwrap()
            .expect("the last column is past the frame");
        assert!((warped[6] - 106_250.0).abs() < 1.0, "{}", warped[6]);
        assert!(warped[4] < 0.0);
        assert!(!coverage[12]);
    }

    #[test]
    fn f32_warp_reader_scratch_counts_four_byte_samples() {
        let shifted = Transform::similarity(1.0, 0.0, 0.5, 0.0);
        let f32_reader = WarpingReader::new(&Edge, (13, 9), 1, vec![shifted]);
        let narrow = WarpingReader::new(&Plain, (13, 9), 1, vec![shifted]);
        let wide_bytes = f32_reader.read_scratch_bytes(13, 9);
        let narrow_bytes = narrow.read_scratch_bytes(13, 9);
        assert!(wide_bytes > narrow_bytes, "{wide_bytes} vs {narrow_bytes}");
    }
}
