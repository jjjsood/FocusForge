// SPDX-License-Identifier: GPL-3.0-only

//! Its own binary because it destroys the shared device
//! (`SharedDevice::force_loss`); see `compute_loss_in_flight.rs`.

#![cfg(feature = "gpu-tests")]
#![allow(unsafe_code)]

use focusforge_gpu::device::{GpuError, shared_device_or_skip};
use focusforge_gpu::transfer::{download_buffer, upload_f32};

/// A device lost between a readback's map and its read of the mapped range is
/// an error of that readback, not a panic, and the device then reports itself
/// lost.
#[test]
fn readback_after_loss() {
    let Some(shared) = shared_device_or_skip() else {
        return;
    };
    // SAFETY: the only test in this binary, so no other thread reads the
    // environment while it is set.
    unsafe {
        std::env::set_var("FF_FORCE_DEVICE_LOST_IN_READBACK", "1");
    }
    // 1000 bytes: not a multiple of any tile size.
    let buffer = upload_f32(shared.device(), shared.queue(), &[1.0; 250])
        .expect("the upload fits the device");

    let outcome = download_buffer(shared.device(), shared.queue(), &buffer, 1000);

    assert!(
        matches!(outcome, Err(GpuError::Readback { .. })),
        "a loss inside the readback must be a Readback error, got {outcome:?}"
    );
    assert!(shared.lost());
}
