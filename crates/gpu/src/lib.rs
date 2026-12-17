// SPDX-License-Identifier: GPL-3.0-only

// Doc links to `pub(crate)` items resolve: this crate's docs are always
// built with `--document-private-items`.
#![allow(rustdoc::private_intra_doc_links)]

//! The GPU path: the same kernels `crates/core` runs on the CPU, in WGSL,
//! reached from `crates/core` through
//! [`focusforge_core::gpu::TileBackend`], never the other way around
//! (`crates/core` has no `wgpu` dependency).
//!
//! **wgpu major pin.** `wgpu` is pinned to the 30 series because Slint 1.19.1's
//! `unstable-wgpu-30` feature provides its zero-copy `wgpu::Texture` import:
//! the GUI hands Slint the device from \[device\], so the composite never
//! round-trips through the CPU. The major moves only with Slint's;
//! `deny.toml` bans a second `wgpu` major in the lockfile by name.
//!
//! **WGSL loading convention.** Every kernel in this crate is an
//! `include_str!` of a sibling `.wgsl` file passed to
//! `wgpu::ShaderSource::Wgsl`, never a string literal -- see
//! \[warp_bicubic.wgsl\] via \[warp\].
//!
//! `wgpu` is optional (`gpu = ["dep:wgpu", "dep:thiserror"]`): [`pack`],
//! [`warp_coords`], [`budget`] and [`limits`] compile without it;
//! inside [`limits`], only what names a `wgpu` type is gated.

/// Which path a stack run asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceRequest {
    /// The device on a discrete adapter; on an integrated one, whichever path
    /// measures faster for the run.
    Measured,
    /// The CPU path, without measuring.
    Cpu,
    /// The GPU path, without measuring; an error when no adapter is usable.
    Gpu,
}

pub mod budget;
pub mod limits;
pub mod pack;
pub mod warp_coords;

#[cfg(feature = "gpu")]
pub mod blend;
#[cfg(feature = "gpu")]
pub mod device;
#[cfg(feature = "gpu")]
pub mod device_choice;
/// The display kernel: a 16-to-8-bit reduction with ordered dither and no
/// tone curve, the display texture Slint imports, and the one readback
/// path that exists only for the parity test.
#[cfg(feature = "gpu")]
pub mod display;
#[cfg(feature = "gpu")]
pub(crate) mod ecc;
#[cfg(feature = "gpu")]
pub mod errors;
#[cfg(feature = "gpu")]
pub mod fuse;
#[cfg(feature = "gpu")]
pub mod harness;
#[cfg(feature = "gpu")]
pub(crate) mod pipeline;
#[cfg(feature = "gpu")]
pub mod stack_tile;
#[cfg(feature = "gpu")]
pub mod transfer;
#[cfg(feature = "gpu")]
pub mod vram;
#[cfg(feature = "gpu")]
pub mod warp;
