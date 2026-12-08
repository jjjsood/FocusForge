// SPDX-License-Identifier: GPL-3.0-only

//! Its own test binary: a counting `#[global_allocator]` is process-wide, so it
//! must not share a binary with other tests. The count is per thread, so the
//! test runner's own threads cannot inflate it. Counting allocations requires the
//! `unsafe` `GlobalAlloc` trait in `common/counting_alloc.rs`.
#![allow(unsafe_code)]

use std::cell::Cell;

use focusforge_core::retouch::blend::detail_output;
use focusforge_core::tile::Rect;

#[path = "common/counting_alloc.rs"]
mod counting_alloc;
use counting_alloc::ALLOCATIONS;

#[global_allocator]
static ALLOCATOR: counting_alloc::PerThread = counting_alloc::PerThread;

/// Tier: synthetic; layer: core integration (own binary).
#[test]
fn detail_output_allocates_two_buffers_per_blur() {
    for p in [1u32, 16] {
        for spp in [1usize, 3] {
            // `at` with 3p of context on every side, as a Detail stroke reads.
            let at = Rect::new(3 * p, 3 * p, 7 * p + 5, 5 * p + 3);
            let held = Rect::new(0, 0, at.width + 6 * p, at.height + 6 * p);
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
