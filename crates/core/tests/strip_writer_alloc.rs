// SPDX-License-Identifier: GPL-3.0-or-later

//! Its own test binary: a counting `#[global_allocator]` is process-wide. The
//! counter is per thread, so the test runner's own threads cannot disturb it.
//! Counting allocations requires the `unsafe` `GlobalAlloc` trait below.
#![allow(unsafe_code)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::io::{Seek, SeekFrom, Write};

use focusforge_core::io::{StripCompression, StripSpec, StripWriter};

thread_local! {
    static ALLOCATED: Cell<usize> = const { Cell::new(0) };
}

struct CountingAllocator;

fn add(bytes: usize) {
    ALLOCATED.with(|n| n.set(n.get() + bytes));
}

// SAFETY: every operation is forwarded to `System`; the only addition is a
// thread-local counter update that allocates nothing.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        add(layout.size());
        // SAFETY: `layout` is what the caller of `GlobalAlloc::alloc` must
        // already guarantee; forwarded unchanged.
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        add(layout.size());
        // SAFETY: same contract as `alloc`, forwarded unchanged.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: same contract as `alloc`, forwarded unchanged.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        add(new_size.saturating_sub(layout.size()));
        // SAFETY: same contract as `alloc`, forwarded unchanged.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

/// A sink that keeps nothing, so the writer's own allocations are the only ones counted.
struct NullSink(u64);

impl Write for NullSink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 += buf.len() as u64;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Seek for NullSink {
    fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
        if let SeekFrom::Start(at) = pos {
            self.0 = at;
        }
        Ok(self.0)
    }
}

const WIDTH: u32 = 512;
const HEIGHT: u32 = 1000;
const SPP: u32 = 3;
const ROW_BYTES: usize = WIDTH as usize * SPP as usize * 2;
/// Rows per strip under the writer's 1 MiB strip budget: 341, so the image has 3 strips.
const STRIP_BYTES: usize = 341 * ROW_BYTES;

/// Bytes allocated by `write_rows` calls that feed the whole image in bands of `band_rows`.
fn allocated_writing(band_rows: usize) -> usize {
    let mut writer = StripWriter::new(
        NullSink(0),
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
    .expect("header writes to the null sink");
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
