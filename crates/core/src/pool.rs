// SPDX-License-Identifier: GPL-3.0-or-later

//! What every thread pool this crate builds does with a panic rayon cannot
//! hand back to a caller, and the loop that never fans out over a pool from
//! one of its workers.

use rayon::prelude::*;
use std::any::Any;

/// Runs `op(index, chunk)` over the `chunk_len`-element chunks of `out`, in
/// parallel, except on a rayon worker: there the chunks run in order on the
/// calling thread. A worker that waits for another worker's share of a
/// fan-out runs queued jobs of its pool meanwhile, and a tile job holds an
/// admission permit that such a job may be waiting for; work reachable from a
/// tile body calls this instead of a parallel iterator. The first error wins.
pub(crate) fn for_each_chunk_mut<T: Send, E: Send>(
    out: &mut [T],
    chunk_len: usize,
    op: impl Fn(usize, &mut [T]) -> Result<(), E> + Sync,
) -> Result<(), E> {
    if rayon::current_thread_index().is_some() {
        out.chunks_mut(chunk_len)
            .enumerate()
            .try_for_each(|(index, chunk)| op(index, chunk))
    } else {
        out.par_chunks_mut(chunk_len)
            .enumerate()
            .try_for_each(|(index, chunk)| op(index, chunk))
    }
}

/// Records a panic on a pool worker. Without a handler, such a panic --
/// one raised in work rayon cannot propagate, as `spawn` cannot -- aborts
/// the process with nothing said about it.
pub(crate) fn log_worker_panic(payload: Box<dyn Any + Send>) {
    tracing::error!(
        target: "focusforge_core",
        payload = %payload_text(&*payload),
        "a worker thread panicked"
    );
}

/// A panic payload as text: the `&str` and `String` forms a `panic!`
/// produces, and a fixed stand-in for anything else.
fn payload_text(payload: &(dyn Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "unknown panic payload".to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn payload_text_reads_both_panic_payload_shapes() {
        assert_eq!(payload_text(&"literal message"), "literal message");
        assert_eq!(payload_text(&format!("formatted {}", 7)), "formatted 7");
        assert_eq!(payload_text(&7_u32), "unknown panic payload");
    }
}
