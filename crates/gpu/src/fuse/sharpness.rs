// SPDX-License-Identifier: GPL-3.0-only

//! The focus score of one frame tile on the device: detail level 0 as
//! `base - expand(reduce(base))` through the fusion pyramid kernels, then the
//! windowed score. The CPU twin is `focusforge_core::sharp_areas`'s tile
//! score (`fuse::sharpness::detail_plane` then `fuse::laplacian::score_plane`).
//!
//! [`fold_tile`] maxes the score into a tile's retained peaks and [`bin_tile`]
//! counts those peaks into a histogram, both without a readback; their CPU
//! twins are `focusforge_core::sharpness_map::{fold_peaks, bin_peaks}`.

use focusforge_core::algorithm::{AlgorithmError, ReadBuf, ReadReq, TileReader};
use focusforge_core::sharp_areas::SCORE_RADIUS;
use focusforge_core::tile::Rect;

use crate::device::SharedDevice;
use crate::fuse::convert::plane_from_u16;
use crate::fuse::pyramid::{expand, reduce, sub};
use crate::fuse::select;
use crate::fuse::{FusionPipelines, TileBatch};
use crate::pack::packed_len;
use crate::pipeline::{entry, words_to_bytes};
use crate::transfer::{download_f32, upload_samples, wait_for_submission};

/// Records the score of `frame` over `read` into a new batch and returns the
/// batch with the buffer the scores land in.
fn score_chain<'a>(
    device: &'a SharedDevice,
    pipelines: &FusionPipelines,
    reader: &dyn TileReader,
    frame: usize,
    read: Rect,
    spp: u32,
) -> Result<(TileBatch<'a>, wgpu::Buffer), AlgorithmError> {
    let (gpu, queue) = (device.device(), device.queue());
    let (width, height) = (read.width, read.height);
    let count = width as usize * height as usize * spp as usize;
    let mut samples = vec![0u16; count];
    reader.read(ReadReq::plain(frame, read), ReadBuf::U16(&mut samples))?;

    let packed = upload_samples(gpu, queue, &samples, "focusforge-gpu-sharpness-upload")?;
    let mut batch = TileBatch::new(gpu, queue);
    let base = plane_from_u16(
        &mut batch,
        pipelines,
        &packed,
        (packed_len(count) / 4) as u32,
        count as u32,
    );
    let (reduced, reduced_width, reduced_height) =
        reduce(&mut batch, pipelines, &base, width, height, spp);
    let blurred = expand(
        &mut batch,
        pipelines,
        &reduced,
        reduced_width,
        reduced_height,
        spp,
        width,
        height,
    );
    let detail = sub(&mut batch, pipelines, &base, &blurred, count as u32);
    let scores = select::score(
        &mut batch,
        pipelines,
        &detail,
        width,
        height,
        spp,
        SCORE_RADIUS,
    );
    Ok((batch, scores))
}

/// The focus score of `frame` over `read`, one value per pixel of `read`
/// (channels summed), read back from the device.
pub(crate) fn score_tile(
    device: &SharedDevice,
    pipelines: &FusionPipelines,
    reader: &dyn TileReader,
    frame: usize,
    read: Rect,
    spp: u32,
) -> Result<Vec<f32>, AlgorithmError> {
    let (mut batch, scores) = score_chain(device, pipelines, reader, frame, read, spp)?;
    batch.submit();
    Ok(download_f32(
        device.device(),
        device.queue(),
        &scores,
        read.width as usize * read.height as usize,
    )?)
}

/// Uniform contents of the peak kernels: the read rect's size and the
/// interior's origin and size relative to it.
fn peak_params(read: Rect, interior: Rect) -> Vec<u8> {
    words_to_bytes(&[
        read.width,
        read.height,
        interior.x - read.x,
        interior.y - read.y,
        interior.width,
        interior.height,
        0,
        0,
    ])
}

/// Maxes the score of `frame` over `read` into `peaks` (one `u32` of `f32`
/// bits per pixel of `read`) and returns once the device has finished.
pub(crate) fn fold_tile(
    device: &SharedDevice,
    pipelines: &FusionPipelines,
    reader: &dyn TileReader,
    frame: usize,
    read: Rect,
    spp: u32,
    peaks: &wgpu::Buffer,
) -> Result<(), AlgorithmError> {
    let (mut batch, scores) = score_chain(device, pipelines, reader, frame, read, spp)?;
    let gpu = device.device();
    let params = batch.params(&peak_params(read, read));
    batch.record(
        pipelines.peak_fold(gpu),
        &[entry(0, &scores), entry(1, peaks), entry(2, &params)],
        read.width * read.height,
        "focusforge-gpu-sharpness-peak-fold-pass",
    );
    let submission = batch
        .submit()
        .expect("the peak fold pass was recorded, so the batch submits");
    // The batch's buffers live until the device is done with them, so the
    // wait bounds the device memory the frame workers hold.
    wait_for_submission(gpu, submission)?;
    Ok(())
}

/// Records the count of `interior`'s peaks, inside `peaks` over `read`, into
/// `histogram` (`BINS` `u32` counters).
pub(crate) fn bin_tile(
    batch: &mut TileBatch,
    pipelines: &FusionPipelines,
    peaks: &wgpu::Buffer,
    histogram: &wgpu::Buffer,
    read: Rect,
    interior: Rect,
) {
    let params = batch.params(&peak_params(read, interior));
    batch.record(
        pipelines.peak_bin(batch.device()),
        &[entry(1, peaks), entry(2, &params), entry(3, histogram)],
        interior.width * interior.height,
        "focusforge-gpu-sharpness-peak-bin-pass",
    );
}
