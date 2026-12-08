// SPDX-License-Identifier: GPL-3.0-only

//! Counting allocators for the allocation-measuring test binaries. A binary
//! includes this file with `#[path]` and installs one of the two allocators as
//! its `#[global_allocator]`; it is not part of `common/mod.rs`, which most
//! test binaries compile. Implementing the `unsafe` `GlobalAlloc` trait needs
//! the including binary to carry `#![allow(unsafe_code)]`.
#![allow(dead_code)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Live heap bytes of the whole process.
pub static LIVE: AtomicUsize = AtomicUsize::new(0);
/// Highest value [`LIVE`] reached since the last [`reset_peak`].
pub static PEAK: AtomicUsize = AtomicUsize::new(0);

/// Starts a new peak reading at the current live size.
pub fn reset_peak() {
    PEAK.store(LIVE.load(Ordering::SeqCst), Ordering::SeqCst);
}

/// The peak live size since [`reset_peak`], in absolute bytes.
pub fn peak_since_reset() -> usize {
    PEAK.load(Ordering::SeqCst)
}

/// Tracks [`LIVE`] and [`PEAK`] across every thread of the process.
pub struct ProcessWide;

// SAFETY: delegates every operation straight to `System`, the platform
// allocator that is already sound; the only addition is byte-counting
// bookkeeping around each call, which touches no allocation itself.
unsafe impl GlobalAlloc for ProcessWide {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: `layout` is exactly what the caller of `GlobalAlloc::alloc`
        // must already guarantee is valid; forwarded unchanged to `System`.
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            let cur = LIVE.fetch_add(layout.size(), Ordering::SeqCst) + layout.size();
            PEAK.fetch_max(cur, Ordering::SeqCst);
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: same contract as `alloc` above, forwarded unchanged.
        unsafe { System.dealloc(ptr, layout) };
        LIVE.fetch_sub(layout.size(), Ordering::SeqCst);
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: same contract as `alloc` above, forwarded unchanged.
        let new_ptr = unsafe { System.realloc(ptr, layout, new_size) };
        if !new_ptr.is_null() {
            if new_size >= layout.size() {
                let delta = new_size - layout.size();
                let cur = LIVE.fetch_add(delta, Ordering::SeqCst) + delta;
                PEAK.fetch_max(cur, Ordering::SeqCst);
            } else {
                let delta = layout.size() - new_size;
                LIVE.fetch_sub(delta, Ordering::SeqCst);
            }
        }
        new_ptr
    }
}

thread_local! {
    /// Calls to `alloc`, `alloc_zeroed` and `realloc`.
    pub static ALLOCATIONS: Cell<usize> = const { Cell::new(0) };
    /// Bytes requested: the size on an allocation, the growth on a `realloc`.
    pub static ALLOCATED: Cell<usize> = const { Cell::new(0) };
    /// The largest single request: the size on an allocation, the new size on
    /// a `realloc`.
    pub static LARGEST: Cell<usize> = const { Cell::new(0) };
    /// Allocations (`alloc`, `alloc_zeroed`) of at least [`LARGE_THRESHOLD`]
    /// bytes.
    pub static LARGE_ALLOCATIONS: Cell<usize> = const { Cell::new(0) };
    /// Size from which an allocation counts into [`LARGE_ALLOCATIONS`]; the
    /// default counts none.
    pub static LARGE_THRESHOLD: Cell<usize> = const { Cell::new(usize::MAX) };
    /// Live heap bytes of the thread, signed because a block can be freed on
    /// a thread other than the one that allocated it.
    pub static LIVE_BYTES: Cell<isize> = const { Cell::new(0) };
    /// Highest value [`LIVE_BYTES`] reached; a measurement sets it to the
    /// live size when it starts.
    pub static PEAK_BYTES: Cell<isize> = const { Cell::new(0) };
}

fn grow(bytes: usize) {
    LIVE_BYTES.with(|live| {
        live.set(live.get() + bytes as isize);
        PEAK_BYTES.with(|peak| peak.set(peak.get().max(live.get())));
    });
}

fn count_request(size: usize, new_bytes: usize) {
    ALLOCATIONS.with(|n| n.set(n.get() + 1));
    ALLOCATED.with(|n| n.set(n.get() + new_bytes));
    LARGEST.with(|largest| largest.set(largest.get().max(size)));
}

fn count_fresh(size: usize) {
    count_request(size, size);
    if size >= LARGE_THRESHOLD.with(Cell::get) {
        LARGE_ALLOCATIONS.with(|n| n.set(n.get() + 1));
    }
    grow(size);
}

/// Keeps every counter above per thread, so the test runner's own threads
/// cannot disturb a reading taken on the measuring thread.
pub struct PerThread;

// SAFETY: every operation is forwarded to `System`; the only addition is
// thread-local counter updates that allocate nothing.
unsafe impl GlobalAlloc for PerThread {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count_fresh(layout.size());
        // SAFETY: `layout` is what the caller of `GlobalAlloc::alloc` must
        // already guarantee; forwarded unchanged.
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        count_fresh(layout.size());
        // SAFETY: same contract as `alloc`, forwarded unchanged.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE_BYTES.with(|live| live.set(live.get() - layout.size() as isize));
        // SAFETY: same contract as `alloc`, forwarded unchanged.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        count_request(new_size, new_size.saturating_sub(layout.size()));
        LIVE_BYTES.with(|live| {
            live.set(live.get() + new_size as isize - layout.size() as isize);
            PEAK_BYTES.with(|peak| peak.set(peak.get().max(live.get())));
        });
        // SAFETY: same contract as `alloc`, forwarded unchanged.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}
