// SPDX-License-Identifier: GPL-3.0-or-later

//! The soft brush stroke blended over an image from a source frame.

pub mod blend;
pub mod preview;

use crate::tile::Rect;
use crate::zmap::ZMapError;

pub use blend::{
    ModeConditions, footprint, needs_mode_conditions, overlay_colors, overlay_stroke_colors,
    replay_mode_conditions, source_frame, top_source,
};

/// Failures validating a stroke against the fused map's extent and frame count.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum RetouchError {
    /// `source_id` names no frame the map claims to have -- including
    /// [`crate::zmap::NO_SOURCE`], which is no frame to blend from.
    #[error("source_id {source_id} is out of range for a {frame_count}-frame map")]
    SourceOutOfRange { source_id: u16, frame_count: u32 },

    /// `radius` is not finite or is `<= 0.0`.
    #[error("radius {radius} is not a positive finite value")]
    InvalidRadius { radius: f32 },

    /// `softness` is outside `0.0..=1.0` (also true for `NaN`).
    #[error("softness {softness} is not in 0.0..=1.0")]
    InvalidSoftness { softness: f32 },

    /// `opacity` is outside `0 < x <= 1` (also true for `NaN`).
    #[error("opacity {opacity} is not in 0 < x ≤ 1")]
    InvalidOpacity { opacity: f32 },

    /// A stroke's path holds no points.
    #[error("path is empty")]
    EmptyPath,

    /// A stroke is painted from a checkpoint, which this path cannot read.
    #[error("a stroke painted from checkpoint {checkpoint} cannot be rendered here")]
    CheckpointSource { checkpoint: String },

    /// An op other than a brush stroke was handed to this apply path.
    #[error("this op is not supported here")]
    Unsupported,

    /// The tile handed to `apply` is not fully inside the map's extent.
    #[error("tile {tile:?} lies outside the map's extent")]
    TileOutsideMap { tile: Rect },

    /// A sample buffer handed to `apply` does not match its rect's area.
    #[error("sample buffer holds {actual} samples, expected {expected}")]
    TileBufferSize { expected: usize, actual: usize },

    /// A source reader failed to produce a frame's pixels.
    #[error(transparent)]
    Source(#[from] crate::algorithm::AlgorithmError),

    /// Reading a Z-Map failed.
    #[error("reading a Z-Map: {0}")]
    Fused(#[from] ZMapError),
}
