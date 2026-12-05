// SPDX-License-Identifier: GPL-3.0-or-later

//! `manifest.json`: the one entry every reader of a project opens first.
//!
//! Two format commitments live in this file's field set -- the blob `kind`
//! and `hash_algorithm` naming the hash rather than leaving it implied --
//! each with its own test in `crates/core/tests/project_format.rs`.
//!
//! **Open refuses, it does not default.** A manifest missing a required
//! field fails deserialization.
//! `deny_unknown_fields` is deliberately absent.
//!
//! The one exception to that rule is `format_version`: a manifest without it
//! (or with `null`) is read as format 1, and 0 opens too. A version above
//! `FORMAT_VERSION` (3) is refused before the rest of the manifest is decoded,
//! so a newer manifest whose other fields changed still gets the version
//! message. The field is written as 2 when the history holds a stroke
//! painted from a checkpoint or with a non-default mode or opacity
//! ([`required_format_version`]), and as 3 when the sources are RAW frames
//! developed at half precision; a project without one carries no field, and
//! a stored version is never lowered.
//!
//! `raw_precision` records the sample width a RAW project's sources are
//! developed at; a manifest without it reads as full precision. Half
//! precision comes with format 3, so a build that reads every RAW source at
//! full precision refuses the project rather than render it off by a few
//! levels. A full-precision project keeps the version its history needs.

use serde::{Deserialize, Serialize};

use super::blob::FileStamp;
use super::capture_log::PositionProvenance;
use super::checkpoint::{BrushMode, History, Op, StrokeSource};
use crate::align::Registration;
use crate::io::RawPrecision;
use crate::params::ParamValues;
use crate::tile::{Rect, SampleFormat};

/// The highest project format version this build reads.
pub(crate) const FORMAT_VERSION: u32 = 3;

/// Only the version of a `manifest.json`, read before the full decode.
#[derive(Deserialize)]
pub(super) struct FormatProbe {
    #[serde(default)]
    pub format_version: Option<u32>,
    #[serde(default)]
    pub raw_precision: Option<serde_json::Value>,
}

/// A project's `manifest.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Manifest {
    /// `"FocusForge <CARGO_PKG_VERSION>"`.
    pub producer: String,
    /// Unix seconds, UTC. Not a formatted timestamp: the workspace has no
    /// date crate, and a display string is derivable from it.
    pub created_at: i64,
    /// The hash algorithm is *named*, not implied.
    pub hash_algorithm: String,
    /// A blake3 content hash over the frame count and every source's own
    /// content hash -- deliberately **not** the cheap header-only
    /// [`crate::job::StackFingerprint`]. The two are different values by
    /// design.
    pub stack_fingerprint: String,
    pub algorithm: String,
    pub params: ParamValues,
    /// `None` when the run was `--no-align`.
    pub align: Option<AlignRecord>,
    /// Every frame's transform and the applied crop, so a frame can be read
    /// "as fused" without re-deriving either.
    pub registration: Registration,
    pub sources: Vec<SourceRef>,
    pub composite: PlaneRef,
    pub zmap: PlaneRef,
    pub blobs: Vec<BlobRecord>,
    pub metrics: Metrics,
    /// The head checkpoint's id, i.e. `checkpoints/<id>.json`. The rest of
    /// the chain, if any, is reached by walking
    /// [`super::checkpoint::Checkpoint::parent`] from there.
    pub checkpoint: String,
    /// The project format this manifest's project needs a reader to know, set
    /// only when it is above 1 (a checkpoint-sourced stroke, a non-default
    /// stroke mode or opacity); see [`required_format_version`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format_version: Option<u32>,
    /// The sample width the RAW sources are developed at; absent for a
    /// project not made from RAW frames and for one saved without it. Read it
    /// through [`Self::raw_precision`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_precision: Option<RawPrecision>,
}

impl Manifest {
    /// The precision this project's RAW sources are developed at: the
    /// recorded one, full precision when none is recorded.
    pub fn raw_precision(&self) -> RawPrecision {
        self.raw_precision.unwrap_or(RawPrecision::F32)
    }
}

/// The project format version `history` needs: 2 when any listed checkpoint
/// holds a stroke painted from a checkpoint, or with a mode other than normal
/// or an opacity other than `1.0` (the strokes whose serialized form an older
/// reader cannot take), else 1.
pub fn required_format_version(history: &History) -> u32 {
    let needs_two = history.all().into_iter().flat_map(|c| &c.ops).any(|op| {
        let Op::BrushStroke {
            source,
            mode,
            opacity,
            ..
        } = op;
        matches!(source, StrokeSource::Checkpoint(_))
            || *mode != BrushMode::Normal
            || *opacity != 1.0
    });
    if needs_two { 2 } else { 1 }
}

/// The alignment half of a run, recorded so a project says how its frames
/// were registered without re-deriving it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AlignRecord {
    pub algorithm: String,
    pub params: ParamValues,
    /// Index into [`Manifest::sources`] of the reference frame.
    pub reference: usize,
}

/// Where one payload plane lives and what shape it has. The blob holds the
/// **raw pixel plane**, never the finished TIFF: the composite TIFF's
/// `ImageDescription` embeds `CARGO_PKG_VERSION`, so storing the TIFF would
/// degrade content-addressing into version-addressing.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlaneRef {
    /// The content hash, i.e. `blobs/<hash>.zst`.
    pub blob: String,
    pub width: u32,
    pub height: u32,
    /// 3 for the composite, 1 for the Z-Map.
    pub samples_per_pixel: u32,
    /// Declared, never assumed: a content-addressed store whose bytes have
    /// an undeclared endianness is one big-endian producer away from two
    /// hashes for one image.
    pub byte_order: ByteOrderTag,
    /// The exact `ImageDescription` an export of this plane writes into the
    /// TIFF's IFD.
    pub description: String,
    /// The source-frame count. Z-Map meaning; carried on both planes so
    /// there is one shape rather than two.
    pub frame_count: u32,
}

/// The byte order of a blob's raw `u16` samples.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ByteOrderTag {
    Little,
    Big,
}

/// One content-addressed blob. The blob-kind commitment is [`Self::kind`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BlobRecord {
    /// blake3 of the **uncompressed** bytes, hex -- this blob's own entry
    /// name, `blobs/<hash>.zst`.
    pub hash: String,
    /// Commitment 2. Never `#[serde(default)]`: a record without it is
    /// refused on open rather than silently read as `full`.
    pub kind: BlobKind,
    /// `"zstd"`.
    pub compression: String,
    pub uncompressed_len: u64,
    pub compressed_len: u64,
}

/// What a blob contains. `#[non_exhaustive]` so a future variant can be
/// added without breaking existing matches.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[non_exhaustive]
pub enum BlobKind {
    /// Little-endian `u16` samples.
    Full,
    /// Little-endian `f32` samples on the 16-bit scale, unclipped.
    FullF32,
}

impl BlobKind {
    /// The sample type the blob's bytes hold.
    pub fn sample_format(self) -> SampleFormat {
        match self {
            BlobKind::Full => SampleFormat::U16,
            BlobKind::FullF32 => SampleFormat::F32,
        }
    }
}

/// One source frame, referenced -- never embedded.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SourceRef {
    /// Relative to the project's own directory when the frame is a
    /// descendant of it, otherwise the absolute path as it was given.
    pub path: String,
    pub resolution: SourceResolution,
    /// blake3 of the whole file.
    pub hash: String,
    pub bytes: u64,
    /// Modification time when the hash was taken, nanoseconds since the Unix
    /// epoch.
    pub modified_ns: u64,
    /// `[device, inode]` when the hash was taken; `None` where the platform
    /// has no stable file id.
    pub file_id: Option<[u64; 2]>,
    /// Where the rail stood when this frame was shot; `None` for a frame
    /// without a capture log entry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capture: Option<SourceCapture>,
}

/// A frame's physical position from the capture log. Metadata only: it never
/// enters the stack fingerprint or any plane.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceCapture {
    /// Rail position in nanometres.
    pub position_nm: i64,
    pub provenance: PositionProvenance,
    /// A second axis (for example a turntable angle) when the run logged one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub second_axis: Option<SecondAxisValue>,
}

/// An integer position on a second axis, with the unit it is counted in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecondAxisValue {
    pub value: i64,
    pub unit: String,
}

impl SourceRef {
    /// The file stamp this record's hash was taken at.
    pub fn stamp(&self) -> FileStamp {
        FileStamp {
            bytes: self.bytes,
            modified_ns: self.modified_ns,
            file_id: self.file_id,
        }
    }
}

/// How [`SourceRef::path`] should be read. "Relative" means **descendant of
/// the project's own directory**: a naive "any two paths have some
/// relative form via `../`" reading would make the unresolvable state
/// unreachable on Linux.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SourceResolution {
    Relative,
    AsGiven,
}

/// The sharpness numbers a run can honestly fill, and the window they were
/// measured over.
///
/// All three are `Option` because a run may legitimately not have measured
/// them. [`Self::lapvar_window`] is what keeps the manifest honest: the
/// numbers are `crate::fuse::metrics::laplacian_variance` over **a named
/// central window**, applied identically to the composite and to every
/// source frame, not over a whole assembled frame -- which
/// `crate::io`'s standing rule forbids and which would cost a second full
/// stack read. `None` means the whole plane. Dividing them, rendering them and
/// scanning a directory of projects are [`super::review`]'s job.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct Metrics {
    pub composite_lapvar: Option<f64>,
    pub max_input_lapvar: Option<f64>,
    pub lapvar_window: Option<Rect>,
}
