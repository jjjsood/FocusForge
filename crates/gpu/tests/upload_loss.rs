// SPDX-License-Identifier: GPL-3.0-only

//! Its own binary because it destroys the shared device
//! (`SharedDevice::force_loss`); see `readback_loss.rs`.

#![cfg(feature = "gpu-tests")]
#![allow(unsafe_code)]

#[allow(dead_code, reason = "the shared helpers serve several test binaries")]
mod common;

use std::sync::atomic::{AtomicBool, Ordering};

use focusforge_core::algorithm::AlgorithmError;
use focusforge_core::align::TransformSlots;
use focusforge_core::gpu::{FuseMethod, TileBackend};
use focusforge_core::tile::Rect;
use focusforge_gpu::device::shared_device_or_skip;
use focusforge_gpu::harness::gpu_backend;

use common::non_identity_transforms;

const LEVELS: u32 = 5;

/// Set when a held panic report runs, the way the diagnostics hook's report
/// prints and records a panic.
static REPORTED: AtomicBool = AtomicBool::new(false);

/// A panic raised in a tile's queue write after the device is lost is an error
/// of that tile, not a panic, its report is dropped unrun, and the device then
/// reports itself lost.
#[test]
fn upload_loss_is_an_error_of_the_tile() {
    let Some(shared) = shared_device_or_skip() else {
        return;
    };
    let backend = gpu_backend().expect("gpu backend");
    let stack = common::open_stack();
    let (width, height) = stack.dimensions();
    let spp = stack.header(0).samples_per_pixel;
    let transforms = non_identity_transforms(stack.len());
    let rect = Rect::new(0, 0, width / 2, height / 2);
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if focusforge_core::gpu::in_device_call() {
            focusforge_core::gpu::defer_panic_report(Box::new(|| {
                REPORTED.store(true, Ordering::SeqCst);
            }));
        } else {
            previous(info);
        }
    }));
    // SAFETY: the only test in this binary, so no other thread reads the
    // environment while it is set.
    unsafe {
        std::env::set_var("FF_FORCE_DEVICE_LOST_IN_UPLOAD", "1");
    }

    let outcome = backend.warp_fuse_tile(
        &stack,
        (width, height),
        &TransformSlots::from(transforms.as_slice()),
        rect,
        rect,
        spp,
        FuseMethod::Laplacian {
            levels: LEVELS,
            range_projection: None,
        },
    );

    match outcome {
        Err(AlgorithmError::Failed { detail, .. }) => assert!(
            detail.contains("graphics device lost"),
            "the error must name the device loss, got {detail}"
        ),
        other => panic!("a loss inside the upload must be a tile error, got {other:?}"),
    }
    assert!(shared.lost());
    assert!(
        !REPORTED.load(Ordering::SeqCst),
        "a confirmed loss leaves no panic report"
    );
}
