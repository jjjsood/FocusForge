// SPDX-License-Identifier: GPL-3.0-only

//! Zero-decode TIFF reading.
//!
//! `Compression = 1` means every row's bytes sit at a computable file
//! offset, so a tile can be sliced straight out of an `mmap` with no
//! decompression at all, and the OS page cache becomes the tile cache. This
//! is why [`TiffStack::open_files`] parses headers only, and why
//! [`TiffStack::read_tile_into`] and its variants are the *only* way pixels
//! come out of a frame.
//!
//! Never add a convenience that assembles a whole frame from tiles. Tiling
//! is not a fallback here — the reference stack (61 frames at ~33 GB as
//! `f32`, before pyramid levels) does not fit in memory, so a "just load the
//! frame" method is not a shortcut, it is a way to run out of RAM.

mod capture_info;
mod error;
mod frame;
mod frame_cache;
mod frame_set;
mod grouping;
mod jpeg;
mod makernote;
mod mem_stack;
mod metadata;
mod orientation;
mod paths;
pub mod raw;
#[cfg(feature = "test-algorithms")]
pub mod test_frames;
pub(crate) mod tiff;

pub use crate::tile::{Rect, Tile};
pub use capture_info::{BodyId, CaptureInfo, MakerNote, capture_info};
pub(crate) use error::cache_refusal_message;
pub use error::{Refusal, TiffError};
pub use frame::{DevelopStore, FrameDesc, FrameError, FrameReader, RawIdentity};
pub use frame_set::{FrameSet, ReaderKind, classify_header, open_frame_set, open_frame_set_with};
pub use grouping::{
    Boundary, CaptureTime, Confidence, DeviceChange, ExposureChange, GROUP_GAP, Group,
    GroupSequence, GroupSignal, Proposal, SplitReason, capture_time, one_group,
    parse_exif_datetime, propose, propose_with_progress,
};
pub use jpeg::{JpegError, JpegStack};
pub use makernote::{SequenceKind, SequenceMark};
pub use mem_stack::MemStack;
pub(crate) use metadata::{
    IccOrigin, MetadataPlan, XMP_APP1_HEADER, dng_entries, exif_blob, icc_tag_entry,
    iptc_tag_entry, photoshop_iptc_segment, resolve_plan, set_entry, xmp_tag_entry,
};
pub use metadata::{MetadataTags, SourceKind, SourceMetadata, TagEntry, read_source_metadata};
pub use paths::{
    DNG_EXTENSIONS, JPEG_EXTENSIONS, PNG_EXTENSIONS, RAW_EXTENSIONS, TIFF_EXTENSIONS,
    all_frame_paths, frame_paths_for_extensions, has_extension,
};
pub use raw::{
    DEFAULT_RAW_CACHE_BYTES, DevelopedStore, ParseRawPrecisionError, RawError, RawMetadata,
    RawPrecision, RawStack,
};
pub use tiff::decoded::{CacheStats, DecodedTiffStack};
pub use tiff::header::{ByteOrder, TiffHeader};
pub use tiff::segment::{DecodedSegment, SegmentOrigin};
#[cfg(feature = "test-algorithms")]
pub use tiff::segment::{TiffSegmentDecoder, TiffSegmentReader};
#[cfg(feature = "test-algorithms")]
pub use tiff::stack::frame_paths;
pub use tiff::stack::{COMPOSITE_FILENAME, TiffStack, ZMAP_FILENAME, is_frame_path};
pub use tiff::writer::{StripCompression, StripSpec, StripWriter, TiffSpec, TiffWriter};

/// Map `path` read-only for the lifetime of the returned [`memmap2::Mmap`].
///
/// Mapping a file that changes while mapped is undefined behavior (memmap2 0.9.11, <https://docs.rs/memmap2/0.9.11/memmap2/struct.Mmap.html>).
/// Callers map only files nothing writes again: a TIFF frame, or a
/// developed-frame file this process wrote once and closed.
#[allow(unsafe_code)]
pub(crate) fn map_read_only(path: &std::path::Path) -> std::io::Result<memmap2::Mmap> {
    let file = std::fs::File::open(path)?;
    // SAFETY: every caller maps a file that nothing writes while a mapping
    // of it is alive, as the doc comment above requires.
    unsafe { memmap2::Mmap::map(&file) }
}
