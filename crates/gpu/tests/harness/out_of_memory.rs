// SPDX-License-Identifier: GPL-3.0-only

//! A real device-memory refusal: in-process ballast fills the device to the
//! point where the driver (through wgpu's creation threshold) refuses the next
//! allocation, then a sharpness count runs on a fresh backend.

use crate::common::{ballast_buffer, fill_until_refused};
use crate::sharpness::{Forced, count_both};

use focusforge_core::algorithm::AlgorithmError;
use focusforge_core::gpu::{AlignBackend, EccRetain, EccSessionRequest};
use focusforge_core::params::ParamValues;
use focusforge_core::test_algorithms::MemStack;
use focusforge_core::tile::Rect;
use focusforge_gpu::device::shared_device_or_skip;
use focusforge_gpu::harness::{GpuBackend, gpu_backend, refuse_uploads};

#[test]
fn real_out_of_memory_takes_the_bounded_rule() {
    let Some(device) = shared_device_or_skip() else {
        return;
    };
    let probed = gpu_backend()
        .expect("the shared device probes a backend")
        .device_budget()
        .bytes();
    // A fresh backend, so the shared one's in-flight limit stays untouched.
    let backend: &'static GpuBackend = Box::leak(Box::new(
        GpuBackend::with_max_device_bytes(probed).expect("the shared device is usable"),
    ));
    let Some(ballast) = fill_until_refused(device.device(), 2 * probed) else {
        println!("SKIP: no allocation was refused within twice the probed device budget");
        return;
    };

    // A refusal outside every scope reaches the uncaptured-error handler,
    // which only logs it; the device stays usable.
    drop(ballast_buffer(device.device(), 128 << 20));
    assert!(
        !device.lost(),
        "an unscoped refusal does not lose the device"
    );

    let stack = crate::common::open_stack();
    let (frames, extent, spp) = (
        stack.len(),
        stack.dimensions(),
        stack.header(0).samples_per_pixel,
    );
    let forced = Forced::new(backend);
    let (device_count, host_count) = count_both(
        &stack,
        frames,
        extent,
        spp,
        &ParamValues::new(),
        200,
        &forced,
    );
    assert_eq!(device_count, host_count);
    assert!(!device.lost());
    let reductions = backend.budget().take_in_flight_reductions();
    println!("tiles in flight reductions: {reductions:?}");
    if std::thread::available_parallelism().is_ok_and(|n| n.get() > 1) {
        assert!(
            !reductions.is_empty(),
            "a refusal with several tiles in flight lowers the limit"
        );
    }
    drop(ballast);
}

/// Disarms the upload refusal when dropped, so a failed assertion leaves the
/// process-wide switch off.
struct UploadsRefused;

impl Drop for UploadsRefused {
    fn drop(&mut self) {
        refuse_uploads(None);
    }
}

#[test]
fn refused_upload_recovers_as_out_of_memory() {
    let Some(device) = shared_device_or_skip() else {
        return;
    };
    let probed = gpu_backend()
        .expect("the shared device probes a backend")
        .device_budget()
        .bytes();
    let backend: &'static GpuBackend = Box::leak(Box::new(
        GpuBackend::with_max_device_bytes(probed).expect("the shared device is usable"),
    ));
    // Frame `f` holds noisy detail in its own band of rows, flat elsewhere.
    const SIDE: u32 = 192;
    let frames: Vec<Vec<u16>> = (0..3u32)
        .map(|f| {
            (0..SIDE * SIDE * 3)
                .map(|i| {
                    let row = i / 3 / SIDE;
                    if row / (SIDE / 3) == f {
                        (i.wrapping_mul(2_654_435_761) >> 16) as u16
                    } else {
                        30_000
                    }
                })
                .collect()
        })
        .collect();
    let stack = MemStack::new(SIDE, SIDE, 3, frames);
    let forced = Forced::new(backend);

    refuse_uploads(Some(0));
    let _armed = UploadsRefused;

    // Every tile upload is refused: the tile backs off and the host finishes it.
    let (device_count, host_count) =
        count_both(&stack, 3, (SIDE, SIDE), 3, &ParamValues::new(), 96, &forced);
    assert!(
        host_count.counts.iter().any(|&cells| cells > 0),
        "the stack has sharp cells to count"
    );
    assert_eq!(device_count, host_count);
    assert!(!device.lost());

    // The template upload of an ECC session is refused: the recovery error,
    // not a panic.
    let template = vec![1.0f32; 64];
    let jacobian = vec![1.0f64; 64 * 4];
    let moving = vec![0.5f32; 16 * 16];
    let retain = EccRetain::new();
    let request = EccSessionRequest {
        retain: &retain,
        region: Rect::new(4, 4, 8, 8),
        columns: 4,
        template: &template,
        jacobian: &jacobian,
        shift: 1.0,
        moving: &moving,
        moving_dims: (16, 16),
        moving_origin: (0, 0),
    };
    let opened = backend.open_ecc(&request);
    assert!(
        matches!(opened, Err(AlgorithmError::BackendLost { .. })),
        "a refused ECC upload is the recovery error, got {:?}",
        opened.map(|session| session.is_some())
    );
    assert!(!device.lost());
}
