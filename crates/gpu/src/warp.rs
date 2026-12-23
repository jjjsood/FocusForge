// SPDX-License-Identifier: GPL-3.0-only

//! The tile warp in WGSL: the GPU twin of
//! `focusforge_core::align::warp::{warp_from_tile, warp_tile}`. The host
//! (`crate::warp_coords`) decides coverage in `f64`, as `crates/core` does,
//! and refuses a too-small source tile before any dispatch is recorded; for an
//! affine transform the kernel derives each source position from a record per
//! destination row, otherwise the host maps every pixel. This module uploads,
//! dispatches the bicubic kernel and reads the result back.

use std::sync::OnceLock;

use focusforge_core::algorithm::{ReadBuf, ReadReq, TileReader};
use focusforge_core::align::warp::WarpedTile;
use focusforge_core::align::{AlignError, SourceFootprint, Transform};
use focusforge_core::tile::{Rect, SampleFormat, Tile};
use focusforge_core::timing::{TimingCounter, gpu_tile_stage, record_timing};

use crate::device::SharedDevice;
use crate::fuse::TileBatch;
use crate::pack::{packed_len, unpack_samples};
use crate::pipeline::{
    Pipeline, build_pipeline, entry, storage_entry, uniform_entry, words_to_bytes,
};
use crate::transfer::{download_buffer, download_f32, upload_f32, upload_tile};
use crate::warp_coords::{COORD_BYTES, ColumnStep, ROW_BYTES, map_coords, map_rows};

/// The bicubic warp kernels' pipelines, one per [`SampleFormat`], each built
/// on first use: 3 storage + 1 uniform binding. At a 512x512x3 destination
/// the coordinate buffer is 12,288 bytes for an affine transform (24 per row)
/// and 3,145,728 otherwise (12 per pixel), the packed destination 1,572,864
/// bytes, and the dispatch 6,144 workgroups, all within
/// `crate::limits::required_limits`.
#[derive(Default)]
pub struct WarpPipelines {
    bicubic: OnceLock<Pipeline>,
    bicubic_f32: OnceLock<Pipeline>,
}

impl WarpPipelines {
    pub fn new() -> Self {
        Self::default()
    }

    fn bicubic(&self, device: &wgpu::Device, format: SampleFormat) -> &Pipeline {
        let (cell, label, entry) = match format {
            SampleFormat::U16 => (&self.bicubic, "focusforge-gpu-warp-bicubic", "main"),
            SampleFormat::F32 => (
                &self.bicubic_f32,
                "focusforge-gpu-warp-bicubic-f32",
                "main_f32",
            ),
        };
        cell.get_or_init(|| {
            build_pipeline(
                device,
                concat!(
                    include_str!("prelude.wgsl"),
                    include_str!("warp_bicubic.wgsl")
                ),
                label,
                entry,
                &[
                    storage_entry(0, true),
                    storage_entry(1, true),
                    storage_entry(2, false),
                    uniform_entry(3),
                ],
            )
        })
    }
}

/// The invocation count and destination byte length of a warp of
/// `sample_count` samples: one invocation per packed word on `u16`, one per
/// sample on `f32`.
fn dst_layout(format: SampleFormat, sample_count: usize) -> (u32, u64) {
    match format {
        SampleFormat::U16 => {
            let words = packed_len(sample_count) / 4;
            (words as u32, words as u64 * 4)
        }
        SampleFormat::F32 => (sample_count as u32, sample_count as u64 * 4),
    }
}

/// The kernel's `Params`; `step` selects the per-row coordinate layout.
fn params_bytes(
    word_count: u32,
    sample_count: u32,
    dst_width: u32,
    src: &Rect,
    spp: u32,
    step: Option<ColumnStep>,
) -> Vec<u8> {
    let per_row = u32::from(step.is_some());
    let step = step.unwrap_or_default();
    words_to_bytes(&[
        word_count,
        sample_count,
        dst_width,
        src.width,
        src.height,
        spp,
        per_row,
        step.whole[0] as u32,
        step.whole[1] as u32,
        step.frac[0],
        step.frac[1],
        u32::from(step.low[0]) | u32::from(step.low[1]) << 16,
    ])
}

/// Warps `dst` out of `src` (whose own `rect` is in the same absolute
/// `frame`-pixel coordinate space) through `t`, entirely on the GPU -- the
/// twin of `focusforge_core::align::warp::warp_from_tile`. The host-side
/// pass ([`map_rows`] or [`map_coords`]) runs first and can return
/// [`AlignError::SourceTileTooSmall`] before any dispatch is recorded;
/// `covered` in the returned [`WarpedTile`] is the host's own choice, never a
/// GPU readback.
pub fn warp_from_tile_gpu(
    shared: &SharedDevice,
    pipelines: &WarpPipelines,
    src: &Tile,
    frame: (u32, u32),
    dst: Rect,
    t: &Transform,
) -> Result<WarpedTile, AlignError> {
    let sample_count = dst.width as usize * dst.height as usize * src.samples_per_pixel as usize;
    let src_buffer = upload_tile(shared.device(), shared.queue(), src)?;
    let mut batch = TileBatch::new(shared.device(), shared.queue());
    let (dst_buffer, covered) = warp_dispatch(
        &mut batch,
        pipelines,
        src.rect,
        src.samples_per_pixel,
        &src_buffer,
        SampleFormat::U16,
        frame,
        dst,
        dst,
        t,
    )?;
    batch.submit();

    let (_, byte_len) = dst_layout(SampleFormat::U16, sample_count);
    let bytes = download_buffer(shared.device(), shared.queue(), &dst_buffer, byte_len)?;
    let samples = unpack_samples(&bytes, sample_count);

    Ok(WarpedTile {
        tile: Tile {
            rect: dst,
            samples_per_pixel: src.samples_per_pixel,
            samples,
        },
        covered,
    })
}

/// The dispatch half of [`warp_from_tile_gpu`], split off so the fused
/// pipeline can keep the destination buffer resident on the GPU across the
/// warp -> fusion boundary instead of reading it back here. `src_buffer`
/// holds the samples of `src_rect` in `format` (packed `u16`s, or `f32`s).
/// Returns the destination buffer **unread** in the same format plus the
/// host's own coverage choice (never re-derived from a GPU readback).
///
/// Only `cone`, a rect inside `dst`, is warped: the ring around it is zero
/// and covered, and `src_rect` need hold the cone's taps only.
#[allow(clippy::too_many_arguments)]
pub(crate) fn warp_dispatch(
    batch: &mut TileBatch,
    pipelines: &WarpPipelines,
    src_rect: Rect,
    spp: u32,
    src_buffer: &wgpu::Buffer,
    format: SampleFormat,
    frame: (u32, u32),
    dst: Rect,
    cone: Rect,
    t: &Transform,
) -> Result<(wgpu::Buffer, Vec<bool>), AlignError> {
    let _stage = gpu_tile_stage(TimingCounter::GpuTileWarpNs);

    let device = batch.device();
    let queue = batch.queue();
    let pixel_count = dst.width as usize * dst.height as usize;
    let sample_count = pixel_count * spp as usize;
    let (invocations, dst_bytes) = dst_layout(format, sample_count);

    // A bottom row `[0, 0, c]` makes both source coordinates linear along a
    // destination row.
    let affine = t.m[2][0] == 0.0 && t.m[2][1] == 0.0;
    let row_len = if affine {
        ROW_BYTES
    } else {
        dst.width as usize * COORD_BYTES
    };
    let coords_len = (row_len * dst.height as usize) as u64;
    // The coordinates stream into the pooled buffer row by row. A refusal
    // part-way leaves the buffer half written, which nothing reads: the batch
    // has recorded nothing for this frame yet.
    let coords_buffer = batch.scratch(coords_len, "focusforge-gpu-warp-coords");
    let (covered, step) = if let Some(size) = wgpu::BufferSize::new(coords_len) {
        let mut view = {
            let _stage = gpu_tile_stage(TimingCounter::GpuTileUploadNs);
            #[cfg(feature = "gpu-tests")]
            crate::harness::forced_upload_loss();
            queue
                .write_buffer_with(&coords_buffer, 0, size)
                .ok_or_else(|| AlignError::Backend {
                    detail: format!("the device refused a {coords_len} B staging buffer"),
                })?
        };
        let write_row = |row: usize, bytes: &[u8]| {
            view.slice(row * row_len..(row + 1) * row_len)
                .copy_from_slice(bytes);
        };
        let mapped = if affine {
            let (step, covered) = map_rows(src_rect, frame, dst, cone, t, write_row)?;
            (covered, Some(step))
        } else {
            (map_coords(src_rect, frame, dst, cone, t, write_row)?, None)
        };
        record_timing(TimingCounter::UploadBytes, coords_len);
        mapped
    } else {
        (Vec::new(), None)
    };
    let dst_buffer = batch.scratch(dst_bytes, "focusforge-gpu-warp-dst");

    let params = params_bytes(
        invocations,
        sample_count as u32,
        dst.width,
        &src_rect,
        spp,
        step,
    );
    let params_buffer = batch.uniform(&params, "focusforge-gpu-warp-params");

    let pipeline = pipelines.bicubic(device, format);
    let entries = [
        entry(0, src_buffer),
        entry(1, &coords_buffer),
        entry(2, &dst_buffer),
        entry(3, &params_buffer),
    ];
    batch.record(pipeline, &entries, invocations, "focusforge-gpu-warp-pass");

    Ok((dst_buffer, covered))
}

/// Warps destination tile `dst` of `frame_index` (a `frame`-sized frame)
/// through `t`, reading only [`Transform::source_footprint`]'s reported
/// rectangle -- the twin of
/// `focusforge_core::align::warp::warp_tile`. On
/// [`SourceFootprint::Outside`], returns an all-uncovered, all-zero
/// [`WarpedTile`] with no read and no dispatch.
#[allow(clippy::too_many_arguments)]
pub fn warp_tile_gpu(
    shared: &SharedDevice,
    pipelines: &WarpPipelines,
    reader: &dyn TileReader,
    frame_index: usize,
    frame: (u32, u32),
    samples_per_pixel: u32,
    dst: Rect,
    t: &Transform,
) -> Result<WarpedTile, AlignError> {
    let sample_count = dst.width as usize * dst.height as usize * samples_per_pixel as usize;
    let mut batch = TileBatch::new(shared.device(), shared.queue());
    let (dst_buffer, covered) = warp_tile_dispatch(
        &mut batch,
        pipelines,
        reader,
        SampleFormat::U16,
        frame_index,
        frame,
        samples_per_pixel,
        dst,
        dst,
        t,
    )?;
    batch.submit();

    let (_, byte_len) = dst_layout(SampleFormat::U16, sample_count);
    let bytes = download_buffer(shared.device(), shared.queue(), &dst_buffer, byte_len)?;
    let samples = unpack_samples(&bytes, sample_count);

    Ok(WarpedTile {
        tile: Tile {
            rect: dst,
            samples_per_pixel,
            samples,
        },
        covered,
    })
}

/// [`warp_tile_gpu`] in `f32` samples on the 16-bit scale, with no clamp and
/// no rounding -- the twin of
/// `focusforge_core::align::warp::warp_tile_samples::<f32>`. Returns the
/// warped samples and the per-pixel coverage.
#[allow(clippy::too_many_arguments)]
pub fn warp_tile_f32_gpu(
    shared: &SharedDevice,
    pipelines: &WarpPipelines,
    reader: &dyn TileReader,
    frame_index: usize,
    frame: (u32, u32),
    samples_per_pixel: u32,
    dst: Rect,
    t: &Transform,
) -> Result<(Vec<f32>, Vec<bool>), AlignError> {
    let sample_count = dst.width as usize * dst.height as usize * samples_per_pixel as usize;
    let mut batch = TileBatch::new(shared.device(), shared.queue());
    let (dst_buffer, covered) = warp_tile_dispatch(
        &mut batch,
        pipelines,
        reader,
        SampleFormat::F32,
        frame_index,
        frame,
        samples_per_pixel,
        dst,
        dst,
        t,
    )?;
    batch.submit();
    let samples = download_f32(shared.device(), shared.queue(), &dst_buffer, sample_count)?;
    Ok((samples, covered))
}

/// The dispatch half of [`warp_tile_gpu`] and [`warp_tile_f32_gpu`], split
/// off for the same reason as [`warp_dispatch`]: reads the source footprint
/// in `format` and returns the destination in `format`. On
/// [`SourceFootprint::Outside`], returns a pooled destination zeroed on the
/// device and `covered` false over `cone` only, with no read and no dispatch.
///
/// Only `cone`, a rect inside `dst`, is warped: the source footprint read is
/// the cone's, and the ring around it is zero and covered.
#[allow(clippy::too_many_arguments)]
pub(crate) fn warp_tile_dispatch(
    batch: &mut TileBatch,
    pipelines: &WarpPipelines,
    reader: &dyn TileReader,
    format: SampleFormat,
    frame_index: usize,
    frame: (u32, u32),
    samples_per_pixel: u32,
    dst: Rect,
    cone: Rect,
    t: &Transform,
) -> Result<(wgpu::Buffer, Vec<bool>), AlignError> {
    match t.source_footprint(cone, frame)? {
        SourceFootprint::Outside => {
            let pixel_count = dst.width as usize * dst.height as usize;
            let (_, byte_len) = dst_layout(format, pixel_count * samples_per_pixel as usize);
            let buffer = batch.scratch(byte_len, "focusforge-gpu-warp-dst");
            batch.clear(&buffer);
            let mut covered = vec![true; pixel_count];
            for y in cone.y - dst.y..cone.y + cone.height - dst.y {
                let from = (y * dst.width + cone.x - dst.x) as usize;
                covered[from..from + cone.width as usize].fill(false);
            }
            Ok((buffer, covered))
        }
        SourceFootprint::Covers { read, .. } => {
            let len = read.width as usize * read.height as usize * samples_per_pixel as usize;
            let read_error = |source| AlignError::Read {
                frame: frame_index,
                rect: read,
                source: Box::new(source),
            };
            let src_buffer = match format {
                SampleFormat::U16 => {
                    let mut samples = vec![0u16; len];
                    {
                        let _stage = gpu_tile_stage(TimingCounter::GpuTileReadNs);
                        reader
                            .read(
                                ReadReq::plain(frame_index, read),
                                ReadBuf::U16(&mut samples),
                            )
                            .map_err(read_error)?;
                    }
                    let tile = Tile {
                        rect: read,
                        samples_per_pixel,
                        samples,
                    };
                    upload_tile(batch.device(), batch.queue(), &tile)?
                }
                SampleFormat::F32 => {
                    let mut samples = vec![0f32; len];
                    {
                        let _stage = gpu_tile_stage(TimingCounter::GpuTileReadNs);
                        reader
                            .read(
                                ReadReq::plain(frame_index, read),
                                ReadBuf::F32(&mut samples),
                            )
                            .map_err(read_error)?;
                    }
                    upload_f32(batch.device(), batch.queue(), &samples)?
                }
            };
            warp_dispatch(
                batch,
                pipelines,
                read,
                samples_per_pixel,
                &src_buffer,
                format,
                frame,
                dst,
                cone,
                t,
            )
        }
    }
}
