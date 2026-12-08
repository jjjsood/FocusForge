// SPDX-License-Identifier: GPL-3.0-only

//! Two test-only algorithms, listed by [`crate::registry`] beside the real
//! ones, and the in-memory [`MemStack`] tile reader.
//!
//! Gated behind the `test-algorithms` feature rather than `#[cfg(test)]`, so
//! the tests of dependent crates resolve them too.

mod dummy_align;
mod dummy_stack;
mod mem_stack;
pub mod stage_cache_fixtures;

pub(crate) use dummy_align::DummyAlign;
pub(crate) use dummy_stack::DummyStack;
pub use mem_stack::MemStack;
