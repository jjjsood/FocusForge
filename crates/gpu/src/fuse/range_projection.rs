// SPDX-License-Identifier: GPL-3.0-only

//! The GPU twin of `focusforge_core::fuse::range_projection::SmoothedRange`:
//! [`Correction::fold`], or [`Correction::fold_u16`] for a packed frame, folds
//! each frame's smoothed luma into a per-pixel range, and [`Correction::apply`]
//! brings the composite back into it. Kernels: `range_projection.wgsl`.

use focusforge_core::algorithm::AlgorithmError;
use focusforge_core::fuse::range_projection::smoothing_weights;
use focusforge_core::timing::{TimingCounter, gpu_tile_stage};

use super::{FusionPipelines, GpuPlane, TileBatch, upload_mask};
use crate::pipeline::{Pipeline, entry, words_to_bytes};
use crate::transfer::{create_storage_buffer, upload_f32};

/// Bytes per pixel of each of the three buffers: two `f32`.
const PAIR_BYTES: u64 = 8;

/// The device buffers of one tile's correction: per pixel the smoothing's
/// `(value, coverage)` pair, the pair's column sums and the folded `(lo, hi)`,
/// and the window's weights.
pub(crate) struct Correction {
    pair: wgpu::Buffer,
    sums: wgpu::Buffer,
    range: wgpu::Buffer,
    weights: wgpu::Buffer,
    reach: u32,
    width: u32,
    height: u32,
}

/// The per-pixel mask of a frame, or a placeholder word when it covers all.
fn coverage(batch: &mut TileBatch, covered: Option<&[bool]>) -> wgpu::Buffer {
    match covered {
        Some(covered) => batch.retain(upload_mask(batch.device(), batch.queue(), covered)),
        None => batch.scratch(4, "focusforge-gpu-range-no-coverage"),
    }
}

impl Correction {
    /// The buffers of a `width x height` tile smoothed at `radius`.
    pub(crate) fn new(
        batch: &TileBatch,
        (width, height): (u32, u32),
        radius: u32,
    ) -> Result<Self, AlgorithmError> {
        let bytes = u64::from(width) * u64::from(height) * PAIR_BYTES;
        let buffer = |label| create_storage_buffer(batch.device(), bytes, label);
        let weights = smoothing_weights(radius);
        Ok(Self {
            pair: buffer("focusforge-gpu-range-pair"),
            sums: buffer("focusforge-gpu-range-sums"),
            range: buffer("focusforge-gpu-range"),
            reach: weights.len() as u32 / 2,
            weights: upload_f32(batch.device(), batch.queue(), &weights)?,
            width,
            height,
        })
    }

    /// Records one kernel over every pixel of the tile, its uniform block
    /// `(pixels, width, a, b)` bound after `buffers`.
    fn record(
        &self,
        batch: &mut TileBatch,
        pipeline: &Pipeline,
        buffers: &[(u32, &wgpu::Buffer)],
        (a, b): (u32, u32),
        label: &str,
    ) {
        let pixels = self.width * self.height;
        let params = batch.params(&words_to_bytes(&[pixels, self.width, a, b]));
        let entries: Vec<_> = buffers
            .iter()
            .map(|&(binding, buffer)| entry(binding, buffer))
            .chain([entry(
                buffers.last().expect("every kernel binds a buffer").0 + 1,
                &params,
            )])
            .collect();
        batch.record(pipeline, &entries, pixels, label);
    }

    /// Replaces the pair's first part by its Gaussian mean over the covered
    /// pixels.
    fn smooth(&self, batch: &mut TileBatch, pipelines: &FusionPipelines) {
        let device = batch.device();
        for (pipeline, src, dst, label) in [
            (
                pipelines.range_smooth_rows(device),
                &self.pair,
                &self.sums,
                "focusforge-gpu-range-smooth-rows",
            ),
            (
                pipelines.range_smooth_cols(device),
                &self.sums,
                &self.pair,
                "focusforge-gpu-range-smooth-cols",
            ),
        ] {
            let buffers = [(0, src), (1, &self.weights), (2, dst)];
            self.record(batch, pipeline, &buffers, (self.reach, 0), label);
        }
    }

    /// Smooths the luma the pair holds and folds it into the range.
    fn fold_pair(
        &self,
        batch: &mut TileBatch,
        pipelines: &FusionPipelines,
        cover: &wgpu::Buffer,
        has_cover: bool,
        frame: u32,
    ) {
        self.smooth(batch, pipelines);
        let pipeline = pipelines.range_fold(batch.device());
        let buffers = [(0, &self.pair), (1, cover), (2, &self.range)];
        let args = (u32::from(has_cover), u32::from(frame > 0));
        self.record(batch, pipeline, &buffers, args, "focusforge-gpu-range-fold");
    }

    /// Folds frame `frame`'s base plane into the range; a pixel outside
    /// `covered` is not read. The frames are folded in order, from frame 0.
    pub(crate) fn fold(
        &self,
        batch: &mut TileBatch,
        pipelines: &FusionPipelines,
        plane: &GpuPlane,
        covered: Option<&[bool]>,
        frame: u32,
    ) {
        let cover = coverage(batch, covered);
        let pipeline = pipelines.range_luma(batch.device());
        let buffers = [(0, &plane.buffer), (1, &cover), (2, &self.pair)];
        let args = (u32::from(covered.is_some()), plane.spp);
        self.record(batch, pipeline, &buffers, args, "focusforge-gpu-range-luma");
        self.fold_pair(batch, pipelines, &cover, covered.is_some(), frame);
    }

    /// Converts the packed `u16` frame `frame` of `spp` samples into a plane,
    /// as `plane_from_packed` does, and folds the plane's luma into the range;
    /// [`fold`](Self::fold)'s rules for `covered` apply to the fold only, every
    /// pixel is converted.
    pub(crate) fn fold_u16(
        &self,
        batch: &mut TileBatch,
        pipelines: &FusionPipelines,
        packed: &wgpu::Buffer,
        covered: Option<&[bool]>,
        frame: u32,
        spp: u32,
    ) -> GpuPlane {
        let _stage = gpu_tile_stage(TimingCounter::GpuTilePyramidNs);
        let buffer = batch.scratch(
            u64::from(self.width * self.height) * 4 * u64::from(spp),
            "focusforge-gpu-range-luma-u16-plane",
        );
        let cover = coverage(batch, covered);
        let pipeline = pipelines.range_luma_u16(batch.device());
        let buffers = [(0, packed), (1, &cover), (2, &buffer), (3, &self.pair)];
        let args = (u32::from(covered.is_some()), spp);
        self.record(
            batch,
            pipeline,
            &buffers,
            args,
            "focusforge-gpu-range-luma-u16",
        );
        self.fold_pair(batch, pipelines, &cover, covered.is_some(), frame);
        GpuPlane {
            buffer,
            width: self.width,
            height: self.height,
            spp,
        }
    }

    /// Corrects the collapsed `composite` of `spp` samples per pixel in place.
    /// `narrows` takes its samples through the `u16` quantization first.
    pub(crate) fn apply(
        &self,
        batch: &mut TileBatch,
        pipelines: &FusionPipelines,
        composite: &wgpu::Buffer,
        narrows: bool,
        spp: u32,
    ) {
        let args = (u32::from(narrows), spp);
        let pipeline = pipelines.range_composite_luma(batch.device());
        let buffers = [(0, composite), (1, &self.range), (2, &self.pair)];
        let label = "focusforge-gpu-range-composite-luma";
        self.record(batch, pipeline, &buffers, args, label);
        self.smooth(batch, pipelines);
        let pipeline = pipelines.range_apply(batch.device());
        let buffers = [(0, &self.pair), (1, &self.range), (2, composite)];
        self.record(
            batch,
            pipeline,
            &buffers,
            args,
            "focusforge-gpu-range-apply",
        );
    }
}

/// The range and the corrected composite of [`run_stages`], read back.
#[cfg(feature = "gpu-tests")]
pub struct Stages {
    /// Per pixel, the folded `(lo, hi)`; `lo > hi` where no frame covers it.
    pub bounds: Vec<(f32, f32)>,
    /// The corrected composite.
    pub composite: Vec<f32>,
}

/// Runs the correction's kernels on a `composite` of 1 to 4 samples per pixel
/// over `frames` (each as long as the composite, `coverage[i]` the optional
/// coverage of frame `i`) at `radius`, `narrows` as for a `u16` composite, and
/// reads the range and the composite back.
#[cfg(feature = "gpu-tests")]
#[allow(clippy::too_many_arguments)]
pub fn run_stages(
    shared: &crate::device::SharedDevice,
    pipelines: &FusionPipelines,
    composite: &[f32],
    frames: &[Vec<f32>],
    coverage: &[Option<Vec<bool>>],
    (width, height): (u32, u32),
    radius: u32,
    narrows: bool,
) -> Result<Stages, AlgorithmError> {
    use crate::transfer::download_f32;

    let (device, queue) = (shared.device(), shared.queue());
    let spp = composite.len() as u32 / (width * height);
    let mut batch = TileBatch::new(device, queue);
    let correction = Correction::new(&batch, (width, height), radius)?;
    for (f, samples) in frames.iter().enumerate() {
        let plane = super::plane_from_f32(upload_f32(device, queue, samples)?, width, height, spp);
        let covered = coverage.get(f).and_then(|c| c.as_deref());
        correction.fold(&mut batch, pipelines, &plane, covered, f as u32);
    }
    let composite_buffer = upload_f32(device, queue, composite)?;
    correction.apply(&mut batch, pipelines, &composite_buffer, narrows, spp);
    batch.submit();
    Ok(Stages {
        bounds: correction.read_bounds(shared)?,
        composite: download_f32(device, queue, &composite_buffer, composite.len())?,
    })
}

#[cfg(feature = "gpu-tests")]
impl Correction {
    fn read_bounds(
        &self,
        shared: &crate::device::SharedDevice,
    ) -> Result<Vec<(f32, f32)>, crate::device::GpuError> {
        let len = (self.width * self.height) as usize * 2;
        let words =
            crate::transfer::download_f32(shared.device(), shared.queue(), &self.range, len)?;
        Ok(words.chunks_exact(2).map(|e| (e[0], e[1])).collect())
    }
}

/// The planes and folded range of [`run_fold_u16`].
#[cfg(feature = "gpu-tests")]
pub struct FoldedU16 {
    /// Per frame, the `f32` plane the first pass produced.
    pub planes: Vec<Vec<f32>>,
    /// As in [`Stages::bounds`].
    pub bounds: Vec<(f32, f32)>,
}

/// Folds `u16` `frames` (each `width * height * spp` samples, `coverage[i]` the
/// optional coverage of frame `i`) at `radius` and reads back each frame's plane
/// and the range: through [`Correction::fold_u16`] when `fused`, else through
/// `plane_from_packed` and [`Correction::fold`].
#[cfg(feature = "gpu-tests")]
#[allow(clippy::too_many_arguments)]
pub fn run_fold_u16(
    shared: &crate::device::SharedDevice,
    pipelines: &FusionPipelines,
    frames: &[Vec<u16>],
    coverage: &[Option<Vec<bool>>],
    (width, height): (u32, u32),
    spp: u32,
    radius: u32,
    fused: bool,
) -> Result<FoldedU16, AlgorithmError> {
    use crate::transfer::{download_f32, upload_samples};

    let (device, queue) = (shared.device(), shared.queue());
    let mut batch = TileBatch::new(device, queue);
    let correction = Correction::new(&batch, (width, height), radius)?;
    let mut planes = Vec::with_capacity(frames.len());
    for (f, samples) in frames.iter().enumerate() {
        let covered = coverage.get(f).and_then(|c| c.as_deref());
        let packed = upload_samples(device, queue, samples, "focusforge-gpu-test-frame")?;
        let plane = if fused {
            correction.fold_u16(&mut batch, pipelines, &packed, covered, f as u32, spp)
        } else {
            let plane =
                super::plane_from_packed(&mut batch, pipelines, &packed, width, height, spp);
            correction.fold(&mut batch, pipelines, &plane, covered, f as u32);
            plane
        };
        batch.submit();
        planes.push(download_f32(device, queue, &plane.buffer, samples.len())?);
    }
    Ok(FoldedU16 {
        planes,
        bounds: correction.read_bounds(shared)?,
    })
}
