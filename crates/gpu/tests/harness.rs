// SPDX-License-Identifier: GPL-3.0-only

//! One test binary, one device: every GPU test is a module of this binary,
//! so all of them share the single process-wide device. Gated behind
//! `gpu-tests` so a plain `cargo test` never brings up a device: run with
//! `cargo test --features gpu-tests -- --test-threads=1`.

#![cfg(feature = "gpu-tests")]

mod common;

#[path = "harness/budget_gpu.rs"]
mod budget_gpu;
#[path = "harness/calibration_parity_sample.rs"]
mod calibration_parity_sample;
#[path = "harness/device.rs"]
mod device;
#[path = "harness/ecc_parity.rs"]
mod ecc_parity;
#[path = "harness/ecc_step_series.rs"]
mod ecc_step_series;
#[path = "harness/errors.rs"]
mod errors;
#[path = "harness/full_frame_render_identity.rs"]
mod full_frame_render_identity;
#[path = "harness/out_of_memory.rs"]
mod out_of_memory;
#[path = "harness/parity_blend.rs"]
mod parity_blend;
#[path = "harness/parity_depth_map.rs"]
mod parity_depth_map;
#[path = "harness/parity_f32.rs"]
mod parity_f32;
#[path = "harness/parity_fusion.rs"]
mod parity_fusion;
#[path = "harness/parity_pipeline.rs"]
mod parity_pipeline;
#[path = "harness/parity_preview.rs"]
mod parity_preview;
#[path = "harness/parity_range_projection.rs"]
mod parity_range_projection;
#[path = "harness/parity_tonemap.rs"]
mod parity_tonemap;
#[path = "harness/parity_warp.rs"]
mod parity_warp;
#[path = "harness/parity_weighted_average.rs"]
mod parity_weighted_average;
#[path = "harness/sharpness.rs"]
mod sharpness;
#[path = "harness/transfer.rs"]
mod transfer;
