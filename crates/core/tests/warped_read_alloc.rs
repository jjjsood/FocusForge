// SPDX-License-Identifier: GPL-3.0-or-later

//! Its own test binary: a counting `#[global_allocator]` is process-wide, so it
//! must not share a binary with other tests. The count is per thread, so the
//! test runner's own threads cannot inflate it. Counting allocations requires the
//! `unsafe` `GlobalAlloc` trait below.
#![allow(unsafe_code)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use focusforge_core::algorithm::{AlgorithmError, TileReader};
use focusforge_core::align::{SourceFootprint, Transform, WarpingReader};
use focusforge_core::tile::Rect;
use focusforge_core::timing::{enable_trace_accounting, timing_snapshot};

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

const FRAME: (u32, u32) = (200, 160);
const SPP: u32 = 3;

/// A whole frame held in memory: a read copies its rect and allocates nothing.
struct InMemory(Vec<u16>);

impl TileReader for InMemory {
    fn read_tile_into(
        &self,
        _frame: usize,
        rect: Rect,
        out: &mut [u16],
    ) -> Result<(), AlgorithmError> {
        let spp = SPP as usize;
        let stride = FRAME.0 as usize * spp;
        let row = rect.width as usize * spp;
        for (y, dst) in (rect.y..rect.y + rect.height).zip(out.chunks_exact_mut(row)) {
            let start = y as usize * stride + rect.x as usize * spp;
            dst.copy_from_slice(&self.0[start..start + row]);
        }
        Ok(())
    }
}

/// The allocations this thread makes and the copies counted while `read` runs.
fn measure<T>(read: impl FnOnce() -> T) -> (T, usize, u64, u64) {
    let before = timing_snapshot().expect("enabled accounting");
    let allocations = ALLOCATIONS.with(Cell::get);
    let value = read();
    let allocations = ALLOCATIONS.with(Cell::get) - allocations;
    let after = timing_snapshot().expect("enabled accounting");
    (
        value,
        allocations,
        after.copy_operations - before.copy_operations,
        after.copy_bytes - before.copy_bytes,
    )
}

/// Whether some pixel centre of `rect` maps outside the frame, decided per
/// pixel and independently of the read.
fn partly_uncovered(t: &Transform, rect: Rect) -> bool {
    (rect.y..rect.y + rect.height).any(|y| {
        (rect.x..rect.x + rect.width).any(|x| {
            t.map_point(f64::from(x), f64::from(y))
                .is_none_or(|(sx, sy)| {
                    !(0.0..=f64::from(FRAME.0 - 1)).contains(&sx)
                        || !(0.0..=f64::from(FRAME.1 - 1)).contains(&sy)
                })
        })
    })
}

/// Tier: synthetic; layer: core integration (own binary).
#[test]
fn warped_read_writes_into_out_without_copy_or_fresh_buffers() {
    enable_trace_accounting();
    let pixels = (FRAME.0 * FRAME.1 * SPP) as usize;
    let inner = InMemory(
        (0..pixels)
            .map(|i| (i as u32).wrapping_mul(2_654_435_761).rotate_right(16) as u16)
            .collect(),
    );
    let transforms = [
        ("translation", Transform::translation(3.37, -2.61)),
        (
            "rotation with scale",
            Transform::similarity(1.05, 0.12, -4.0, 6.0),
        ),
        (
            "projective",
            Transform::projective([
                [1.01, 0.02, 1.5],
                [-0.015, 0.99, -2.0],
                [0.0004, 0.0003, 1.0],
            ]),
        ),
        ("clamped left and top", Transform::translation(-9.5, -11.25)),
        (
            "clamped right and bottom",
            Transform::translation(12.5, 14.75),
        ),
        ("pixels uncovered", Transform::translation(25.5, 60.25)),
        ("outside", Transform::translation(0.0, 500.0)),
    ];

    let identity = WarpingReader::new(&inner, FRAME, SPP, vec![Transform::identity()]);
    let mut out = vec![0u16; 64 * 64 * SPP as usize];
    let rect = Rect {
        x: 10,
        y: 10,
        width: 64,
        height: 64,
    };
    let (_, allocations, _, _) = measure(|| identity.read_tile_into(0, rect, &mut out).unwrap());
    assert_eq!(allocations, 0, "the read path itself allocates nothing");

    let mut seen = [0usize; 3];
    for (name, t) in transforms {
        let reader = WarpingReader::new(&inner, FRAME, SPP, vec![t]);
        for size in [64u32, 48, 37] {
            let (w, h) = FRAME;
            for (x, y) in [
                ((w - size) / 2, (h - size) / 2),
                (0, 0),
                (w - size, h - size),
            ] {
                let rect = Rect {
                    x,
                    y,
                    width: size,
                    height: size,
                };
                let label = format!("{name}, {rect:?}");
                let mut out = vec![1u16; (size * size * SPP) as usize];
                let (coverage, allocations, copies, copy_bytes) =
                    measure(|| reader.read_tile_coverage_into(0, rect, &mut out).unwrap());
                assert_eq!((copies, copy_bytes), (0, 0), "{label}: no copy");
                let outside = matches!(
                    t.source_footprint(rect, FRAME).unwrap(),
                    SourceFootprint::Outside
                );
                let partly = partly_uncovered(&t, rect);
                assert_eq!(coverage.is_some(), partly, "{label}: coverage");
                let expected = if outside {
                    // The all-uncovered mask the read returns, and no source.
                    seen[2] += 1;
                    1
                } else if partly {
                    // The source buffer and the mask.
                    seen[1] += 1;
                    2
                } else {
                    // The source buffer alone.
                    seen[0] += 1;
                    1
                };
                assert_eq!(allocations, expected, "{label}: allocations");
            }
        }
    }
    assert!(
        seen.iter().all(|&n| n > 0),
        "fully covered, partly uncovered and outside reads all ran: {seen:?}"
    );
}
