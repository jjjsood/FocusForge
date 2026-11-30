// SPDX-License-Identifier: GPL-3.0-or-later

//! The only place a display texture is copied back to the host. The parity
//! tests and the canvas test helpers read it; `crates/gui` never maps or
//! copies a display texture back at run time.

use super::DisplayTexture;
use crate::device::GpuError;
use crate::pipeline::submit;
use crate::transfer::{WAIT_TIMEOUT, collect_staging, create_staging_buffer};

/// Reads `target`'s full extent back as RGBA8 bytes, row-major. Any width
/// works: rows are padded to `wgpu::COPY_BYTES_PER_ROW_ALIGNMENT` on the
/// copy and the padding is stripped on read. `Err(GpuError::Readback)` if the
/// wait on the copy fails or times out, the map fails, or the device is lost
/// before the mapped range is read.
pub fn read_display_texture(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    target: &DisplayTexture,
) -> Result<Vec<u8>, GpuError> {
    let width = target.width();
    let height = target.height();
    let unpadded_bytes_per_row = width * 4;
    let padded_bytes_per_row =
        unpadded_bytes_per_row.next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
    let byte_len = (padded_bytes_per_row * height) as u64;

    let staging =
        create_staging_buffer(device, byte_len, "focusforge-gpu-display-readback-staging");

    let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
        label: Some("focusforge-gpu-display-readback-encoder"),
    });
    encoder.copy_texture_to_buffer(
        target.texture().as_image_copy(),
        wgpu::TexelCopyBufferInfo {
            buffer: &staging,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(padded_bytes_per_row),
                rows_per_image: Some(height),
            },
        },
        wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
    );
    let submission = submit(queue, encoder);
    let padded = collect_staging(device, &staging, byte_len, submission, WAIT_TIMEOUT)?;

    let mut out = Vec::with_capacity((unpadded_bytes_per_row * height) as usize);
    for row in 0..height as usize {
        let start = row * padded_bytes_per_row as usize;
        let end = start + unpadded_bytes_per_row as usize;
        out.extend_from_slice(&padded[start..end]);
    }
    Ok(out)
}
