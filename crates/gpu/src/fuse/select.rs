// SPDX-License-Identifier: GPL-3.0-only

//! The two-pass windowed score, the per-level selection, and the residual
//! accumulation -- the GPU twins of `score_plane` and the selection/residual
//! loop in `Laplacian::fuse`.

use crate::fuse::{FusionPipelines, TileBatch};
use crate::pipeline::{Pipeline, entry, words_to_bytes};

fn score_params(width: u32, height: u32, spp: u32, radius: u32) -> Vec<u8> {
    words_to_bytes(&[width, height, spp, radius])
}

/// The two-pass windowed sharpness score of one Laplacian level -- the GPU
/// twin of `score_plane`. Row pass then column pass in `f32`; it agrees with
/// the fixed-point `score_plane` to a few `f32` ulps.
#[allow(clippy::too_many_arguments)]
pub fn score(
    batch: &mut TileBatch,
    pipelines: &FusionPipelines,
    level: &wgpu::Buffer,
    width: u32,
    height: u32,
    spp: u32,
    radius: u32,
) -> wgpu::Buffer {
    let device = batch.device();
    let pixel_count = (width as u64) * (height as u64);
    let row_sums = batch.scratch(pixel_count * 4, "focusforge-gpu-fuse-score-rows");
    {
        let pipeline = pipelines.score_rows(device);
        let params_buffer = batch.params(&score_params(width, height, spp, radius));
        let entries = [
            entry(0, level),
            entry(1, &row_sums),
            entry(2, &params_buffer),
        ];
        batch.record(
            pipeline,
            &entries,
            pixel_count as u32,
            "focusforge-gpu-fuse-score-rows-pass",
        );
    }

    let scores = batch.scratch(pixel_count * 4, "focusforge-gpu-fuse-score-cols");
    {
        let pipeline = pipelines.score_cols(device);
        let params_buffer = batch.params(&score_params(width, height, spp, radius));
        let entries = [
            entry(0, &row_sums),
            entry(1, &scores),
            entry(2, &params_buffer),
        ];
        batch.record(
            pipeline,
            &entries,
            pixel_count as u32,
            "focusforge-gpu-fuse-score-cols-pass",
        );
    }

    scores
}

fn select_params(width: u32, height: u32, spp: u32, frame: u32) -> Vec<u8> {
    words_to_bytes(&[width, height, spp, frame])
}

/// One level's selection for one frame: strictly-greater, whole-pixel,
/// updates `best_level`/`best` in place -- the GPU twin of the CPU
/// selection loop. `best` is `array<Best>` (`struct Best { score:
/// f32, winner: u32 }`, 8-byte stride) -- the declared four-storage-buffer
/// floor, unraised.
#[allow(clippy::too_many_arguments)]
pub fn select(
    batch: &mut TileBatch,
    pipelines: &FusionPipelines,
    current_level: &wgpu::Buffer,
    current_score: &wgpu::Buffer,
    best_level: &wgpu::Buffer,
    best: &wgpu::Buffer,
    width: u32,
    height: u32,
    spp: u32,
    frame: u32,
) {
    let pipeline = pipelines.select_main(batch.device());
    let params_buffer = batch.uniform(
        &select_params(width, height, spp, frame),
        "focusforge-gpu-fuse-select-params",
    );
    let entries = [
        entry(0, current_level),
        entry(1, current_score),
        entry(2, best_level),
        entry(3, best),
        entry(4, &params_buffer),
    ];
    batch.record(
        pipeline,
        &entries,
        width * height,
        "focusforge-gpu-fuse-select-pass",
    );
}

fn residual_params(len: u32) -> Vec<u8> {
    words_to_bytes(&[len, 1.0f32.to_bits(), 0, 0])
}

/// `(hi, lo) += value`, elementwise, as an exact two-sum -- the GPU twin of
/// the CPU residual sum. Every frame (including frame 0) runs through this
/// identically; `hi` and `lo` start zeroed, and `hi + lo` is the running sum.
pub fn accumulate(
    batch: &mut TileBatch,
    pipelines: &FusionPipelines,
    hi: &wgpu::Buffer,
    lo: &wgpu::Buffer,
    value: &wgpu::Buffer,
    len: u32,
) {
    let pipeline = pipelines.residual_accumulate(batch.device());
    let params_buffer = batch.params(&residual_params(len));
    let entries = [
        entry(0, value),
        entry(1, hi),
        entry(2, &params_buffer),
        entry(3, lo),
    ];
    batch.record(
        pipeline,
        &entries,
        len,
        "focusforge-gpu-fuse-residual-accumulate-pass",
    );
}

fn eligibility_params(len: u32, spp: u32, fill: f32) -> Vec<u8> {
    words_to_bytes(&[len, spp, fill.to_bits(), 0])
}

/// Writes `fill` over every sample of the pixels `mask` (one `u32` per pixel)
/// marks 0, in place -- `-inf` into a score plane or `0.0` into a residual.
/// The GPU twin of skipping an ineligible frame in `Laplacian::fuse`.
#[allow(clippy::too_many_arguments)]
pub fn exclude(
    batch: &mut TileBatch,
    pipelines: &FusionPipelines,
    data: &wgpu::Buffer,
    mask: &wgpu::Buffer,
    len: u32,
    spp: u32,
    fill: f32,
) {
    let device = batch.device();
    run_eligibility(
        batch,
        pipelines.eligibility_exclude(device),
        data,
        mask,
        &eligibility_params(len, spp, fill),
        len,
        "focusforge-gpu-fuse-eligibility-exclude-pass",
    );
}

/// `hi = hi / count + lo / count` per pixel, in place, 0 where `count` (one
/// `u32` per pixel) is 0 -- the GPU twin of the residual mean in
/// `Laplacian::fuse`, leaving the mean in `hi`.
pub fn mean_by_count(
    batch: &mut TileBatch,
    pipelines: &FusionPipelines,
    hi: &wgpu::Buffer,
    lo: &wgpu::Buffer,
    count: &wgpu::Buffer,
    len: u32,
    spp: u32,
) {
    let pipeline = pipelines.eligibility_mean_by_count(batch.device());
    let params_buffer = batch.params(&eligibility_params(len, spp, 0.0));
    let entries = [
        entry(0, count),
        entry(1, hi),
        entry(2, &params_buffer),
        entry(3, lo),
    ];
    batch.record(
        pipeline,
        &entries,
        len,
        "focusforge-gpu-fuse-eligibility-mean-by-count-pass",
    );
}

#[allow(clippy::too_many_arguments)]
fn run_eligibility(
    batch: &mut TileBatch,
    pipeline: &Pipeline,
    data: &wgpu::Buffer,
    per_pixel: &wgpu::Buffer,
    params: &[u8],
    len: u32,
    label: &str,
) {
    let params_buffer = batch.params(params);
    let entries = [
        entry(0, per_pixel),
        entry(1, data),
        entry(2, &params_buffer),
    ];
    batch.record(pipeline, &entries, len, label);
}
