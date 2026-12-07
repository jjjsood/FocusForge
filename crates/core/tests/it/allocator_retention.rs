// SPDX-License-Identifier: GPL-3.0-only

//! `mallopt(M_ARENA_MAX)` only counts for arenas created after it, so the
//! check runs in a child process whose main thread calls the helper before
//! any other thread exists. Reading the program break requires `unsafe`.
#![allow(unsafe_code)]

use focusforge_core::host::limit_allocator_retention;

#[cfg(all(target_os = "linux", target_env = "gnu"))]
const CHILD: &str = "FOCUSFORGE_ALLOCATOR_RETENTION_CHILD";

#[cfg(all(target_os = "linux", target_env = "gnu"))]
const TEST: &str = "allocator_retention::threads_allocate_from_the_main_arena";

#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[test]
fn threads_allocate_from_the_main_arena() {
    if std::env::var_os(CHILD).is_none() {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", TEST, "--test-threads=1", "--nocapture"])
            .env(CHILD, "1")
            .status()
            .unwrap();
        assert!(status.success(), "child process: {status}");
        return;
    }

    assert!(limit_allocator_retention());
    assert!(limit_allocator_retention());

    // glibc serves a spawned thread from a heap it maps itself, far above the
    // program break, unless the arenas are capped at one: then the thread
    // shares the main arena, which lives below the break.
    let block = std::thread::spawn(|| Box::into_raw(Box::new([0u8; 64])) as usize)
        .join()
        .unwrap();
    // SAFETY: `sbrk(0)` only reads the current program break.
    let brk = unsafe { libc::sbrk(0) } as usize;
    assert!(
        block < brk,
        "block {block:#x} lies above the break {brk:#x}"
    );
    // SAFETY: `block` came from `Box::into_raw` of this type just above.
    drop(unsafe { Box::from_raw(block as *mut [u8; 64]) });
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
#[test]
fn helper_reports_false_off_glibc() {
    assert!(!limit_allocator_retention());
}
