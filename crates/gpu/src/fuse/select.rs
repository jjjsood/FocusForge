// SPDX-License-Identifier: GPL-3.0-only

//! The two-pass windowed score, the per-level selection, and the residual
//! accumulation -- the GPU twins of `score_plane` and the selection/residual
//! loop in `Laplacian::fuse` -- and, for the weighted average, the integer
//! window score and the weight and blend kernels, the twins of its score,
//! weight and blend loop.

use crate::fuse::{FusionPipelines, TileBatch};
use crate::pipeline::{Pipeline, entry, words_to_bytes};

fn score_params(width: u32, height: u32, spp: u32, radius: u32) -> Vec<u8> {
    words_to_bytes(&[width, height, spp, radius])
}

/// The largest `radius` the integer score's shared-memory halo holds, the top
/// of the weighted average's `radius` range.
pub const SCORE_INTEGER_MAX_RADIUS: u32 = 16;

/// Fraction bits of the integer score's quantised `|v|`: the largest `bits`
/// up to 20 for which a row window of `2 * radius + 1` pixels of `spp` samples
/// capped at 2^17 stays below 2^32. A kept tile has samples below 2^16, so its
/// detail is below 2^17 and the cap never applies. Panics when `radius` is
/// past [`SCORE_INTEGER_MAX_RADIUS`].
pub fn score_fraction_bits(spp: u32, radius: u32) -> u32 {
    assert!(
        radius <= SCORE_INTEGER_MAX_RADIUS,
        "the integer score holds a radius up to {SCORE_INTEGER_MAX_RADIUS}, not {radius}"
    );
    let unit = u64::from(2 * radius + 1) * u64::from(spp) * (1 << 17);
    assert!(
        unit <= u64::from(u32::MAX),
        "{spp} samples per pixel overflow the integer score's row sums"
    );
    (u64::from(u32::MAX) / unit).ilog2().min(20)
}

/// The windowed score of the weighted average over `level`'s detail plane
/// (`width x height x spp`): the sum of `|v|` over the `(2 * radius + 1)`-square
/// clamp-to-edge window and every channel, in integers at
/// [`score_fraction_bits`] and converted to `f32` once. The device twin of
/// `score_plane` to the two quantisations; identical windows give identical
/// bits whatever the tile geometry.
pub fn score_integer(
    batch: &mut TileBatch,
    pipelines: &FusionPipelines,
    level: &wgpu::Buffer,
    width: u32,
    height: u32,
    spp: u32,
    radius: u32,
) -> wgpu::Buffer {
    let device = batch.device();
    let bits = score_fraction_bits(spp, radius);
    let params = words_to_bytes(&[width, height, spp, radius, bits, 0, 0, 0]);
    let pixel_count = u64::from(width) * u64::from(height);
    let row_sums = batch.scratch(pixel_count * 4, "focusforge-gpu-fuse-score-integer-rows");
    let params_buffer = batch.params(&params);
    batch.record(
        pipelines.score_integer_rows(device),
        &[
            entry(0, level),
            entry(1, &row_sums),
            entry(2, &params_buffer),
        ],
        height * width.div_ceil(64) * 64,
        "focusforge-gpu-fuse-score-integer-rows-pass",
    );
    let scores = batch.scratch(pixel_count * 4, "focusforge-gpu-fuse-score-integer-cols");
    batch.record(
        pipelines.score_integer_cols(device),
        &[
            entry(0, &row_sums),
            entry(1, &scores),
            entry(2, &params_buffer),
        ],
        width * height.div_ceil(64),
        "focusforge-gpu-fuse-score-integer-cols-pass",
    );
    scores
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

/// One frame's weights, folded into the per-pixel state: the GPU twin of the
/// weight and argmax in `WeightedAverage::fuse`. `score` is the windowed score
/// (`-1.0` where the frame is not eligible); `weight` receives `-1.0` there and
/// `(score * scale)^exponent` elsewhere. `best` is `array<{f32 weight, u32
/// winner}>`, `total` `array<{f32 den, u32 count}>`, 8 bytes per pixel; a score
/// above `ceiling` sets bit 31 of the pixel's winner.
#[allow(clippy::too_many_arguments)]
pub fn weigh(
    batch: &mut TileBatch,
    pipelines: &FusionPipelines,
    score: &wgpu::Buffer,
    weight: &wgpu::Buffer,
    best: &wgpu::Buffer,
    total: &wgpu::Buffer,
    pixels: u32,
    frame: u32,
    scale: f32,
    exponent: f32,
    ceiling: f32,
) {
    let pipeline = pipelines.weighted_average_weigh(batch.device());
    let params_buffer = batch.uniform(
        &words_to_bytes(&[
            pixels,
            frame,
            scale.to_bits(),
            exponent.to_bits(),
            ceiling.to_bits(),
            0,
            0,
            0,
        ]),
        "focusforge-gpu-fuse-weigh-params",
    );
    let entries = [
        entry(0, score),
        entry(1, weight),
        entry(2, best),
        entry(3, total),
        entry(4, &params_buffer),
    ];
    batch.record(pipeline, &entries, pixels, "focusforge-gpu-fuse-weigh-pass");
}

/// Sets bit 31 of the winner in `best` at every pixel with a sample of `plane`
/// whose magnitude is not below `limit`.
pub fn flag_large_samples(
    batch: &mut TileBatch,
    pipelines: &FusionPipelines,
    plane: &wgpu::Buffer,
    best: &wgpu::Buffer,
    len: u32,
    spp: u32,
    limit: f32,
) {
    let pipeline = pipelines.weighted_average_flag_large(batch.device());
    let params_buffer = batch.params(&words_to_bytes(&[len, spp, limit.to_bits(), 0]));
    let entries = [entry(0, plane), entry(1, best), entry(2, &params_buffer)];
    batch.record(
        pipeline,
        &entries,
        len,
        "focusforge-gpu-fuse-flag-large-pass",
    );
}

fn sample_params(len: u32, spp: u32) -> Vec<u8> {
    words_to_bytes(&[len, spp, 0, 0])
}

/// Adds one frame's weighted samples to `numerator` and its plain samples to
/// `plain_sum`, skipping the pixels whose `weight` (one per pixel) is below
/// zero. Both start zeroed.
#[allow(clippy::too_many_arguments)]
pub fn blend_accumulate(
    batch: &mut TileBatch,
    pipelines: &FusionPipelines,
    weight: &wgpu::Buffer,
    plane: &wgpu::Buffer,
    numerator: &wgpu::Buffer,
    plain_sum: &wgpu::Buffer,
    len: u32,
    spp: u32,
) {
    let pipeline = pipelines.weighted_average_accumulate(batch.device());
    let params_buffer = batch.params(&sample_params(len, spp));
    let entries = [
        entry(0, weight),
        entry(1, plane),
        entry(2, numerator),
        entry(3, plain_sum),
        entry(4, &params_buffer),
    ];
    batch.record(
        pipeline,
        &entries,
        len,
        "focusforge-gpu-fuse-blend-accumulate-pass",
    );
}

/// Writes the blend into `output`: `numerator / den` where a weight is
/// positive, the plain mean of the eligible frames where every weight is
/// zero, `0.0` where no frame was eligible.
#[allow(clippy::too_many_arguments)]
pub fn blend_finish(
    batch: &mut TileBatch,
    pipelines: &FusionPipelines,
    numerator: &wgpu::Buffer,
    plain_sum: &wgpu::Buffer,
    total: &wgpu::Buffer,
    output: &wgpu::Buffer,
    len: u32,
    spp: u32,
) {
    let pipeline = pipelines.weighted_average_finish(batch.device());
    let params_buffer = batch.params(&sample_params(len, spp));
    let entries = [
        entry(0, numerator),
        entry(1, plain_sum),
        entry(2, total),
        entry(3, output),
        entry(4, &params_buffer),
    ];
    batch.record(
        pipeline,
        &entries,
        len,
        "focusforge-gpu-fuse-blend-finish-pass",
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
