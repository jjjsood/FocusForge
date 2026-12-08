// SPDX-License-Identifier: GPL-3.0-only

//! Its own test binary: a counting `#[global_allocator]` is process-wide. The
//! counter is per thread, so the test runner's own threads cannot disturb it.
//! Counting allocations requires the `unsafe` `GlobalAlloc` trait in
//! `common/counting_alloc.rs`.
#![allow(unsafe_code)]

use std::cell::Cell;

use focusforge_core::io::{StripCompression, StripSpec, StripWriter};

#[path = "common/counting_alloc.rs"]
mod counting_alloc;
use counting_alloc::ALLOCATED;

#[global_allocator]
static ALLOCATOR: counting_alloc::PerThread = counting_alloc::PerThread;

const WIDTH: u32 = 512;
const HEIGHT: u32 = 1000;
const SPP: u32 = 3;
const ROW_BYTES: usize = WIDTH as usize * SPP as usize * 2;
/// Rows per strip under the writer's 1 MiB strip budget: 341, so the image has 3 strips.
const STRIP_BYTES: usize = 341 * ROW_BYTES;

/// Bytes allocated by `write_rows` calls that feed the whole image in bands of `band_rows`.
fn allocated_writing(band_rows: usize) -> usize {
    let dir = tempfile::tempdir().expect("scratch dir");
    let mut writer = StripWriter::create(
        &dir.path().join("strips.tif"),
        StripSpec {
            width: WIDTH,
            height: HEIGHT,
            samples_per_pixel: SPP,
            bits_per_sample: 16,
            compression: StripCompression::None,
            description: None,
            metadata: Default::default(),
        },
    )
    .expect("header writes");
    let image = vec![0x5Au8; HEIGHT as usize * ROW_BYTES];
    ALLOCATED.with(|n| n.set(0));
    for band in image.chunks(band_rows * ROW_BYTES) {
        writer.write_rows(band).expect("rows write");
    }
    let allocated = ALLOCATED.with(Cell::get);
    writer.finish().expect("image is complete");
    allocated
}

#[test]
fn uncompressed_strip_written_without_copy() {
    let whole = allocated_writing(HEIGHT as usize);
    assert!(
        whole <= STRIP_BYTES,
        "one call: {whole} bytes allocated, more than one strip ({STRIP_BYTES})"
    );
    let unaligned = allocated_writing(100);
    assert!(
        unaligned <= STRIP_BYTES,
        "bands of 100 rows: {unaligned} bytes allocated, more than one strip ({STRIP_BYTES})"
    );
}
