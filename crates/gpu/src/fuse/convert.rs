// SPDX-License-Identifier: GPL-3.0-only

//! `u16` <-> `f32` plane conversion: the GPU twins of `Plane::from_u16` and
//! `Plane::to_u16_into`. Both kernels operate one packed word (two `u16`
//! samples) per invocation, so both take `word_count` (the dispatch size)
//! and `sample_count` (the odd-tail guard) as their only shape parameters.

use focusforge_core::timing::measurement_scope;

use crate::fuse::{FusionPipelines, TileBatch, upload_params};
use crate::pipeline::{entry, linear_groups, record_dispatch, submit, words_to_bytes};
use crate::transfer::create_storage_buffer;

fn params(word_count: u32, sample_count: u32) -> Vec<u8> {
    words_to_bytes(&[word_count, sample_count, 0, 0])
}

/// Records the unpacking of `packed` (a packed-`u32` buffer of `word_count`
/// words) into `batch`, into a pooled `f32` buffer of `sample_count` samples
/// that the kernel overwrites whole -- `Plane::from_u16`'s `u16 as f32`,
/// exactly. The buffer is valid after `batch`'s next submit.
pub fn plane_from_u16(
    batch: &mut TileBatch,
    pipelines: &FusionPipelines,
    packed: &wgpu::Buffer,
    word_count: u32,
    sample_count: u32,
) -> wgpu::Buffer {
    let dst = batch.scratch(
        (sample_count as u64) * 4,
        "focusforge-gpu-fuse-plane-from-u16-dst",
    );
    let pipeline = pipelines.plane_from_u16(batch.device());
    let params_buffer = batch.params(&params(word_count, sample_count));
    let entries = [entry(0, packed), entry(1, &dst), entry(2, &params_buffer)];
    batch.record(
        pipeline,
        &entries,
        word_count,
        "focusforge-gpu-fuse-plane-from-u16-pass",
    );
    dst
}

/// Packs an `f32` buffer of `sample_count` samples into a freshly allocated
/// packed-`u32` buffer of `word_count` words -- `Plane::to_u16_into`'s
/// `floor(clamp(v, 0.0, 65535.0) + 0.5)`, exactly (never WGSL's `round`).
pub fn plane_to_u16(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    pipelines: &FusionPipelines,
    src: &wgpu::Buffer,
    word_count: u32,
    sample_count: u32,
) -> wgpu::Buffer {
    let dst = create_storage_buffer(
        device,
        (word_count as u64) * 4,
        "focusforge-gpu-fuse-plane-to-u16-dst",
    );
    let pipeline = pipelines.plane_to_u16(device);
    let params_buffer = upload_params(device, queue, &params(word_count, sample_count));
    let entries = [entry(0, src), entry(1, &dst), entry(2, &params_buffer)];
    let label = "focusforge-gpu-fuse-plane-to-u16-pass";
    {
        let _scope = measurement_scope("gpu_cpu_submit");
        let mut encoder =
            device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some(label) });
        if record_dispatch(
            device,
            &mut encoder,
            pipeline,
            &entries,
            linear_groups(word_count),
            label,
        ) {
            submit(queue, encoder);
        }
    }
    dst
}
