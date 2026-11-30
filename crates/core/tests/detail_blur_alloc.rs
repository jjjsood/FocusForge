// SPDX-License-Identifier: GPL-3.0-or-later

//! Its own test binary: a counting `#[global_allocator]` is process-wide, so it
//! must not share a binary with other tests. The count is per thread, so the
//! test runner's own threads cannot inflate it. Counting allocations requires the
//! `unsafe` `GlobalAlloc` trait below.
#![allow(unsafe_code)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use focusforge_core::retouch::blend::detail_output;
use focusforge_core::tile::Rect;

thread_local! {
    static ALLOCATIONS: Cell<usize> = const { Cell::new(0) };
}

struct CountingAllocator;

fn count() {
    ALLOCATIONS.with(|n| n.set(n.get() + 1));
}

// SAFETY: delegates every operation straight to `System`; the only addition is
// a thread-local counter bump that itself allocates nothing.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count();
        // SAFETY: `layout` is what the caller of `GlobalAlloc::alloc` must
        // already guarantee; forwarded unchanged.
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        count();
        // SAFETY: same contract as `alloc`, forwarded unchanged.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: same contract as `alloc`, forwarded unchanged.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        count();
        // SAFETY: same contract as `alloc`, forwarded unchanged.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

/// Tier: synthetic; layer: core integration (own binary).
#[test]
fn detail_output_allocates_two_buffers_per_blur() {
    for p in [1u32, 16] {
        for spp in [1usize, 3] {
            // `at` with 3p of context on every side, as a Detail stroke reads.
            let at = Rect {
                x: 3 * p,
                y: 3 * p,
                width: 7 * p + 5,
                height: 5 * p + 3,
            };
            let held = Rect {
                x: 0,
                y: 0,
                width: at.width + 6 * p,
                height: at.height + 6 * p,
            };
            let len = (held.width * held.height) as usize * spp;
            let result: Vec<u16> = (0..len).map(|i| (i * 7919 % 65536) as u16).collect();
            let source: Vec<u16> = (0..len).map(|i| (i * 104_729 % 65536) as u16).collect();
            let mut out = vec![0u16; (at.width * at.height) as usize * spp];

            let before = ALLOCATIONS.with(Cell::get);
            detail_output(p, (held, &result), (held, &source), at, spp, &mut out);
            let allocations = ALLOCATIONS.with(Cell::get) - before;
            assert!(
                allocations <= 4,
                "p {p}, spp {spp}: {allocations} allocations, at most 4"
            );
        }
    }
}
