// SPDX-License-Identifier: GPL-3.0-or-later

//! Its own test binary: a counting `#[global_allocator]` is process-wide, so it
//! must not share a binary with other tests. The count is per thread, so the
//! test runner's own threads cannot inflate it. Counting allocations requires the
//! `unsafe` `GlobalAlloc` trait below.
#![allow(unsafe_code)]

mod common;

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::collections::HashMap;

use focusforge_core::align::Registration;
use focusforge_core::project::{BrushMode, Op, Point, StrokeSource};
use focusforge_gui::job;

thread_local! {
    static BYTES: Cell<usize> = const { Cell::new(0) };
}

struct CountingAllocator;

fn count(bytes: usize) {
    BYTES.with(|n| n.set(n.get() + bytes));
}

// SAFETY: delegates every operation straight to `System`; the only addition is
// a thread-local counter bump that itself allocates nothing.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count(layout.size());
        // SAFETY: `layout` is what the caller of `GlobalAlloc::alloc` must
        // already guarantee; forwarded unchanged.
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        count(layout.size());
        // SAFETY: same contract as `alloc`, forwarded unchanged.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: same contract as `alloc`, forwarded unchanged.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        count(new_size);
        // SAFETY: same contract as `alloc`, forwarded unchanged.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

/// Bytes this thread allocates opening a session, its frames already open,
/// that replays `strokes` identical strokes of 1000 path points each over a
/// few pixels, so the paths outweigh everything else the open allocates per
/// stroke.
fn open_bytes(files: &common::RawFiles, strokes: usize) -> usize {
    let path: Vec<Point> = (0..1000)
        .map(|k| Point {
            x: 16 + k % 4,
            y: 10 + k % 3,
        })
        .collect();
    let chain: Vec<Op> = (0..strokes)
        .map(|i| Op::BrushStroke {
            source: StrokeSource::Frame((i % 2) as u16),
            path: path.clone(),
            radius: 4.0,
            softness: 0.3,
            mode: BrushMode::Normal,
            opacity: 0.8,
        })
        .collect();
    let frames = job::FrameSource::Open {
        frames: files.sources.clone(),
        budget: job::host_budget(),
        precision: Default::default(),
    }
    .into_reader()
    .expect("the frames open");
    let before = BYTES.with(Cell::get);
    job::open_edit_session(
        Some(&files.zmap),
        &files.composite,
        job::FrameSource::Reader(frames),
        Registration::default(),
        16,
        Vec::new(),
        chain,
        HashMap::new(),
    )
    .expect("the session opens");
    BYTES.with(Cell::get) - before
}

#[test]
fn session_open_does_not_clone_the_chain_per_op() {
    let files = common::raw_files("session_open_alloc");
    let (n, twice) = (open_bytes(&files, 20), open_bytes(&files, 40));
    let ratio = twice as f64 / n as f64;
    assert!(
        ratio < 3.0,
        "doubling the strokes from 20 to 40 multiplies the bytes the open \
         allocates by {ratio:.2} ({n} -> {twice}), not about 2"
    );
}
