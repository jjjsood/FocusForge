// SPDX-License-Identifier: GPL-3.0-or-later

//! The packed-`u32` upload/readback round trip, bit-identical for both an
//! even and an odd sample count.

use focusforge_core::algorithm::TileReader;
use focusforge_core::io::TiffStack;
use focusforge_core::tile::{Rect, Tile};
use focusforge_core::timing::{enable_trace_accounting, timing_snapshot};
use focusforge_gpu::device::shared_device_or_skip;
use focusforge_gpu::pack::{packed_len, unpack_samples};
use focusforge_gpu::transfer::{download_buffer, download_f32, upload_f32, upload_tile};

use crate::common;

#[test]
fn tile_roundtrip_is_bit_identical() {
    let Some(shared) = shared_device_or_skip() else {
        return;
    };
    let device = shared.device();
    let queue = shared.queue();

    // Case 1: a full 512x512x3 frame tile, read through the real fixture
    // reader.
    let stack = TiffStack::open(common::mantis_512_dir()).expect("open mantis-512 fixture");
    let spp = stack.header(0).samples_per_pixel;
    let rect = Rect {
        x: 0,
        y: 0,
        width: 512,
        height: 512,
    };
    let mut samples = vec![0u16; (rect.width * rect.height * spp) as usize];
    let reader: &dyn TileReader = &stack;
    reader
        .read_tile_into(0, rect, &mut samples)
        .expect("read fixture tile");
    assert_roundtrip(device, queue, spp, rect, &samples);

    // Case 2: a 5-sample tile whose packed length is 12 bytes -- a multiple
    // of 4, not of 8, exercising the odd trailing `u16` `map_async` still
    // allows.
    let odd_rect = Rect {
        x: 0,
        y: 0,
        width: 5,
        height: 1,
    };
    let odd_samples: Vec<u16> = vec![1, 2, 3, 4, 65535];
    assert_eq!(packed_len(odd_samples.len()), 12);
    assert_roundtrip(device, queue, 1, odd_rect, &odd_samples);
}

/// On a little-endian host the sample slice already is the packed byte
/// stream, so an upload records no host repack: `u16` tiles of every parity
/// and samples-per-pixel, and `f32` planes.
#[cfg(target_endian = "little")]
#[test]
fn uploads_repack_nothing_on_little_endian() {
    let Some(shared) = shared_device_or_skip() else {
        return;
    };
    let (device, queue) = (shared.device(), shared.queue());
    enable_trace_accounting();
    for (width, height, spp) in [
        (2u32, 2u32, 1u32),
        (3, 3, 1),
        (3, 1, 3),
        (5, 1, 1),
        (7, 3, 4),
    ] {
        let count = (width * height * spp) as usize;
        let samples: Vec<u16> = (0..count)
            .map(|i| (i as u16).wrapping_mul(2579) | 1)
            .collect();
        let tile = Tile {
            rect: Rect {
                x: 0,
                y: 0,
                width,
                height,
            },
            samples_per_pixel: spp,
            samples: samples.clone(),
        };

        let before = timing_snapshot().expect("accounting is enabled");
        let buffer = upload_tile(device, queue, &tile);
        let after = timing_snapshot().expect("accounting is enabled");

        let label = format!("{width}x{height}x{spp}");
        assert_eq!(after.packed_bytes, before.packed_bytes, "{label}: repacked");
        assert_eq!(
            after.upload_bytes - before.upload_bytes,
            packed_len(count) as u64,
            "{label}: upload bytes are the packed length"
        );
        let bytes = download_buffer(device, queue, &buffer, packed_len(count) as u64)
            .expect("download_buffer");
        assert_eq!(
            unpack_samples(&bytes, count),
            samples,
            "{label}: round trip"
        );
        if count % 2 == 1 {
            assert_eq!(
                bytes[bytes.len() - 2..],
                [0, 0],
                "{label}: the odd tail's high half is zero"
            );
        }
    }

    let plane: Vec<f32> = (0..37).map(|i| i as f32 * 0.5 - 3.0).collect();
    let before = timing_snapshot().expect("accounting is enabled");
    let buffer = upload_f32(device, queue, &plane);
    let after = timing_snapshot().expect("accounting is enabled");
    assert_eq!(
        after.packed_bytes, before.packed_bytes,
        "f32 plane repacked"
    );
    let read = download_f32(device, queue, &buffer, plane.len()).expect("download_f32");
    assert_eq!(read, plane, "f32 round trip");
}

fn assert_roundtrip(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    samples_per_pixel: u32,
    rect: Rect,
    samples: &[u16],
) {
    let tile = Tile {
        rect,
        samples_per_pixel,
        samples: samples.to_vec(),
    };

    let buffer = upload_tile(device, queue, &tile);
    let byte_len = packed_len(tile.samples.len()) as u64;
    let bytes = download_buffer(device, queue, &buffer, byte_len).expect("download_buffer");
    let round_tripped = unpack_samples(&bytes, tile.samples.len());

    assert_eq!(
        round_tripped, samples,
        "packed-u32 storage-buffer round trip must be bit-identical"
    );
}
