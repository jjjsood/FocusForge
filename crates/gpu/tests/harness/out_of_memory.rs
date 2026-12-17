// SPDX-License-Identifier: GPL-3.0-only

//! A real device-memory refusal: in-process ballast fills the device to the
//! point where the driver (through wgpu's creation threshold) refuses the next
//! allocation, then a sharpness count runs on a fresh backend.

use crate::sharpness::{Forced, count_both};

use focusforge_core::params::ParamValues;
use focusforge_gpu::device::shared_device_or_skip;
use focusforge_gpu::harness::{GpuBackend, gpu_backend};

use std::panic::PanicHookInfo;
use std::sync::Arc;

/// wgpu's error-scope futures are ready on first poll on every native platform.
fn block_on<F: std::future::Future>(future: F) -> F::Output {
    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
    let mut future = std::pin::pin!(future);
    loop {
        if let std::task::Poll::Ready(value) = future.as_mut().poll(&mut cx) {
            return value;
        }
        std::thread::yield_now();
    }
}

/// The size of the first ballast buffers.
const BALLAST_CHUNK: u64 = 128 << 20;

/// The size at which ballast stops. Every tile of the test holds a buffer of
/// at least a 112 x 112 f32 plane (50 kB), so no tile fits in less than this.
const SMALLEST_TILE_BUFFER: u64 = 32 << 10;

fn storage_buffer(device: &wgpu::Device, size: u64) -> wgpu::Buffer {
    device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("ballast"),
        size,
        usage: wgpu::BufferUsages::STORAGE,
        mapped_at_creation: false,
    })
}

/// Allocates ballast until the device refuses, then keeps going with halved
/// buffers down to [`SMALLEST_TILE_BUFFER`], so less than that stays free;
/// `None` when no allocation is refused within `limit` bytes.
fn fill_until_refused(device: &wgpu::Device, limit: u64) -> Option<Vec<wgpu::Buffer>> {
    let mut ballast = Vec::new();
    let (mut held, mut size, mut refused) = (0, BALLAST_CHUNK, false);
    while size >= SMALLEST_TILE_BUFFER && held <= limit {
        let scope = device.push_error_scope(wgpu::ErrorFilter::OutOfMemory);
        let buffer = storage_buffer(device, size);
        if block_on(scope.pop()).is_some() {
            refused = true;
            size /= 2;
        } else {
            held += size;
            ballast.push(buffer);
        }
    }
    refused.then_some(ballast)
}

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
    // The product's panic hook holds back a panic raised inside a device call
    // (a refused staging buffer is one, and the tile recovers from it); this
    // binary has none, so its default hook would print every one of them.
    let previous: Arc<dyn Fn(&PanicHookInfo<'_>) + Send + Sync> =
        Arc::from(std::panic::take_hook());
    let outer = Arc::clone(&previous);
    std::panic::set_hook(Box::new(move |info| {
        if focusforge_core::gpu::in_device_call() {
            focusforge_core::gpu::defer_panic_report(Box::new(|| {}));
        } else {
            outer(info);
        }
    }));
    let Some(ballast) = fill_until_refused(device.device(), 2 * probed) else {
        std::panic::set_hook(Box::new(move |info| previous(info)));
        println!("SKIP: no allocation was refused within twice the probed device budget");
        return;
    };

    // A refusal outside every scope reaches the uncaptured-error handler,
    // which only logs it; the device stays usable.
    drop(storage_buffer(device.device(), BALLAST_CHUNK));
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
    std::panic::set_hook(Box::new(move |info| previous(info)));
}
