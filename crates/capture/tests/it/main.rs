// SPDX-License-Identifier: GPL-3.0-only
//! Every integration test of this crate in one binary: one link instead of
//! one per file. Binaries with their own global allocator or required
//! features stay separate files under `tests/`.

mod coverage;
mod folder_watch;
mod profile;
mod search;
mod sequencer;
mod setup;
mod simulator;
mod unfinished;
