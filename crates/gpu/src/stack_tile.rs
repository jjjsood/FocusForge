// SPDX-License-Identifier: GPL-3.0-only

//! The whole-tile pipeline: warp every frame's contribution to `rect` on the
//! GPU and fuse the result, with every intermediate kept on the device.
//! No per-frame readback: the single readback at the tail of each
//! `crate::fuse` driver (composite and Z-Map together) is the only read
//! back to the host on this path.

use focusforge_core::algorithm::{AlgorithmError, ReadBuf, ReadReq, TileOutput, TileReader};
use focusforge_core::align::{Transform, TransformSlots};
use focusforge_core::gpu::FuseMethod;
use focusforge_core::tile::{Rect, SampleFormat};
use focusforge_core::timing::{TimingCounter, gpu_tile_stage};

use crate::device::SharedDevice;
use crate::fuse::{
    FusedSample, FusionPipelines, SourcedFrame, TileBatch, fuse_depth_planes_gpu, fuse_planes_gpu,
    fuse_weighted_planes_gpu,
};
use crate::transfer::{upload_f32, upload_samples};
use crate::warp::{WarpPipelines, warp_tile_dispatch};

/// Reads `rect` of `frame_index` as `f32` into `samples` (every sample of
/// which the read overwrites) and uploads it unchanged: an identity frame's
/// base plane on the `f32` path.
pub fn upload_frame_f32(
    shared: &SharedDevice,
    reader: &dyn TileReader,
    frame_index: usize,
    rect: Rect,
    samples: &mut [f32],
) -> Result<wgpu::Buffer, AlgorithmError> {
    {
        let _stage = gpu_tile_stage(TimingCounter::GpuTileReadNs);
        reader.read(ReadReq::plain(frame_index, rect), ReadBuf::F32(samples))?;
    }
    Ok(upload_f32(shared.device(), shared.queue(), samples))
}

/// Drives the whole tile through both stages in one call. Takes no budget:
/// the caller holds a `VramBudget` permit around it.
///
/// Slot `i` of `transforms` is frame `i`'s reference-to-frame transform, the
/// same index-is-frame convention [`focusforge_core::align::WarpingReader`]
/// already carries; a frame waits for its slot to be published. An identity
/// entry is the identical short-circuit "read `rect` directly" -- no
/// dispatch, just an upload and a `plane_from_packed` join, exactly the same
/// join a warped frame gets.
///
/// A reader whose `sample_format()` is `F32` is read and warped as `f32`:
/// the uploaded or warped buffer is the frame's base plane itself, with no
/// pack, no conversion kernel and no clamp. The fused tile is read back as
/// `O`: quantized to `u16` once at the end of fusion, or left `f32`.
///
/// A warped frame is warped over `cone`, a rect inside `rect`, only: the ring
/// around it is zero and counts as covered.
///
/// A warped frame with uncovered pixels hands its coverage mask to fusion,
/// which excludes it where `method`'s reach touches those pixels.
///
/// With `wait_previous_frame`, each frame's submit is followed by a wait on the
/// frame before it, which holds a tile's host-side device allocations to one
/// frame ahead.
///
/// The first `resident_frames` frames stay on the device after their first
/// request, as the transfer produced them, and a second request for one
/// (range projection's second pass) converts that buffer again with no read,
/// upload or warp. Later frames are sourced anew on each request.
#[allow(clippy::too_many_arguments)]
pub fn warp_fuse_tile_gpu<O: FusedSample>(
    shared: &SharedDevice,
    warp_pipelines: &WarpPipelines,
    fuse_pipelines: &FusionPipelines,
    reader: &dyn TileReader,
    frame: (u32, u32),
    transforms: &TransformSlots,
    rect: Rect,
    cone: Rect,
    samples_per_pixel: u32,
    method: FuseMethod,
    wait_previous_frame: bool,
    resident_frames: usize,
) -> Result<TileOutput<O>, AlgorithmError> {
    let device = shared.device();
    let queue = shared.queue();
    let frame_count = transforms.len();

    let format = reader.sample_format();
    // One host read buffer per tile: each identity frame's read overwrites
    // every sample of it, and the upload copies out before the next read.
    let sample_count = rect.width as usize * rect.height as usize * samples_per_pixel as usize;
    let mut host_u16: Vec<u16> = Vec::new();
    let mut host_f32: Vec<f32> = Vec::new();
    let mut sourced = |i: usize, batch: &mut TileBatch| -> Result<SourcedFrame, AlgorithmError> {
        let t = transforms.wait(i)?;
        let (buffer, covered) = if t == Transform::identity() {
            match format {
                SampleFormat::U16 => {
                    host_u16.resize(sample_count, 0);
                    {
                        let _stage = gpu_tile_stage(TimingCounter::GpuTileReadNs);
                        reader.read(ReadReq::plain(i, rect), ReadBuf::U16(&mut host_u16))?;
                    }
                    (
                        upload_samples(device, queue, &host_u16, "focusforge-gpu-tile-upload"),
                        None,
                    )
                }
                SampleFormat::F32 => {
                    host_f32.resize(sample_count, 0.0);
                    (
                        upload_frame_f32(shared, reader, i, rect, &mut host_f32)?,
                        None,
                    )
                }
            }
        } else {
            let (buffer, covered) = warp_tile_dispatch(
                batch,
                warp_pipelines,
                reader,
                format,
                i,
                frame,
                samples_per_pixel,
                rect,
                cone,
                &t,
            )
            .map_err(|source| AlgorithmError::Failed {
                algorithm: "warp".to_string(),
                detail: source.to_string(),
            })?;
            (buffer, covered.contains(&false).then_some(covered))
        };
        Ok((buffer, covered))
    };
    let mut kept: Vec<Option<SourcedFrame>> = vec![None; resident_frames.min(frame_count)];
    let mut source = |i: usize, batch: &mut TileBatch| -> Result<SourcedFrame, AlgorithmError> {
        let (buffer, covered) = match kept.get_mut(i).and_then(Option::take) {
            Some(held) => held,
            None => {
                let (buffer, covered) = sourced(i, batch)?;
                if let Some(slot) = kept.get_mut(i) {
                    // An upload is a fresh buffer; a warp destination is
                    // pooled and rewritten by the next frame.
                    let resident = if transforms.wait(i)? == Transform::identity() {
                        buffer.clone()
                    } else {
                        batch.copy_to_new(&buffer, "focusforge-gpu-resident-frame")
                    };
                    *slot = Some((resident, covered.clone()));
                }
                (buffer, covered)
            }
        };
        Ok((buffer, covered))
    };

    match method {
        FuseMethod::Laplacian {
            levels,
            range_projection,
        } => fuse_planes_gpu::<O>(
            shared,
            fuse_pipelines,
            frame_count,
            rect,
            samples_per_pixel,
            levels,
            range_projection,
            wait_previous_frame,
            format,
            &mut source,
        ),
        FuseMethod::WeightedAverage { radius, exponent } => fuse_weighted_planes_gpu::<O>(
            shared,
            fuse_pipelines,
            frame_count,
            rect,
            samples_per_pixel,
            radius,
            exponent,
            wait_previous_frame,
            format,
            &mut source,
        ),
        FuseMethod::DepthMap {
            score_radius,
            smoothing_radius,
        } => fuse_depth_planes_gpu::<O>(
            shared,
            fuse_pipelines,
            frame_count,
            rect,
            samples_per_pixel,
            (score_radius, smoothing_radius),
            wait_previous_frame,
            format,
            &mut source,
        ),
    }
}
