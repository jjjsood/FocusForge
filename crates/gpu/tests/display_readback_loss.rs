// SPDX-License-Identifier: GPL-3.0-only

//! Its own binary because it destroys the shared device
//! (`SharedDevice::force_loss`); see `readback_loss.rs`.

#![cfg(feature = "gpu-tests")]
#![allow(unsafe_code)]

use focusforge_gpu::device::{GpuError, shared_device_or_skip};
use focusforge_gpu::display::{DisplayRenderer, DisplayTexture, read_display_texture};

/// A device lost between a display readback's map and its read of the mapped
/// range is an error of that readback, not a panic, and the device then
/// reports itself lost.
#[test]
fn display_readback_after_loss() {
    let Some(shared) = shared_device_or_skip() else {
        return;
    };
    // 5 x 3 pixels: the row is not a multiple of the copy row alignment.
    let (width, height, spp) = (5u32, 3u32, 3u32);
    let samples = vec![1000u16; (width * height * spp) as usize];
    let mut renderer = DisplayRenderer::new(shared.device());
    let target = DisplayTexture::new(shared.device(), width, height);
    renderer
        .render(shared.device(), shared.queue(), &target, &samples, spp, 0)
        .expect("the draw succeeds");
    // SAFETY: the only test in this binary, so no other thread reads the
    // environment while it is set.
    unsafe {
        std::env::set_var("FF_FORCE_DEVICE_LOST_IN_READBACK", "1");
    }

    let outcome = read_display_texture(shared.device(), shared.queue(), &target);

    assert!(
        matches!(outcome, Err(GpuError::Readback { .. })),
        "a loss inside the display readback must be a Readback error, got {outcome:?}"
    );
    assert!(shared.lost());
}
