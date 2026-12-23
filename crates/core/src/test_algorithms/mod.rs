// SPDX-License-Identifier: GPL-3.0-only

//! Two test-only algorithms, listed by [`crate::registry`] beside the real
//! ones, the [`Renamed`] wrapper, the in-memory [`MemStack`] tile reader and
//! the [`noisy_ring`] stack.
//!
//! Gated behind the `test-algorithms` feature rather than `#[cfg(test)]`, so
//! the tests of dependent crates resolve them too.

mod dummy_align;
mod dummy_stack;
pub mod noisy_ring;
mod renamed;
pub mod stage_cache_fixtures;

pub use crate::io::MemStack;
pub(crate) use dummy_align::DummyAlign;
pub(crate) use dummy_stack::DummyStack;
pub use renamed::Renamed;
