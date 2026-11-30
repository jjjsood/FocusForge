// SPDX-License-Identifier: GPL-3.0-or-later

use std::collections::HashMap;
use std::fs::File;
use std::io::Write;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::SystemTime;

use half::slice::HalfFloatSliceExt;
use rawler::decoders::{RawDecodeParams, WellKnownIFD};
use rawler::imgop::develop::{Intermediate, ProcessingStep, RawDevelop};
use rawler::imgop::sensor::bayer::superpixel::Superpixel3Channel;
use rawler::imgop::sensor::{Demosaic, SensorType};
use rawler::imgop::xyz::Illuminant;
use rawler::pixarray::{PixF32, RgbF32};
use rawler::rawimage::{CFAConfig, RawImage, RawImageData, RawPhotometricInterpretation};
use rawler::rawsource::RawSource;
use serde::{Deserialize, Serialize};

use super::frame_cache::{CacheFault, CachedFrame, FrameCache, TileFault, check_tile};
use super::grouping::parse_exif_datetime;
use super::{
    DevelopStore, FrameDesc, FrameError, FrameReader, RAW_EXTENSIONS, RawIdentity,
    cache_refusal_message, has_extension,
};
use crate::algorithm::{AlgorithmError, TileReader};
use crate::equalize::UNIT_GAIN;
use crate::pool::for_each_chunk_mut;
use crate::tile::budget::DECODED_CACHE_SHARE_DIVISOR;
use crate::tile::{HostBudget, MemoryBound, Rect, Sample, SampleFormat, ScratchDir, TileError};

mod look;
use look::encode_scaled;
pub use look::{HighlightClip, LookTransform};

/// Default bound for one developed RAW frame and its decode reservation.
pub const DEFAULT_RAW_CACHE_BYTES: u64 = 1024 * 1024 * 1024;

// rawler's peak holds an original u16 mosaic (2 B/pixel), a scaled clone
// (4 B/pixel), the demosaiced f32 RGB (12 B/pixel) and its default-cropped
// copy (12 B/pixel). The cropped pixels are then moved, not copied, into the
// retained frame.
const DECODE_PEAK_BYTES_PER_PIXEL: u64 = 30;

/// Decoder facts available before pixels are developed.
#[derive(Debug, Clone, PartialEq)]
pub struct RawMetadata {
    /// Source file.
    pub path: PathBuf,
    /// Camera make reported by the decoder.
    pub make: String,
    /// Camera model reported by the decoder.
    pub model: String,
    /// Camera body serial when the source exposes one.
    pub serial_number: Option<String>,
    /// Original EXIF capture timestamp before it is converted for reporting.
    pub capture_time_original: Option<String>,
    /// Capture time when the decoder can parse one.
    pub capture_time: Option<SystemTime>,
    /// Sensor width reported by the file header.
    pub raw_width: u32,
    /// Sensor height reported by the file header.
    pub raw_height: u32,
    /// Developed output width after the decoder's default crop.
    pub output_width: u32,
    /// Developed output height after the decoder's default crop.
    pub output_height: u32,
    /// X origin of the decoder's default crop in raw sensor coordinates.
    pub crop_x: u32,
    /// Y origin of the decoder's default crop in raw sensor coordinates.
    pub crop_y: u32,
    /// Storage depth when the header exposes it.
    pub storage_bits: Option<u16>,
    /// Decoder-native depth when it differs from storage depth.
    pub decoder_bits: Option<usize>,
    /// Decoder-native black levels in raw code values; DNG values come from its header, while other formats may use a camera table.
    pub black_levels: Option<Vec<f32>>,
    /// Decoder-native white levels in raw code values; DNG values come from its header, while other formats may use a camera table.
    pub white_levels: Option<Vec<u32>>,
    /// CFA channel values in raw sensor order.
    pub cfa: Option<Vec<u8>>,
    /// CFA repeat width.
    pub cfa_width: Option<u16>,
    /// CFA repeat height.
    pub cfa_height: Option<u16>,
    /// Decoder-native XYZ-to-camera row-major matrix; DNG exposes its file matrix and other formats may expose a camera-table matrix.
    pub color_matrix: Option<Vec<f32>>,
    /// The decoder's typed EXIF, the one field set every RAW format exposes
    /// it through (only the DNG decoder surfaces a raw EXIF IFD directly).
    pub exif: rawler::exif::Exif,
}

/// Failures while opening or reading a RAW frame set.
#[derive(Debug, thiserror::Error)]
pub enum RawError {
    /// No paths were supplied for the frame set.
    #[error("no RAW frames were supplied")]
    NoFrames,
    /// The source file could not be opened.
    #[error("{}: RAW I/O failed: {source}", path.display())]
    Io {
        /// File that could not be opened.
        path: PathBuf,
        /// Underlying I/O failure.
        #[source]
        source: std::io::Error,
    },
    /// A decoder cannot provide lazy metadata for this file.
    #[error("{}: unsupported RAW reader for {make} {model}: {detail}", path.display())]
    Unsupported {
        /// File that was refused.
        path: PathBuf,
        /// Decoder make, when available.
        make: String,
        /// Decoder model, when available.
        model: String,
        /// Refusal detail.
        detail: String,
    },
    /// A RAW file could not be parsed.
    #[error("{}: RAW decode failed: {detail}", path.display())]
    Decode {
        /// File that failed.
        path: PathBuf,
        /// Decoder error text.
        detail: String,
    },
    /// A decoder panicked while parsing a file.
    #[error("{}: RAW decoder panicked", path.display())]
    Panic {
        /// File that triggered the panic.
        path: PathBuf,
    },
    /// A frame does not share the first frame's dimensions.
    #[error("{}: RAW dimensions {found:?} differ from first frame {first:?}", path.display())]
    FrameMismatch {
        /// File that differs.
        path: PathBuf,
        /// First-frame dimensions.
        first: (u32, u32),
        /// This frame's dimensions.
        found: (u32, u32),
    },
    /// A frame disagrees with frame 0 on a RAW-only layout property.
    #[error("{}: RAW {property} {found} differs from first frame {first}", path.display())]
    MetadataMismatch {
        /// File that differs.
        path: PathBuf,
        /// Property that differs.
        property: &'static str,
        /// First frame value.
        first: String,
        /// This frame value.
        found: String,
    },
    /// A requested frame index is outside the set.
    #[error("RAW frame {index} is outside the opened set ({count} frames)")]
    FrameIndex {
        /// Requested frame index.
        index: usize,
        /// Number of opened frames.
        count: usize,
    },
    /// A tile rectangle is outside the developed frame.
    #[error("{}: tile {requested:?} is outside developed frame {frame:?}", path.display())]
    OutOfBounds {
        /// Source file.
        path: PathBuf,
        /// Requested rectangle.
        requested: Rect,
        /// Developed frame dimensions.
        frame: (u32, u32),
    },
    /// A tile output buffer has the wrong length.
    #[error("{}: tile buffer has {got} samples, expected {expected}", path.display())]
    BufferSize {
        /// Source file.
        path: PathBuf,
        /// Expected sample count.
        expected: usize,
        /// Actual sample count.
        got: usize,
    },
    /// The cache cannot hold one developed frame and its decode reservation.
    #[error("{}", cache_refusal_message(path, *bound, *required, *bounded_by, true))]
    CacheTooSmall {
        /// Source file.
        path: PathBuf,
        /// Configured cache capacity.
        bound: u64,
        /// Conservative required reservation.
        required: u64,
        /// What limited `bound`.
        bounded_by: MemoryBound,
    },
    /// RAW geometry overflows a byte count.
    #[error("{}: RAW geometry overflows a byte count", path.display())]
    BudgetOverflow {
        /// Source file.
        path: PathBuf,
    },
    /// Developed geometry differs from the metadata-only description.
    #[error("{}: developed RAW geometry {developed:?} differs from metadata {metadata:?}", path.display())]
    GeometryChanged {
        /// Source file.
        path: PathBuf,
        /// Geometry reported before development.
        metadata: (u32, u32),
        /// Geometry produced by development.
        developed: (u32, u32),
    },
    /// A developed-frame scratch directory or file could not be created,
    /// written or read.
    #[error("{}: RAW scratch I/O failed: {source}", path.display())]
    Scratch {
        /// Directory or file that failed.
        path: PathBuf,
        /// Underlying I/O failure.
        #[source]
        source: std::io::Error,
    },
}

#[derive(Debug)]
struct RawFrame {
    metadata: RawMetadata,
    desc: FrameDesc,
    /// The frame holds one colour filter array sample per photosite that
    /// development interpolates; a linear or monochrome DNG does not.
    mosaic: bool,
    /// Peak bytes per raw pixel of [`read_binned`], `None` when it refuses
    /// the frame.
    binned_bytes_per_pixel: Option<u64>,
}

#[derive(Debug)]
struct LinearFrame {
    width: u32,
    height: u32,
    /// Camera-linear RGB: black and white levels applied, no white balance,
    /// colour matrix, curve or clip.
    samples: Vec<[f32; 3]>,
    /// Each channel's mean over the frame.
    means: [f64; 3],
    /// Grey replicated to three channels, so no colour transform applies.
    monochrome: bool,
}

impl CachedFrame for LinearFrame {
    fn retained_bytes(&self) -> Option<u64> {
        u64::try_from(self.samples.len())
            .ok()?
            .checked_mul(std::mem::size_of::<[f32; 3]>() as u64)
    }
}

/// The sample width a RAW stack's develop is stored at: each developed
/// channel is kept as a half-precision or a full single-precision float.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RawPrecision {
    /// Half-precision samples, rounded to nearest: 6 B per pixel.
    #[default]
    F16,
    /// Single-precision samples kept as developed: 12 B per pixel.
    F32,
}

impl RawPrecision {
    /// Bytes one developed pixel (three channels) takes in a store.
    pub fn pixel_bytes(self) -> usize {
        match self {
            Self::F16 => std::mem::size_of::<[half::f16; 3]>(),
            Self::F32 => std::mem::size_of::<[f32; 3]>(),
        }
    }

    /// The name serialised in a project and typed on the command line.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::F16 => "f16",
            Self::F32 => "f32",
        }
    }

    /// Whether this is the default width.
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

impl std::fmt::Display for RawPrecision {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A RAW develop precision name that is neither `f16` nor `f32`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("unknown RAW develop precision `{0}`; expected f16 or f32")]
pub struct ParseRawPrecisionError(String);

impl std::str::FromStr for RawPrecision {
    type Err = ParseRawPrecisionError;

    fn from_str(name: &str) -> Result<Self, Self::Err> {
        [Self::F16, Self::F32]
            .into_iter()
            .find(|precision| precision.as_str() == name)
            .ok_or_else(|| ParseRawPrecisionError(name.to_owned()))
    }
}

/// Side of the square pixel blocks a developed frame is stored in.
pub(crate) const SCRATCH_BLOCK: usize = 64;

/// Pixels per `write` call when a developed frame goes to scratch.
const WRITE_PIXELS: usize = 1 << 16;

/// Bytes one read-ahead read brings in; the ticket is checked between reads.
const READ_AHEAD_CHUNK: usize = 1 << 20;

/// A scratch file to bring in: its path, the handle its frame holds if any,
/// and the byte ranges to read.
type Advice = (PathBuf, Option<Arc<File>>, Vec<std::ops::Range<usize>>);

/// The scratch files and block-row ranges of the frames ahead of one step.
struct ReadAhead {
    files: Vec<Advice>,
    ticket: u64,
}

/// Brings `job`'s ranges into the page cache file by file in the order given
/// and returns the bytes brought in. Each range is read with positioned reads
/// of at most `READ_AHEAD_CHUNK` bytes into one reused buffer, so the I/O in
/// flight stays bounded. Stops at the first chunk after `newer` has moved past
/// `job.ticket`.
fn read_ahead(job: &ReadAhead, newer: &AtomicU64) -> u64 {
    let mut buffer = vec![0u8; READ_AHEAD_CHUNK];
    let mut read = 0;
    for (path, held, ranges) in &job.files {
        let opened;
        let file = match held {
            Some(file) => &**file,
            None => match File::open(path) {
                Ok(file) => {
                    opened = file;
                    &opened
                }
                Err(_) => continue,
            },
        };
        for range in ranges {
            for start in range.clone().step_by(READ_AHEAD_CHUNK) {
                let end = (start + READ_AHEAD_CHUNK).min(range.end);
                if newer.load(Ordering::SeqCst) != job.ticket
                    || read_exact_at(file, &mut buffer[..end - start], start as u64).is_err()
                {
                    return read;
                }
                #[cfg(test)]
                read_chunks::log(&(start..end));
                read += (end - start) as u64;
            }
        }
    }
    read
}

/// One background thread, started by the first advice, that reads the newest
/// advice's ranges; an advice not yet begun when a newer one arrives is
/// dropped. The thread ends with the worker.
#[derive(Debug, Default)]
struct ReadAheadWorker {
    newer: Arc<AtomicU64>,
    bytes_read: Arc<AtomicU64>,
    jobs: OnceLock<Option<std::sync::mpsc::Sender<ReadAhead>>>,
}

impl ReadAheadWorker {
    /// Queues `files` as the one advice of a step, replacing the advice before it.
    fn submit(&self, files: Vec<Advice>) {
        let ticket = self.newer.fetch_add(1, Ordering::SeqCst) + 1;
        let jobs = self.jobs.get_or_init(|| {
            let (sender, receiver) = std::sync::mpsc::channel::<ReadAhead>();
            let (newer, bytes_read) = (Arc::clone(&self.newer), Arc::clone(&self.bytes_read));
            std::thread::Builder::new()
                .name("raw-read-ahead".into())
                .spawn(move || {
                    while let Ok(mut job) = receiver.recv() {
                        while let Ok(next) = receiver.try_recv() {
                            job = next;
                        }
                        let read = read_ahead(&job, &newer);
                        bytes_read.fetch_add(read, Ordering::SeqCst);
                    }
                })
                .ok()
                .map(|_| sender)
        });
        if let Some(jobs) = jobs {
            let _ = jobs.send(ReadAhead { files, ticket });
        }
    }
}

/// The scratch files and ranges to read for `rect` of each file-backed frame
/// in `frames`, in order.
fn advice_files<'a>(frames: impl Iterator<Item = &'a StoredFrame>, rect: Rect) -> Vec<Advice> {
    frames
        .filter_map(|frame| match &frame.bytes {
            FrameBytes::File { path, file } => Some((
                path.clone(),
                file.as_ref().map(|held| Arc::clone(&held.0)),
                frame.advice_ranges(rect),
            )),
            FrameBytes::Memory(_) => None,
        })
        .collect()
}

/// A developed frame's bytes: its scratch file, read with positioned reads
/// through the handle it holds or else opened by path per read, or an owned
/// buffer.
#[derive(Debug)]
pub(crate) enum FrameBytes {
    File {
        path: PathBuf,
        file: Option<HeldFile>,
    },
    Memory(Box<[u8]>),
}

/// Most scratch files whose handle a stored frame keeps open, process-wide;
/// the open-file limit's share lowers it. A frame past the cap opens its file
/// per read.
const HELD_SCRATCH_FILES: usize = 64;

static HELD_SCRATCH: AtomicUsize = AtomicUsize::new(0);

/// Descriptors left to everything but develops and held scratch handles. A
/// GPU run on an NVIDIA driver holds 55 when its develop starts, a CPU run 5;
/// the rest covers output writes.
const DESCRIPTOR_RESERVE: u64 = 64;

/// The process's open-file soft limit, read once; `None` when it is unbounded
/// or unknown.
#[cfg(unix)]
#[allow(unsafe_code)]
fn open_file_limit() -> Option<u64> {
    static LIMIT: OnceLock<Option<u64>> = OnceLock::new();
    *LIMIT.get_or_init(|| {
        let mut limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: `getrlimit` writes only the `rlimit` it is given, valid for the call.
        let read = unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) };
        (read == 0 && limit.rlim_cur != libc::RLIM_INFINITY).then_some(limit.rlim_cur)
    })
}

#[cfg(not(unix))]
fn open_file_limit() -> Option<u64> {
    None
}

/// (concurrent develops, held scratch handles) that fit in `soft` descriptors
/// above `DESCRIPTOR_RESERVE`: held handles take at most half, develops the
/// rest, and one develop always runs.
fn descriptor_bounds(soft: Option<u64>) -> (usize, usize) {
    let Some(soft) = soft else {
        return (usize::MAX, HELD_SCRATCH_FILES);
    };
    let room = usize::try_from(soft.saturating_sub(DESCRIPTOR_RESERVE)).unwrap_or(usize::MAX);
    let held = HELD_SCRATCH_FILES.min(room / 2);
    ((room - held).max(1), held)
}

/// An open scratch file counted against the held cap until it drops.
#[derive(Debug)]
pub(crate) struct HeldFile(Arc<File>);

impl HeldFile {
    /// `file`, held if fewer than the cap are: `HELD_SCRATCH_FILES`, or less
    /// when the open-file limit leaves less room.
    pub(crate) fn hold(file: File) -> Option<Self> {
        let cap = descriptor_bounds(open_file_limit()).1;
        HELD_SCRATCH
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |held| {
                (held < cap).then_some(held + 1)
            })
            .ok()?;
        Some(Self(Arc::new(file)))
    }
}

impl Drop for HeldFile {
    fn drop(&mut self) {
        HELD_SCRATCH.fetch_sub(1, Ordering::SeqCst);
    }
}

/// A stored frame: its `width * height` pixels of `pixel_bytes` each (a
/// developed RAW frame's native-endian `[f16; 3]` or `[f32; 3]` per its
/// precision, or a JPEG frame's 8-bit samples), no header, in
/// `SCRATCH_BLOCK`-square blocks.
/// Blocks follow in row-major order; inside a block the samples are
/// row-major. Blocks at the right and bottom edges are ragged, so a block `bw`
/// wide and `bh` high holds `bw * bh` pixels. The same bytes sit in the
/// scratch file and in the in-memory buffer.
#[derive(Debug)]
pub(crate) struct StoredFrame {
    pub(crate) bytes: FrameBytes,
    pub(crate) precision: RawPrecision,
    pub(crate) pixel_bytes: usize,
    pub(crate) width: usize,
    pub(crate) height: usize,
    /// Each channel's mean over the frame.
    pub(crate) means: [f64; 3],
    /// Grey replicated to three channels, so no colour transform applies.
    pub(crate) monochrome: bool,
}

/// Every frame of a stack decoded once into scratch blocks.
#[derive(Debug)]
pub(crate) struct DecodedStore {
    pub(crate) frames: Vec<StoredFrame>,
    /// Holds the frames' scratch files and removes them on drop; `None` for
    /// frames held in memory.
    pub(crate) _dir: Option<ScratchDir>,
}

impl StoredFrame {
    /// The file ranges of the blocks `rect` touches: per block row, the run of
    /// its block columns, one contiguous range of the frame's bytes.
    fn block_row_ranges(&self, rect: Rect) -> impl Iterator<Item = std::ops::Range<usize>> + '_ {
        let pixel_bytes = self.pixel_bytes;
        let y0 = rect.y as usize;
        let rows = (rect.height as usize).min(self.height.saturating_sub(y0));
        let x0 = rect.x as usize;
        let columns = (rect.width as usize).min(self.width.saturating_sub(x0));
        let first_x = x0 / SCRATCH_BLOCK * SCRATCH_BLOCK;
        let end_x = (x0 + columns)
            .next_multiple_of(SCRATCH_BLOCK)
            .min(self.width);
        block_segments(y0, rows).map(move |(y, _)| {
            let block_y = y / SCRATCH_BLOCK * SCRATCH_BLOCK;
            let block_height = SCRATCH_BLOCK.min(self.height - block_y);
            let row = block_y * self.width;
            (row + first_x * block_height) * pixel_bytes..(row + end_x * block_height) * pixel_bytes
        })
    }

    /// The file ranges to bring in ahead of a read of `rect`: its blocks and
    /// one block row and one block column each side, which a warped read
    /// reaches into.
    fn advice_ranges(&self, rect: Rect) -> Vec<std::ops::Range<usize>> {
        let (x, y) = (
            rect.x.saturating_sub(SCRATCH_BLOCK as u32),
            rect.y.saturating_sub(SCRATCH_BLOCK as u32),
        );
        let padded = Rect {
            x,
            y,
            width: rect.width + (rect.x - x) + SCRATCH_BLOCK as u32,
            height: rect.height + (rect.y - y) + SCRATCH_BLOCK as u32,
        };
        self.block_row_ranges(padded).collect()
    }

    /// Calls `visit(row, column, bytes)` for every run of `rect` that lies in
    /// one block row of one block: `row` and `column` locate the run inside
    /// `rect`, `bytes` are its pixels. A file-backed frame is opened once and
    /// each touched block is one positioned read into one reused buffer.
    pub(crate) fn read_runs(
        &self,
        rect: Rect,
        mut visit: impl FnMut(usize, usize, &[u8]),
    ) -> Result<(), RawError> {
        let pixel_bytes = self.pixel_bytes;
        let mut blocks = BlockSource::open(self)?;
        let (x0, y0) = (rect.x as usize, rect.y as usize);
        for (y, rows) in block_segments(y0, rect.height as usize) {
            let block_y = y / SCRATCH_BLOCK * SCRATCH_BLOCK;
            let block_height = SCRATCH_BLOCK.min(self.height - block_y);
            for (x, len) in block_segments(x0, rect.width as usize) {
                let block_x = x / SCRATCH_BLOCK * SCRATCH_BLOCK;
                let block_width = SCRATCH_BLOCK.min(self.width - block_x);
                let first =
                    block_y * self.width + block_x * block_height + (y - block_y) * block_width;
                let bytes =
                    blocks.span(first * pixel_bytes..(first + rows * block_width) * pixel_bytes)?;
                for row in 0..rows {
                    let start = (row * block_width + x - block_x) * pixel_bytes;
                    visit(
                        y + row - y0,
                        x - x0,
                        &bytes[start..start + len * pixel_bytes],
                    );
                }
            }
        }
        Ok(())
    }

    /// Calls `visit(row, column, bytes)` for the pixels of `rect` at every
    /// `step`-th column and row, in runs that lie in one block: `row` and
    /// `column` are the lattice position of the run's first pixel, `bytes` its
    /// pixels back to back. A block with no lattice pixel is not read; any
    /// other is one positioned read from its first to its last lattice row.
    fn read_lattice(
        &self,
        rect: Rect,
        step: usize,
        mut visit: impl FnMut(usize, usize, &[u8]),
    ) -> Result<(), RawError> {
        let pixel_bytes = self.pixel_bytes;
        let mut blocks = BlockSource::open(self)?;
        let mut run = Vec::new();
        let (x0, y0) = (rect.x as usize, rect.y as usize);
        for (y, rows) in block_segments(y0, rect.height as usize) {
            let lattice_rows = (y - y0).div_ceil(step)..(y + rows - y0).div_ceil(step);
            if lattice_rows.is_empty() {
                continue;
            }
            let first_row = y0 + lattice_rows.start * step;
            let last_row = y0 + (lattice_rows.end - 1) * step;
            let block_y = y / SCRATCH_BLOCK * SCRATCH_BLOCK;
            let block_height = SCRATCH_BLOCK.min(self.height - block_y);
            for (x, len) in block_segments(x0, rect.width as usize) {
                let lattice_columns = (x - x0).div_ceil(step)..(x + len - x0).div_ceil(step);
                if lattice_columns.is_empty() {
                    continue;
                }
                let block_x = x / SCRATCH_BLOCK * SCRATCH_BLOCK;
                let block_width = SCRATCH_BLOCK.min(self.width - block_x);
                let first = block_y * self.width
                    + block_x * block_height
                    + (first_row - block_y) * block_width;
                let bytes = blocks.span(
                    first * pixel_bytes
                        ..(first + (last_row - first_row + 1) * block_width) * pixel_bytes,
                )?;
                for row in lattice_rows.clone() {
                    let line = (y0 + row * step - first_row) * block_width;
                    run.clear();
                    for column in lattice_columns.clone() {
                        let start = (line + x0 + column * step - block_x) * pixel_bytes;
                        run.extend_from_slice(&bytes[start..start + pixel_bytes]);
                    }
                    visit(row, lattice_columns.start, &run);
                }
            }
        }
        Ok(())
    }
}

/// Byte spans of one stored frame: slices of its memory, or positioned reads
/// of its scratch file, through its held handle or opened once, into one
/// buffer reused across spans.
enum BlockSource<'a> {
    Memory(&'a [u8]),
    File {
        path: &'a Path,
        file: Arc<File>,
        buffer: Vec<u8>,
    },
}

impl<'a> BlockSource<'a> {
    fn open(frame: &'a StoredFrame) -> Result<Self, RawError> {
        match &frame.bytes {
            FrameBytes::File { path, file } => {
                let file = match file {
                    Some(held) => Arc::clone(&held.0),
                    None => Arc::new(File::open(path).map_err(|source| RawError::Scratch {
                        path: path.clone(),
                        source,
                    })?),
                };
                let bytes = read_buffer_bytes(frame.width, frame.height, frame.pixel_bytes);
                Ok(Self::File {
                    path,
                    file,
                    buffer: vec![0; bytes],
                })
            }
            FrameBytes::Memory(memory) => Ok(Self::Memory(memory)),
        }
    }

    /// The frame's bytes in `span`, at most one block long.
    fn span(&mut self, span: std::ops::Range<usize>) -> Result<&[u8], RawError> {
        #[cfg(test)]
        read_spans::log(&span);
        match self {
            Self::Memory(memory) => Ok(&memory[span]),
            Self::File { path, file, buffer } => {
                let bytes = &mut buffer[..span.len()];
                read_exact_at(file, bytes, span.start as u64).map_err(|source| {
                    RawError::Scratch {
                        path: path.to_path_buf(),
                        source,
                    }
                })?;
                Ok(bytes)
            }
        }
    }
}

/// Bytes of the buffer one read of a `width` x `height` file-backed frame
/// needs: one full block, clamped to the frame.
fn read_buffer_bytes(width: usize, height: usize, pixel_bytes: usize) -> usize {
    SCRATCH_BLOCK.min(width) * SCRATCH_BLOCK.min(height) * pixel_bytes
}

/// Widens native-endian `bytes` of `precision` into `out`, one `f32` per
/// value. `halves` is scratch for the half-precision case, reused across
/// calls.
fn decode_pixels(
    bytes: &[u8],
    precision: RawPrecision,
    halves: &mut Vec<half::f16>,
    out: &mut Vec<f32>,
) {
    match precision {
        RawPrecision::F16 => {
            halves.clear();
            halves.extend(
                bytes
                    .chunks_exact(2)
                    .map(|pair| half::f16::from_ne_bytes([pair[0], pair[1]])),
            );
            out.resize(halves.len(), 0.0);
            halves.convert_to_f32_slice(out);
        }
        RawPrecision::F32 => {
            out.clear();
            out.extend(
                bytes
                    .chunks_exact(4)
                    .map(|four| f32::from_ne_bytes([four[0], four[1], four[2], four[3]])),
            );
        }
    }
}

/// The values a cached read looks: `row` as it is, except that a stack at
/// half precision rounds each sample the way a half-precision store does, so
/// a cached read equals a stored one. `rounded` is scratch.
fn widen_cached<'a>(
    precision: Option<RawPrecision>,
    row: &'a [f32],
    rounded: &'a mut Vec<f32>,
) -> &'a [f32] {
    if precision != Some(RawPrecision::F16) {
        return row;
    }
    const STEP: usize = 256;
    rounded.resize(row.len(), 0.0);
    let mut halves = [half::f16::ZERO; STEP];
    for (values, widened) in row.chunks(STEP).zip(rounded.chunks_mut(STEP)) {
        let halves = &mut halves[..values.len()];
        halves.convert_from_f32_slice(values);
        halves.convert_to_f32_slice(widened);
    }
    rounded
}

/// Fills `buf` from `file` at `offset`; a file that ends first is
/// `UnexpectedEof`.
#[cfg(unix)]
pub(crate) fn read_exact_at(file: &File, buf: &mut [u8], offset: u64) -> std::io::Result<()> {
    std::os::unix::fs::FileExt::read_exact_at(file, buf, offset)
}

/// Fills `buf` from `file` at `offset`; a file that ends first is
/// `UnexpectedEof`.
#[cfg(not(unix))]
pub(crate) fn read_exact_at(
    file: &File,
    mut buf: &mut [u8],
    mut offset: u64,
) -> std::io::Result<()> {
    use std::io::ErrorKind;
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        match file.seek_read(buf, offset) {
            Ok(0) => return Err(ErrorKind::UnexpectedEof.into()),
            Ok(read) => {
                buf = &mut buf[read..];
                offset += read as u64;
            }
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

/// The developed frames of one frame list at one precision, one slot per
/// frame, shared by every reader that adopts it. Its scratch directory lives
/// until the last handle drops.
#[derive(Debug, Clone)]
pub struct DevelopedStore(Arc<StoreInner>);

#[derive(Debug)]
struct StoreInner {
    paths: Vec<PathBuf>,
    dimensions: (u32, u32),
    precision: RawPrecision,
    /// The frames are in anonymous memory and no scratch directory exists.
    in_memory: bool,
    slots: Vec<OnceLock<StoredFrame>>,
    /// The scratch directory, created under the root of the first frame
    /// written there; held while a frame is written.
    dir: Mutex<Option<ScratchDir>>,
}

impl DevelopedStore {
    fn new(stack: &RawStack, in_memory: bool, dir: Option<ScratchDir>) -> Self {
        Self(Arc::new(StoreInner {
            paths: stack
                .frames
                .iter()
                .map(|frame| frame.metadata.path.clone())
                .collect(),
            dimensions: stack.dimensions(),
            precision: stack.store_precision(),
            in_memory,
            slots: stack.frames.iter().map(|_| OnceLock::new()).collect(),
            dir: Mutex::new(dir),
        }))
    }

    /// How many frames are stored.
    pub fn stored(&self) -> usize {
        self.0
            .slots
            .iter()
            .filter(|slot| slot.get().is_some())
            .count()
    }

    /// Whether `stack` lists the same frames at the same precision.
    fn fits(&self, stack: &RawStack) -> bool {
        let store = &self.0;
        store.precision == stack.store_precision()
            && store.dimensions == stack.dimensions()
            && store.paths.len() == stack.frames.len()
            && store
                .paths
                .iter()
                .zip(&stack.frames)
                .all(|(path, frame)| *path == frame.metadata.path)
    }
}

/// Where a frame's developed samples are read from.
enum Developed<'a> {
    Cached(Arc<LinearFrame>),
    Stored(&'a StoredFrame),
}

impl Developed<'_> {
    fn monochrome(&self) -> bool {
        match self {
            Self::Cached(frame) => frame.monochrome,
            Self::Stored(frame) => frame.monochrome,
        }
    }

    fn means(&self) -> [f64; 3] {
        match self {
            Self::Cached(frame) => frame.means,
            Self::Stored(frame) => frame.means,
        }
    }
}

/// A RAW frame set whose metadata is available before pixel development.
#[derive(Debug)]
pub struct RawStack {
    frames: Vec<RawFrame>,
    cache: FrameCache<LinearFrame>,
    /// What limited the cache capacity.
    cache_bound: MemoryBound,
    /// Develops started per frame, counting failed ones.
    develops: Vec<AtomicU64>,
    look: OnceLock<LookTransform>,
    /// Set by [`FrameReader::develop_once`], a fill or an adoption; a frame
    /// in it is read from it.
    store: OnceLock<DevelopedStore>,
    /// Reads the frames ahead of a step in the background.
    read_ahead: ReadAheadWorker,
    /// The project's develop precision. A stack without one stores at half
    /// precision and serves a cached develop unrounded.
    precision: Option<RawPrecision>,
}

impl RawStack {
    /// Opens one or more RAW files without reading DNG pixel payloads.
    pub fn open_files(paths: &[PathBuf]) -> Result<Self, RawError> {
        Self::open_files_with_budget(paths, DEFAULT_RAW_CACHE_BYTES)
    }

    /// Opens one or more RAW files with a fixed byte limit on developed-frame
    /// retention.
    pub fn open_files_with_budget(paths: &[PathBuf], cache_bytes: u64) -> Result<Self, RawError> {
        Ok(Self::from_frames(
            open_frames(paths)?,
            cache_bytes,
            MemoryBound::Limit { divisor: 1 },
        ))
    }

    /// Opens one or more RAW files within `budget`. The developed-frame cache
    /// takes a quarter of it, but never less than the largest frame's decode
    /// reservation; the second value is the budget left for tile scheduling.
    /// A budget below that reservation is refused.
    pub(crate) fn open_files_for_budget(
        paths: &[PathBuf],
        budget: HostBudget,
    ) -> Result<(Self, HostBudget), RawError> {
        let frames = open_frames(paths)?;
        let (largest, required) = largest_reservation(&frames)?;
        if budget.bytes() < required {
            return Err(RawError::CacheTooSmall {
                path: largest.metadata.path.clone(),
                bound: budget.bytes(),
                required,
                bounded_by: budget.memory_bound(),
            });
        }
        let cache_bytes = (budget.bytes() / DECODED_CACHE_SHARE_DIVISOR).max(required);
        Ok((
            Self::from_frames(frames, cache_bytes, budget.memory_bound()),
            budget.reduced_by(cache_bytes),
        ))
    }

    fn from_frames(frames: Vec<RawFrame>, cache_bytes: u64, cache_bound: MemoryBound) -> Self {
        Self {
            develops: frames.iter().map(|_| AtomicU64::new(0)).collect(),
            frames,
            cache: FrameCache::new(cache_bytes),
            cache_bound,
            look: OnceLock::new(),
            store: OnceLock::new(),
            read_ahead: ReadAheadWorker::default(),
            precision: None,
        }
    }

    /// This stack at `precision`: its develop store is written at that width
    /// and a cached read is rounded to it.
    pub(crate) fn with_precision(mut self, precision: Option<RawPrecision>) -> Self {
        self.precision = precision;
        self
    }

    /// The width the develop store is written at.
    fn store_precision(&self) -> RawPrecision {
        self.precision.unwrap_or_default()
    }

    /// Frame 0's developed output dimensions after the decoder crop.
    pub fn dimensions(&self) -> (u32, u32) {
        let frame = &self.frames[0].desc;
        (frame.width, frame.height)
    }

    /// Bytes one developed frame occupies in its scratch file.
    pub fn scratch_frame_bytes(&self) -> Result<u64, RawError> {
        self.scratch_total(1)
    }

    fn scratch_total(&self, frames: usize) -> Result<u64, RawError> {
        let (width, height) = self.dimensions();
        scratch_bytes(frames, width, height, self.store_precision()).ok_or_else(|| {
            RawError::BudgetOverflow {
                path: self.frames[0].metadata.path.clone(),
            }
        })
    }

    /// Metadata for frame `index`.
    pub fn metadata(&self, index: usize) -> Option<&RawMetadata> {
        self.frames.get(index).map(|frame| &frame.metadata)
    }

    /// Description for frame `index`.
    pub fn frame(&self, index: usize) -> Option<&FrameDesc> {
        self.frames.get(index).map(|frame| &frame.desc)
    }

    /// The look transform of frame 0, shared by every frame of the set.
    fn look(&self) -> Result<&LookTransform, RawError> {
        if let Some(look) = self.look.get() {
            return Ok(look);
        }
        let look = reference_look(&self.frames[0].metadata.path)?;
        Ok(self.look.get_or_init(|| look))
    }

    /// Frame `index`, developed once and cached; different frames may develop
    /// at once.
    fn decoded(&self, index: usize) -> Result<Arc<LinearFrame>, RawError> {
        let frame = self.frames.get(index).ok_or(RawError::FrameIndex {
            index,
            count: self.frames.len(),
        })?;
        let path = &frame.metadata.path;
        let required = reservation_bytes(frame)?;
        self.cache
            .get_or_decode(index, required, || self.develop_frame(index))
            .map_err(|fault| match fault {
                CacheFault::Decode(error) => error,
                CacheFault::TooSmall { bound, required } => RawError::CacheTooSmall {
                    path: path.clone(),
                    bound,
                    required,
                    bounded_by: self.cache_bound,
                },
                CacheFault::Overflow => RawError::BudgetOverflow { path: path.clone() },
            })
    }

    /// One full-frame develop of frame `index`, counted. `index` is in range.
    fn develop_frame(&self, index: usize) -> Result<LinearFrame, RawError> {
        let frame = &self.frames[index];
        let path = &frame.metadata.path;
        self.develops[index].fetch_add(1, Ordering::Relaxed);
        let developed = on_develop_pool(path, || develop(path))?;
        if (developed.width, developed.height) != (frame.desc.width, frame.desc.height) {
            return Err(RawError::GeometryChanged {
                path: path.clone(),
                metadata: (frame.desc.width, frame.desc.height),
                developed: (developed.width, developed.height),
            });
        }
        Ok(developed)
    }

    /// Frame `index`'s developed samples: its stored frame when it is in the
    /// store, else the cache.
    fn developed(&self, index: usize) -> Result<Developed<'_>, RawError> {
        match self
            .store
            .get()
            .and_then(|store| store.0.slots.get(index)?.get())
        {
            Some(stored) => Ok(Developed::Stored(stored)),
            None => self.decoded(index).map(Developed::Cached),
        }
    }

    /// Writes `developed`, frame `index`, to `<dir>/<index>.<precision>`, or
    /// to an owned buffer when `dir` is `None`.
    fn store_frame(
        &self,
        index: usize,
        developed: &LinearFrame,
        dir: Option<&Path>,
    ) -> Result<StoredFrame, RawError> {
        let precision = self.store_precision();
        let (width, height) = {
            let desc = &self.frames[index].desc;
            (desc.width as usize, desc.height as usize)
        };
        let bytes = match dir {
            Some(dir) => {
                let path = dir.join(format!("{index}.{precision}"));
                let fault = |source| RawError::Scratch {
                    path: path.clone(),
                    source,
                };
                let mut file = File::options()
                    .read(true)
                    .write(true)
                    .create(true)
                    .truncate(true)
                    .open(&path)
                    .map_err(fault)?;
                write_samples(&mut file, &developed.samples, width, precision).map_err(fault)?;
                FrameBytes::File {
                    file: HeldFile::hold(file),
                    path,
                }
            }
            None => {
                let mut buffer = Vec::with_capacity(width * height * precision.pixel_bytes());
                write_samples(&mut buffer, &developed.samples, width, precision)
                    .expect("writing to a vector cannot fail");
                FrameBytes::Memory(buffer.into_boxed_slice())
            }
        };
        Ok(StoredFrame {
            bytes,
            precision,
            pixel_bytes: precision.pixel_bytes(),
            width,
            height,
            means: developed.means,
            monochrome: developed.monochrome,
        })
    }
}

/// Writes `samples`, `width` pixels per row, to `out` as native-endian
/// values of `precision` (`f16`s rounded to nearest, or `f32`s unchanged), in
/// `SCRATCH_BLOCK`-square blocks: block rows top to bottom, blocks left to
/// right, each block's rows in order. Blocks at the right and bottom edges
/// are ragged, not padded.
fn write_samples(
    out: &mut impl Write,
    samples: &[[f32; 3]],
    width: usize,
    precision: RawPrecision,
) -> std::io::Result<()> {
    let flush_at = WRITE_PIXELS * precision.pixel_bytes();
    let mut chunk = Vec::with_capacity(flush_at);
    let mut halves = [half::f16::ZERO; 3 * SCRATCH_BLOCK];
    for band in samples.chunks(width * SCRATCH_BLOCK) {
        for first in (0..width).step_by(SCRATCH_BLOCK) {
            let last = (first + SCRATCH_BLOCK).min(width);
            for row in band.chunks_exact(width) {
                let values = row[first..last].as_flattened();
                match precision {
                    RawPrecision::F16 => {
                        let halves = &mut halves[..values.len()];
                        halves.convert_from_f32_slice(values);
                        chunk.extend(halves.iter().flat_map(|half| half.to_ne_bytes()));
                    }
                    RawPrecision::F32 => {
                        chunk.extend(values.iter().flat_map(|value| value.to_ne_bytes()));
                    }
                }
                if chunk.len() >= flush_at {
                    out.write_all(&chunk)?;
                    chunk.clear();
                }
            }
        }
    }
    out.write_all(&chunk)
}

/// Writes `pixels`, `width` pixels of `pixel_bytes` each per row, row-major,
/// to `out` in the block order of [`write_samples`].
pub(crate) fn write_blocks(
    out: &mut impl Write,
    pixels: &[u8],
    width: usize,
    pixel_bytes: usize,
) -> std::io::Result<()> {
    let flush_at = WRITE_PIXELS * pixel_bytes;
    let line = width * pixel_bytes;
    let mut chunk = Vec::with_capacity(flush_at);
    for band in pixels.chunks(line * SCRATCH_BLOCK) {
        for first in (0..width).step_by(SCRATCH_BLOCK) {
            let last = (first + SCRATCH_BLOCK).min(width);
            for row in band.chunks_exact(line) {
                chunk.extend_from_slice(&row[first * pixel_bytes..last * pixel_bytes]);
                if chunk.len() >= flush_at {
                    out.write_all(&chunk)?;
                    chunk.clear();
                }
            }
        }
    }
    out.write_all(&chunk)
}

/// Calls `each` once for every frame index below `count`, on `threads`
/// threads that each take the next index. The first failure, or a cancel
/// polled before an index, stops every thread and is returned.
pub(crate) fn for_each_frame(
    count: usize,
    threads: usize,
    cancelled: &(dyn Fn() -> bool + Sync),
    each: impl Fn(usize) -> Result<(), AlgorithmError> + Sync,
) -> Result<(), AlgorithmError> {
    let next = AtomicUsize::new(0);
    let failure = Mutex::new(None);
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| {
                loop {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    if index >= count {
                        break;
                    }
                    let done = if cancelled() {
                        Err(AlgorithmError::Cancelled)
                    } else {
                        each(index)
                    };
                    if let Err(error) = done {
                        next.store(count, Ordering::Relaxed);
                        failure
                            .lock()
                            .expect("no worker panics holding the failure slot")
                            .get_or_insert(error);
                        break;
                    }
                }
            });
        }
    });
    match failure.into_inner().expect("no worker panicked") {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

impl FrameReader for RawStack {
    fn len(&self) -> usize {
        self.frames.len()
    }

    fn dimensions(&self) -> (u32, u32) {
        RawStack::dimensions(self)
    }

    fn frame(&self, index: usize) -> &FrameDesc {
        &self.frames[index].desc
    }

    fn demosaics(&self) -> bool {
        self.frames.iter().all(|frame| frame.mosaic)
    }

    fn develop_scratch_bytes(&self) -> Result<u64, AlgorithmError> {
        Ok(self
            .scratch_total(self.frames.len())
            .map_err(FrameError::from)?)
    }

    fn store_developed_frame(&self, root: &Path, index: usize) -> Result<bool, AlgorithmError> {
        let fault = |error: RawError| AlgorithmError::from(FrameError::from(error));
        let store = self
            .store
            .get_or_init(|| DevelopedStore::new(self, false, None));
        let slot = store.0.slots.get(index).ok_or_else(|| {
            fault(RawError::FrameIndex {
                index,
                count: self.frames.len(),
            })
        })?;
        if slot.get().is_some() {
            return Ok(false);
        }
        // Through the cache, so a develop of this frame already in flight is
        // shared.
        let developed = self.decoded(index).map_err(fault)?;
        let mut dir = store
            .0
            .dir
            .lock()
            .expect("no writer panics holding the store directory");
        if slot.get().is_some() {
            return Ok(false);
        }
        let dir = match &mut *dir {
            Some(dir) => dir,
            empty => empty.insert(create_scratch_dir(root).map_err(fault)?),
        };
        let stored = self
            .store_frame(index, &developed, Some(dir.path()))
            .map_err(fault)?;
        slot.set(stored)
            .expect("the slot was empty under the store's lock");
        Ok(true)
    }

    fn developed_store(&self) -> Option<DevelopedStore> {
        self.store.get().cloned()
    }

    fn adopt_developed_store(&self, store: &DevelopedStore) -> bool {
        store.fits(self) && Arc::ptr_eq(&self.store.get_or_init(|| store.clone()).0, &store.0)
    }

    fn develop_store(
        &self,
        budget: HostBudget,
        workers: usize,
        tile_share: u64,
    ) -> Result<Option<DevelopStore>, AlgorithmError> {
        let (_, required) = largest_reservation(&self.frames).map_err(FrameError::from)?;
        let threads = develop_threads(workers, budget.bytes(), required, self.frames.len());
        let frames = self
            .scratch_total(self.frames.len())
            .map_err(FrameError::from)?;
        let peak = (threads as u64).saturating_mul(required).max(tile_share);
        Ok(Some(
            if frames
                .checked_add(peak)
                .is_some_and(|needed| needed <= budget.bytes())
            {
                DevelopStore::Memory
            } else {
                DevelopStore::ScratchFile
            },
        ))
    }

    fn advise_read(&self, frames: &[usize], rect: Rect) {
        let Some(store) = self.store.get() else {
            return;
        };
        let stored = frames
            .iter()
            .filter_map(|&index| store.0.slots.get(index)?.get());
        self.read_ahead.submit(advice_files(stored, rect));
    }

    fn develop_counts(&self) -> Option<Vec<u64>> {
        Some(
            self.develops
                .iter()
                .map(|count| count.load(Ordering::Relaxed))
                .collect(),
        )
    }

    /// Develops every frame once, in parallel, into `store`: scratch files in
    /// a directory under `scratch_root` that lives as long as this reader, or
    /// buffers owned by it. At most `workers` develops overlap,
    /// and no more than `budget` holds decode reservations for. `developed`
    /// gains one as each frame lands in its store. The frames are published
    /// together, and a reader that already has a store keeps it.
    fn develop_once(
        &self,
        scratch_root: &Path,
        store: DevelopStore,
        budget: HostBudget,
        workers: usize,
        cancelled: &(dyn Fn() -> bool + Sync),
        developed: &AtomicUsize,
    ) -> Result<usize, AlgorithmError> {
        if self.store.get().is_some() {
            return Ok(0);
        }
        let (frame, required) = largest_reservation(&self.frames).map_err(FrameError::from)?;
        let budget_bytes = budget.bytes();
        if budget_bytes < required {
            return Err(FrameError::from(RawError::CacheTooSmall {
                path: frame.metadata.path.clone(),
                bound: budget_bytes,
                required,
                bounded_by: budget.memory_bound(),
            })
            .into());
        }
        let threads = develop_threads(workers, budget_bytes, required, self.frames.len());

        let dir = match store {
            DevelopStore::Memory => None,
            DevelopStore::ScratchFile => {
                Some(create_scratch_dir(scratch_root).map_err(FrameError::from)?)
            }
        };
        let dir_path = dir.as_ref().map(|dir| dir.path().to_path_buf());
        let local = DevelopedStore::new(self, dir.is_none(), dir);
        let slots = &local.0.slots;
        for_each_frame(slots.len(), threads, cancelled, |index| {
            let frame = self
                .develop_frame(index)
                .and_then(|frame| self.store_frame(index, &frame, dir_path.as_deref()))
                .map_err(|error| AlgorithmError::from(FrameError::from(error)))?;
            slots[index]
                .set(frame)
                .expect("each frame is taken by one worker");
            developed.fetch_add(1, Ordering::Relaxed);
            Ok(())
        })?;
        let _ = self.store.set(local);
        Ok(threads)
    }
}

impl RawStack {
    /// Reads every `step`-th column and row of `rect` of `frame` with the Q16
    /// `gain` applied to the camera-linear values, through the look, on the
    /// 16-bit scale (1.0 look white is 65535). `S::narrow` is the only clip.
    /// Each sample equals the one a whole read of `rect` holds there.
    fn read_gained<S: Sample>(
        &self,
        frame: usize,
        rect: Rect,
        step: NonZeroU32,
        gain: u32,
        out: &mut [S],
    ) -> Result<(), AlgorithmError> {
        let developed = self.developed(frame).map_err(crate::io::FrameError::from)?;
        let desc = &self.frames[frame].desc;
        let path = &self.frames[frame].metadata.path;
        let step = step.get();
        let expected = (rect.width.div_ceil(step) * rect.height.div_ceil(step)) as usize * 3;
        check_tile(
            rect,
            (desc.width, desc.height),
            3,
            rect.width as usize * rect.height as usize * 3,
        )
        .and_then(|()| {
            if out.len() == expected {
                return Ok(());
            }
            Err(TileFault::BufferSize {
                expected,
                got: out.len(),
            })
        })
        .map_err(|fault| match fault {
            TileFault::OutOfBounds { requested, frame } => RawError::OutOfBounds {
                path: path.clone(),
                requested,
                frame,
            },
            TileFault::BufferSize { expected, got } => RawError::BufferSize {
                path: path.clone(),
                expected,
                got,
            },
        })
        .map_err(crate::io::FrameError::from)?;
        let grey_look;
        let look = if developed.monochrome() {
            grey_look = LookTransform::new([f32::NAN; 4], IDENTITY_MATRIX);
            &grey_look
        } else {
            self.look().map_err(crate::io::FrameError::from)?
        };
        let scale = gain as f32 / UNIT_GAIN as f32;
        let stride = desc.width as usize;
        match (&developed, step) {
            (Developed::Cached(frame), 1) => {
                look_cached(
                    &frame.samples,
                    stride,
                    rect,
                    self.precision,
                    look,
                    scale,
                    out,
                );
            }
            (Developed::Cached(frame), step) => {
                look_cached_lattice(
                    &frame.samples,
                    stride,
                    rect,
                    step as usize,
                    self.precision,
                    look,
                    scale,
                    out,
                );
            }
            (Developed::Stored(frame), 1) => {
                look_stored(frame, rect, look, scale, out).map_err(crate::io::FrameError::from)?;
            }
            (Developed::Stored(frame), step) => {
                look_stored_lattice(frame, rect, step as usize, look, scale, out)
                    .map_err(crate::io::FrameError::from)?;
            }
        }
        Ok(())
    }
}

/// Frame rows per band when a read's look is spread over rayon workers.
const LOOK_BAND_ROWS: usize = SCRATCH_BLOCK;

/// Runs `serial` on `rect` as a whole when it fits one band, else on bands of
/// [`LOOK_BAND_ROWS`] rows, each given its sub-rect and the part of `out` that
/// holds it. The bands run in parallel unless the caller is a rayon worker (a
/// tile body inside its admission permit), where they run in order. The first
/// error wins.
fn look_in_bands<S: Sample>(
    rect: Rect,
    out: &mut [S],
    serial: impl Fn(Rect, &mut [S]) -> Result<(), RawError> + Sync,
) -> Result<(), RawError> {
    let row_len = rect.width as usize * 3;
    if row_len == 0 || rect.height as usize <= LOOK_BAND_ROWS {
        return serial(rect, out);
    }
    for_each_chunk_mut(out, row_len * LOOK_BAND_ROWS, |band, chunk| {
        let band_rect = Rect {
            y: rect.y + (band * LOOK_BAND_ROWS) as u32,
            height: (chunk.len() / row_len) as u32,
            ..rect
        };
        serial(band_rect, chunk)
    })
}

/// [`RawStack::read_gained`] for a cached frame of `stride` pixels per row:
/// each row of `rect` is rounded to `precision`, then looked.
fn look_cached<S: Sample>(
    samples: &[[f32; 3]],
    stride: usize,
    rect: Rect,
    precision: Option<RawPrecision>,
    look: &LookTransform,
    scale: f32,
    out: &mut [S],
) {
    look_in_bands(rect, out, |rect, out| {
        let width = rect.width as usize;
        let row_len = width * 3;
        let (mut linear, mut rounded) = (Vec::new(), Vec::new());
        for (row, source_y) in (rect.y..rect.y + rect.height).enumerate() {
            let source = source_y as usize * stride + rect.x as usize;
            look_row(
                widen_cached(
                    precision,
                    samples[source..source + width].as_flattened(),
                    &mut rounded,
                ),
                look,
                scale,
                &mut linear,
                &mut out[row * row_len..(row + 1) * row_len],
            );
        }
        Ok(())
    })
    .expect("a cached read cannot fail");
}

/// [`RawStack::read_gained`] for a stored frame: each run is widened, then
/// looked, through buffers reused across the runs of a band.
fn look_stored<S: Sample>(
    frame: &StoredFrame,
    rect: Rect,
    look: &LookTransform,
    scale: f32,
    out: &mut [S],
) -> Result<(), RawError> {
    look_in_bands(rect, out, |rect, out| {
        let row_len = rect.width as usize * 3;
        let (mut halves, mut widened, mut linear) = (Vec::new(), Vec::new(), Vec::new());
        frame.read_runs(rect, |row, column, bytes| {
            let target = &mut out[row * row_len + column * 3..]
                [..bytes.len() / frame.precision.pixel_bytes() * 3];
            decode_pixels(bytes, frame.precision, &mut halves, &mut widened);
            look_row(&widened, look, scale, &mut linear, target);
        })
    })
}

/// [`RawStack::read_gained`] for a cached frame at every `step`-th column and
/// row of `rect`: only the lattice pixels are rounded and looked.
#[allow(clippy::too_many_arguments)] // `look_cached`'s inputs and the step
fn look_cached_lattice<S: Sample>(
    samples: &[[f32; 3]],
    stride: usize,
    rect: Rect,
    step: usize,
    precision: Option<RawPrecision>,
    look: &LookTransform,
    scale: f32,
    out: &mut [S],
) {
    let width = (rect.width as usize).div_ceil(step);
    let (mut row, mut rounded, mut linear) = (Vec::new(), Vec::new(), Vec::new());
    for (index, target) in out.chunks_exact_mut(width * 3).enumerate() {
        let source = (rect.y as usize + index * step) * stride + rect.x as usize;
        row.clear();
        row.extend((0..width).flat_map(|column| samples[source + column * step]));
        look_row(
            widen_cached(precision, &row, &mut rounded),
            look,
            scale,
            &mut linear,
            target,
        );
    }
}

/// [`RawStack::read_gained`] for a stored frame at every `step`-th column and
/// row of `rect`: only the lattice pixels are widened and looked.
fn look_stored_lattice<S: Sample>(
    frame: &StoredFrame,
    rect: Rect,
    step: usize,
    look: &LookTransform,
    scale: f32,
    out: &mut [S],
) -> Result<(), RawError> {
    let row_len = (rect.width as usize).div_ceil(step) * 3;
    let (mut halves, mut widened, mut linear) = (Vec::new(), Vec::new(), Vec::new());
    frame.read_lattice(rect, step, |row, column, bytes| {
        let target = &mut out[row * row_len + column * 3..]
            [..bytes.len() / frame.precision.pixel_bytes() * 3];
        decode_pixels(bytes, frame.precision, &mut halves, &mut widened);
        look_row(&widened, look, scale, &mut linear, target);
    })
}

/// The runs of `count` pixels from column `x` that each stay inside one
/// scratch block column, as `(first column, length)`.
fn block_segments(x: usize, count: usize) -> impl Iterator<Item = (usize, usize)> {
    let end = x + count;
    std::iter::successors(Some(x), |&start| {
        Some((start / SCRATCH_BLOCK + 1) * SCRATCH_BLOCK)
    })
    .take_while(move |&start| start < end)
    .map(move |start| {
        let stop = ((start / SCRATCH_BLOCK + 1) * SCRATCH_BLOCK).min(end);
        (start, stop - start)
    })
}

/// Applies `scale`, then the look, to `pixels` (three values each),
/// narrowing into `target`. Three passes over `linear`: the matrix, the
/// encode times [`WHITE`], then the narrowing.
fn look_row<S: Sample>(
    pixels: &[f32],
    look: &LookTransform,
    scale: f32,
    linear: &mut Vec<f32>,
    target: &mut [S],
) {
    linear.resize(pixels.len(), 0.0);
    for (mixed, pixel) in linear.chunks_exact_mut(3).zip(pixels.chunks_exact(3)) {
        let scaled = [pixel[0] * scale, pixel[1] * scale, pixel[2] * scale];
        mixed.copy_from_slice(&look.linear_f32(scaled));
    }
    encode_scaled(linear, WHITE);
    for (sample, value) in target.iter_mut().zip(linear.iter()) {
        *sample = S::narrow(*value);
    }
}

/// The 16-bit-scale value of look white.
const WHITE: f32 = 65_535.0;

impl TileReader for RawStack {
    fn sample_format(&self) -> SampleFormat {
        SampleFormat::F32
    }

    fn read_tile_into(
        &self,
        frame: usize,
        rect: Rect,
        out: &mut [u16],
    ) -> Result<(), AlgorithmError> {
        self.read_gained(frame, rect, NonZeroU32::MIN, UNIT_GAIN, out)
    }

    fn read_tile_gained_into(
        &self,
        frame: usize,
        rect: Rect,
        gain: u32,
        out: &mut [u16],
    ) -> Result<(), AlgorithmError> {
        self.read_gained(frame, rect, NonZeroU32::MIN, gain, out)
    }

    fn read_tile_f32_into(
        &self,
        frame: usize,
        rect: Rect,
        out: &mut [f32],
    ) -> Result<(), AlgorithmError> {
        self.read_gained(frame, rect, NonZeroU32::MIN, UNIT_GAIN, out)
    }

    fn read_tile_gained_f32_into(
        &self,
        frame: usize,
        rect: Rect,
        gain: u32,
        out: &mut [f32],
    ) -> Result<(), AlgorithmError> {
        self.read_gained(frame, rect, NonZeroU32::MIN, gain, out)
    }

    fn read_tile_step_into(
        &self,
        frame: usize,
        rect: Rect,
        step: NonZeroU32,
        _samples_per_pixel: u32,
        out: &mut [u16],
    ) -> Result<(), AlgorithmError> {
        self.read_gained(frame, rect, step, UNIT_GAIN, out)
    }

    fn read_tile_step_f32_into(
        &self,
        frame: usize,
        rect: Rect,
        step: NonZeroU32,
        _samples_per_pixel: u32,
        out: &mut [f32],
    ) -> Result<(), AlgorithmError> {
        self.read_gained(frame, rect, step, UNIT_GAIN, out)
    }

    fn read_tile_gained_step_into(
        &self,
        frame: usize,
        rect: Rect,
        step: NonZeroU32,
        _samples_per_pixel: u32,
        gain: u32,
        out: &mut [u16],
    ) -> Result<(), AlgorithmError> {
        self.read_gained(frame, rect, step, gain, out)
    }

    fn read_tile_gained_step_f32_into(
        &self,
        frame: usize,
        rect: Rect,
        step: NonZeroU32,
        _samples_per_pixel: u32,
        gain: u32,
        out: &mut [f32],
    ) -> Result<(), AlgorithmError> {
        self.read_gained(frame, rect, step, gain, out)
    }

    fn linear_means(&self, frame: usize) -> Result<Option<[f64; 3]>, AlgorithmError> {
        let developed = self.developed(frame).map_err(crate::io::FrameError::from)?;
        Ok(Some(developed.means()))
    }

    /// The buffer one read of a file-backed frame fills block by block; none
    /// when the frames are in memory.
    fn read_scratch_bytes(&self, _width: u32, _height: u32) -> u64 {
        if self.store.get().is_some_and(|store| store.0.in_memory) {
            return 0;
        }
        let (frame_width, frame_height) = self.dimensions();
        read_buffer_bytes(
            frame_width as usize,
            frame_height as usize,
            self.store_precision().pixel_bytes(),
        ) as u64
    }

    /// Every scratch block a `width x height` read can touch at any origin,
    /// clamped to the frame; none when the frames are in memory.
    fn read_page_cache_bytes(&self, width: u32, height: u32) -> u64 {
        if self.store.get().is_some_and(|store| store.0.in_memory) {
            return 0;
        }
        let (frame_width, frame_height) = self.dimensions();
        block_span(width, frame_width)
            * block_span(height, frame_height)
            * self.store_precision().pixel_bytes() as u64
    }
}

/// A new scratch directory under `root`.
fn create_scratch_dir(root: &Path) -> Result<ScratchDir, RawError> {
    ScratchDir::create_in(root).map_err(|error| match error {
        TileError::Scratch { path, source } => RawError::Scratch { path, source },
        other => RawError::Scratch {
            path: root.to_path_buf(),
            source: std::io::Error::other(other),
        },
    })
}

/// How many frames develop at once: `workers`, no more than `budget_bytes`
/// holds `required`-byte decode reservations for, no more than `frames` or
/// the open-file limit leaves room for, and at least one.
pub(crate) fn develop_threads(
    workers: usize,
    budget_bytes: u64,
    required: u64,
    frames: usize,
) -> usize {
    workers
        .min(usize::try_from(budget_bytes / required.max(1)).unwrap_or(usize::MAX))
        .min(frames)
        .min(descriptor_bounds(open_file_limit()).0)
        .max(1)
}

/// The pixels along one axis of the scratch blocks a read of `n` pixels can
/// touch at any origin, at most `dim`.
fn block_span(n: u32, dim: u32) -> u64 {
    let blocks = (n as usize + SCRATCH_BLOCK - 1).div_ceil(SCRATCH_BLOCK);
    (blocks * SCRATCH_BLOCK).min(dim as usize) as u64
}

/// Bytes `frames` developed frames of `width` x `height` occupy in scratch
/// files; `None` when the total overflows `u64`.
fn scratch_bytes(frames: usize, width: u32, height: u32, precision: RawPrecision) -> Option<u64> {
    u64::from(width)
        .checked_mul(u64::from(height))?
        .checked_mul(precision.pixel_bytes() as u64)?
        .checked_mul(frames as u64)
}

const IDENTITY_MATRIX: [[f32; 3]; 3] = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];

/// Opens every file's metadata, refusing a set whose frames differ in
/// dimensions, camera or CFA.
fn open_frames(paths: &[PathBuf]) -> Result<Vec<RawFrame>, RawError> {
    let Some(first_path) = paths.first() else {
        return Err(RawError::NoFrames);
    };
    let first = open_frame(first_path)?;
    let dimensions = (first.desc.width, first.desc.height);
    let mut frames = Vec::with_capacity(paths.len());
    frames.push(first);
    for path in &paths[1..] {
        let frame = open_frame(path)?;
        let found = (frame.desc.width, frame.desc.height);
        if found != dimensions {
            return Err(RawError::FrameMismatch {
                path: path.clone(),
                first: dimensions,
                found,
            });
        }
        let first_metadata = &frames[0].metadata;
        if (frame.metadata.make.as_str(), frame.metadata.model.as_str())
            != (first_metadata.make.as_str(), first_metadata.model.as_str())
        {
            return Err(RawError::MetadataMismatch {
                path: path.clone(),
                property: "camera",
                first: format!("{}/{}", first_metadata.make, first_metadata.model),
                found: format!("{}/{}", frame.metadata.make, frame.metadata.model),
            });
        }
        if (
            &frame.metadata.cfa,
            frame.metadata.cfa_width,
            frame.metadata.cfa_height,
        ) != (
            &first_metadata.cfa,
            first_metadata.cfa_width,
            first_metadata.cfa_height,
        ) {
            return Err(RawError::MetadataMismatch {
                path: path.clone(),
                property: "CFA",
                first: format!(
                    "{:?}/{}x{}",
                    first_metadata.cfa,
                    first_metadata.cfa_width.unwrap_or(0),
                    first_metadata.cfa_height.unwrap_or(0)
                ),
                found: format!(
                    "{:?}/{}x{}",
                    frame.metadata.cfa,
                    frame.metadata.cfa_width.unwrap_or(0),
                    frame.metadata.cfa_height.unwrap_or(0)
                ),
            });
        }
        frames.push(frame);
    }
    Ok(frames)
}

/// The frame with the largest decode reservation, and that reservation.
fn largest_reservation(frames: &[RawFrame]) -> Result<(&RawFrame, u64), RawError> {
    let mut largest = None;
    for frame in frames {
        let required = reservation_bytes(frame)?;
        if largest.is_none_or(|(_, most)| required > most) {
            largest = Some((frame, required));
        }
    }
    Ok(largest.expect("a RAW stack holds at least one frame"))
}

fn reservation_bytes(frame: &RawFrame) -> Result<u64, RawError> {
    u64::from(frame.metadata.raw_width)
        .checked_mul(u64::from(frame.metadata.raw_height))
        .and_then(|pixels| pixels.checked_mul(DECODE_PEAK_BYTES_PER_PIXEL))
        .and_then(|decode_and_develop| decode_and_develop.checked_add(frame.desc.file_size))
        .ok_or_else(|| RawError::BudgetOverflow {
            path: frame.metadata.path.clone(),
        })
}

/// The process-wide pool every develop's decoder loops run on, built on first
/// use.
fn develop_pool(path: &Path) -> Result<&'static rayon::ThreadPool, RawError> {
    static POOL: OnceLock<rayon::ThreadPool> = OnceLock::new();
    if let Some(pool) = POOL.get() {
        return Ok(pool);
    }
    let pool = rayon::ThreadPoolBuilder::new()
        .thread_name(|index| format!("focusforge-develop-{index}"))
        .panic_handler(crate::pool::log_worker_panic)
        .build()
        .map_err(|source| RawError::Io {
            path: path.to_path_buf(),
            source: std::io::Error::other(source),
        })?;
    Ok(POOL.get_or_init(|| pool))
}

/// Camera-linear RGB of the file: black and white levels, demosaic and the
/// sensor's default crop, nothing else.
fn develop(path: &Path) -> Result<LinearFrame, RawError> {
    let stamp = FileStamp::of(path);
    let source = RawSource::new(path).map_err(|source| RawError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let decoder = seam(path, || rawler::get_decoder(&source))?;
    let mut image = seam(path, || {
        let _decode = crate::timing::measurement_scope("raw_tile_decode");
        decoder.raw_image(&source, &RawDecodeParams::default(), false)
    })?;
    cache_header(path, stamp, Arc::new(emptied(&mut image)));
    let steps = [
        ProcessingStep::Rescale,
        ProcessingStep::Demosaic,
        ProcessingStep::FujiRotate,
        ProcessingStep::CropActiveArea,
        ProcessingStep::CropDefault,
    ];
    let intermediate = seam(path, || {
        let _develop = crate::timing::measurement_scope("raw_develop");
        RawDevelop::new_with(&steps).develop_intermediate(&image)
    })?;
    let (width, height, samples, monochrome) = match intermediate {
        Intermediate::ThreeColor(pixels) => (pixels.width, pixels.height, pixels.data, false),
        Intermediate::Monochrome(pixels) => (
            pixels.width,
            pixels.height,
            pixels.data.into_iter().map(|value| [value; 3]).collect(),
            true,
        ),
        Intermediate::FourColor(_) => {
            return Err(RawError::Unsupported {
                path: path.to_path_buf(),
                make: String::new(),
                model: String::new(),
                detail: "development did not produce RGB".to_string(),
            });
        }
    };
    let means = channel_means(&samples);
    Ok(LinearFrame {
        width: width as u32,
        height: height as u32,
        samples,
        means,
        monochrome,
    })
}

/// Runs `develop` on the develop pool. The decoder runs its own rayon loops,
/// on a pool no reader runs on: a loop that waits on a global worker can pick
/// up a reader's job, and that reader blocks on this very develop. The caller
/// may itself be a pool worker, which picks up its own pool's jobs while it
/// waits, so a plain thread enters the develop pool.
fn on_develop_pool<T: Send>(
    path: &Path,
    develop: impl FnOnce() -> Result<T, RawError> + Send,
) -> Result<T, RawError> {
    let pool = develop_pool(path)?;
    std::thread::scope(|scope| {
        scope
            .spawn(|| pool.install(develop))
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
    })
}

/// A RAW frame read at half width and half height: each 2 x 2 Bayer cell or
/// block of linear RGB becomes one RGB pixel, then the look of the full read
/// applies.
#[derive(Debug)]
pub struct BinnedFrame {
    /// Width in binned pixels.
    pub width: u32,
    /// Height in binned pixels.
    pub height: u32,
    /// Interleaved RGB on the 16-bit look scale, before any highlight clip.
    pub samples: Vec<f32>,
}

/// Peak bytes of a Bayer binned read per source pixel: the u16 mosaic beside
/// its f32 copy while levels apply (6), then the f32 mosaic beside the
/// half-size RGB (4 + 3).
const BAYER_BINNED_PEAK_BYTES_PER_PIXEL: u64 = 7;

/// Peak bytes of a linear binned read per source pixel: the u16 RGB decode
/// (6) beside the half-size f32 RGB (3).
const LINEAR_BINNED_PEAK_BYTES_PER_PIXEL: u64 = 9;

/// What [`read_binned`] reads from a file, known from its header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BinnedReadPlan {
    /// Width of the full read; the binned read is half of it, rounded down.
    pub width: u32,
    /// Height of the full read; the binned read is half of it, rounded down.
    pub height: u32,
    /// Bytes [`read_binned`] holds at its peak, the mapped file included.
    pub peak_bytes: u64,
}

/// The binned read of the file at `path`, from its header alone; a DNG's
/// pixels are not decoded. Refuses with [`RawError::Unsupported`] what
/// [`read_binned`] refuses.
pub fn binned_read_plan(path: &Path) -> Result<BinnedReadPlan, RawError> {
    let frame = open_frame(path)?;
    let per_pixel = frame
        .binned_bytes_per_pixel
        .ok_or_else(|| unbinnable(path, &frame.metadata.make, &frame.metadata.model))?;
    let peak_bytes = u64::from(frame.metadata.raw_width)
        .checked_mul(u64::from(frame.metadata.raw_height))
        .and_then(|pixels| pixels.checked_mul(per_pixel))
        .and_then(|decode| decode.checked_add(frame.desc.file_size))
        .ok_or_else(|| RawError::BudgetOverflow {
            path: path.to_path_buf(),
        })?;
    Ok(BinnedReadPlan {
        width: frame.desc.width,
        height: frame.desc.height,
        peak_bytes,
    })
}

/// The file at `path` read through 2 x 2 binning instead of a
/// full-resolution develop, at half the developed width and height, through
/// the same levels, crop, white balance, colour matrix and transfer curve as
/// the full read. Reads an RGB Bayer mosaic and linear RGB with three samples
/// per pixel; refuses anything else with [`RawError::Unsupported`].
pub fn read_binned(path: &Path) -> Result<BinnedFrame, RawError> {
    panic_boundary(path, || {
        binned_read_plan(path)?;
        let frame = on_develop_pool(path, || develop_binned(path))?;
        let look = reference_look(path)?;
        let row = frame.width as usize;
        let mut samples = vec![0.0; frame.samples.len() * 3];
        let mut linear = Vec::new();
        for (pixels, target) in frame.samples.chunks(row).zip(samples.chunks_mut(row * 3)) {
            look_row(pixels.as_flattened(), &look, 1.0, &mut linear, target);
        }
        Ok(BinnedFrame {
            width: frame.width,
            height: frame.height,
            samples,
        })
    })
}

/// How a frame is reduced to half size.
enum Binning {
    /// Each 2 x 2 cell of an RGB Bayer mosaic becomes one RGB pixel.
    Bayer(Box<CFAConfig>),
    /// Each 2 x 2 block of linear RGB pixels is averaged.
    Linear,
}

/// How `image` can be binned.
fn binnable(path: &Path, image: &RawImage) -> Result<Binning, RawError> {
    match &image.photometric {
        RawPhotometricInterpretation::Cfa(config)
            if config.cfa.is_rgb()
                && config.sensor == SensorType::Bayer
                && image.cpp == 1
                && image.fuji_rotation_width.is_none() =>
        {
            Ok(Binning::Bayer(Box::new(config.clone())))
        }
        RawPhotometricInterpretation::LinearRaw if image.cpp == 3 => Ok(Binning::Linear),
        _ => Err(unbinnable(path, &image.camera.make, &image.camera.model)),
    }
}

fn unbinnable(path: &Path, make: &str, model: &str) -> RawError {
    RawError::Unsupported {
        path: path.to_path_buf(),
        make: make.to_string(),
        model: model.to_string(),
        detail: "binning needs an RGB Bayer mosaic or linear RGB".to_string(),
    }
}

/// Camera-linear RGB of the file at half size: black and white levels, 2 x 2
/// binning (a Bayer cell over the active area gives red and blue as read and
/// the two greens averaged; linear RGB averages each block) and the default
/// crop on the binned grid.
fn develop_binned(path: &Path) -> Result<LinearFrame, RawError> {
    let stamp = FileStamp::of(path);
    let source = RawSource::new(path).map_err(|source| RawError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let decoder = seam(path, || rawler::get_decoder(&source))?;
    let mut image = seam(path, || {
        let _decode = crate::timing::measurement_scope("raw_tile_decode");
        decoder.raw_image(&source, &RawDecodeParams::default(), false)
    })?;
    cache_header(path, stamp, Arc::new(emptied(&mut image)));
    let mut rgb = match binnable(path, &image)? {
        Binning::Bayer(config) => {
            seam(path, || image.apply_scaling())?;
            let mosaic = match std::mem::replace(&mut image.data, RawImageData::Float(Vec::new())) {
                RawImageData::Float(mosaic) => mosaic,
                RawImageData::Integer(_) => unreachable!("scaling leaves float samples"),
            };
            let mosaic = PixF32::new_with(mosaic, image.width, image.height);
            let area = image.active_area.unwrap_or(mosaic.rect());
            Superpixel3Channel::new().demosaic(&mosaic, &config.cfa, &config.colors, area)
        }
        // No active-area crop: the full develop does not crop it for linear
        // RGB either, and the default crop below adapts to it alike.
        Binning::Linear => {
            let (black, white) = (image.blacklevel.as_vec(), image.whitelevel.as_vec());
            // rawler's scaling applies one level to all channels or one per
            // channel and leaves other counts unscaled. A header read without
            // a BlackLevel tag holds one default level; the decoded frame
            // holds one zero level per channel.
            if !matches!((black.len(), white.len()), (1, 1) | (3, 3)) {
                return Err(RawError::Unsupported {
                    path: path.to_path_buf(),
                    make: image.camera.make.clone(),
                    model: image.camera.model.clone(),
                    detail: format!(
                        "binning needs one black and white level, or one per channel; found {} and {}",
                        black.len(),
                        white.len()
                    ),
                });
            }
            let data = std::mem::replace(&mut image.data, RawImageData::Integer(Vec::new()));
            let (width, height) = (image.width, image.height);
            let binned = match &data {
                RawImageData::Integer(samples) => {
                    bin_linear(samples, width, height, &black, &white)
                }
                RawImageData::Float(samples) => bin_linear(samples, width, height, &black, &white),
            };
            RgbF32::new_with(binned, width / 2, height / 2)
        }
    };
    if let Some(mut crop) = image.crop_area.or(image.active_area) {
        if let Some(active) = &image.active_area {
            crop = crop.adapt(active);
        }
        crop.scale(0.5);
        if crop.d != rgb.dim() {
            rgb = rgb.crop(crop);
        }
    }
    let means = channel_means(&rgb.data);
    Ok(LinearFrame {
        width: rgb.width as u32,
        height: rgb.height as u32,
        samples: rgb.data,
        means,
        monochrome: false,
    })
}

/// Interleaved RGB `samples` of a `width x height` frame averaged over each
/// 2 x 2 block, after the levels of rawler's own scaling: per channel,
/// `max(v - black, 0) / (white - black)`, one level for all channels or one
/// each. An odd last row or column is dropped.
fn bin_linear<T: Copy + Into<f32> + Sync>(
    samples: &[T],
    width: usize,
    height: usize,
    black: &[f32],
    white: &[f32],
) -> Vec<[f32; 3]> {
    use rayon::prelude::{IndexedParallelIterator, ParallelIterator, ParallelSliceMut};

    let level: [usize; 3] = std::array::from_fn(|c| if black.len() == 1 { 0 } else { c });
    let black = level.map(|i| black[i]);
    let range = std::array::from_fn::<f32, 3, _>(|c| white[level[c]] - black[c]);
    let row = width * 3;
    let (half_width, half_height) = (width / 2, height / 2);
    let mut binned = vec![[0.0_f32; 3]; half_width * half_height];
    binned
        .par_chunks_mut(half_width.max(1))
        .enumerate()
        .for_each(|(y, out)| {
            let top = &samples[2 * y * row..][..row];
            let bottom = &samples[(2 * y + 1) * row..][..row];
            for (x, pixel) in out.iter_mut().enumerate() {
                *pixel = std::array::from_fn(|c| {
                    let scaled = |value: T| {
                        let value = value.into() - black[c];
                        (if value.is_sign_negative() { 0.0 } else { value }) / range[c]
                    };
                    let at = 6 * x + c;
                    (scaled(top[at])
                        + scaled(top[at + 3])
                        + scaled(bottom[at])
                        + scaled(bottom[at + 3]))
                        / 4.0
                });
            }
        });
    binned
}

fn channel_means(samples: &[[f32; 3]]) -> [f64; 3] {
    let mut sums = [0.0_f64; 3];
    for pixel in samples {
        for (sum, value) in sums.iter_mut().zip(pixel) {
            *sum += f64::from(*value);
        }
    }
    sums.map(|sum| sum / samples.len().max(1) as f64)
}

/// What identifies the content of a file between two reads.
#[derive(Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    len: u64,
    modified: Option<SystemTime>,
}

impl FileStamp {
    fn of(path: &Path) -> Option<Self> {
        let metadata = std::fs::metadata(path).ok()?;
        Some(Self {
            len: metadata.len(),
            modified: metadata.modified().ok(),
        })
    }
}

type HeaderCache = HashMap<PathBuf, (FileStamp, Arc<RawImage>)>;

/// The headers of the RAW files read in this process, keyed by path and valid
/// while the file keeps its length and modified time. rawler decodes a DNG's
/// pixels whatever a header read asks, so a header is read from the file once.
fn header_cache() -> &'static Mutex<HeaderCache> {
    static CACHE: OnceLock<Mutex<HeaderCache>> = OnceLock::new();
    CACHE.get_or_init(Mutex::default)
}

fn cache_header(path: &Path, stamp: Option<FileStamp>, header: Arc<RawImage>) {
    if let Some(stamp) = stamp {
        header_cache()
            .lock()
            .expect("the header cache is never held across a panic")
            .insert(path.to_path_buf(), (stamp, header));
    }
}

#[cfg(test)]
fn header_cached(path: &Path) -> bool {
    header_cache()
        .lock()
        .expect("the header cache is never held across a panic")
        .contains_key(path)
}

/// The header-only [`RawImage`] of the file at `path`: camera facts and
/// colour data, no pixels.
fn reference_image(path: &Path) -> Result<Arc<RawImage>, RawError> {
    let stamp = FileStamp::of(path);
    if let Some(stamp) = stamp {
        let cache = header_cache()
            .lock()
            .expect("the header cache is never held across a panic");
        if let Some((cached, header)) = cache.get(path)
            && *cached == stamp
        {
            return Ok(header.clone());
        }
    }
    let mut image = read_reference_image(path)?;
    image.data = RawImageData::Integer(Vec::new());
    let header = Arc::new(image);
    cache_header(path, stamp, header.clone());
    Ok(header)
}

/// A copy of `image` with an empty pixel buffer; the pixels are not copied.
fn emptied(image: &mut RawImage) -> RawImage {
    let data = std::mem::replace(&mut image.data, RawImageData::Integer(Vec::new()));
    let header = image.clone();
    image.data = data;
    header
}

/// Reads the header of the file at `path` from the file.
fn read_reference_image(path: &Path) -> Result<RawImage, RawError> {
    #[cfg(test)]
    header_reads::count(path);
    let source = RawSource::new(path).map_err(|source| RawError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let decoder = seam(path, || rawler::get_decoder(&source))?;
    seam(path, || {
        decoder.raw_image(&source, &RawDecodeParams::default(), true)
    })
}

/// The spans [`BlockSource::span`] served on this thread, for tests of the
/// read-ahead.
#[cfg(test)]
mod read_spans {
    use std::cell::RefCell;
    use std::ops::Range;

    thread_local! {
        static SPANS: RefCell<Vec<Range<usize>>> = const { RefCell::new(Vec::new()) };
    }

    pub(super) fn log(span: &Range<usize>) {
        SPANS.with(|spans| spans.borrow_mut().push(span.clone()));
    }

    pub(super) fn take() -> Vec<Range<usize>> {
        SPANS.with(|spans| std::mem::take(&mut *spans.borrow_mut()))
    }
}

/// The chunk reads [`read_ahead`] made on this thread, and a hook run after
/// each, for tests of the read-ahead.
#[cfg(test)]
mod read_chunks {
    use std::cell::RefCell;
    use std::ops::Range;

    type Hook = Box<dyn FnMut(&Range<usize>)>;

    thread_local! {
        static CHUNKS: RefCell<Vec<Range<usize>>> = const { RefCell::new(Vec::new()) };
        static AFTER: RefCell<Option<Hook>> = const { RefCell::new(None) };
    }

    pub(super) fn log(chunk: &Range<usize>) {
        CHUNKS.with(|chunks| chunks.borrow_mut().push(chunk.clone()));
        AFTER.with(|after| {
            if let Some(hook) = after.borrow_mut().as_mut() {
                hook(chunk);
            }
        });
    }

    pub(super) fn after_each(hook: impl FnMut(&Range<usize>) + 'static) {
        AFTER.with(|after| *after.borrow_mut() = Some(Box::new(hook)));
    }

    pub(super) fn take() -> Vec<Range<usize>> {
        AFTER.with(|after| *after.borrow_mut() = None);
        CHUNKS.with(|chunks| std::mem::take(&mut *chunks.borrow_mut()))
    }
}

/// Per-path count of header reads from a file, for tests of the header cache.
#[cfg(test)]
mod header_reads {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::{Mutex, OnceLock};

    fn reads() -> &'static Mutex<HashMap<PathBuf, usize>> {
        static READS: OnceLock<Mutex<HashMap<PathBuf, usize>>> = OnceLock::new();
        READS.get_or_init(Mutex::default)
    }

    pub(super) fn count(path: &Path) {
        *reads()
            .lock()
            .expect("the read counts are never held across a panic")
            .entry(path.to_path_buf())
            .or_default() += 1;
    }

    pub(super) fn of(path: &Path) -> usize {
        reads()
            .lock()
            .expect("the read counts are never held across a panic")
            .get(path)
            .copied()
            .unwrap_or(0)
    }
}

/// The look transform of the camera that took the file at `path`, from its
/// metadata alone.
fn reference_look(path: &Path) -> Result<LookTransform, RawError> {
    Ok(LookTransform::from_image(reference_image(path)?.as_ref()))
}

/// The highlight clip for the document of a RAW stack whose first frame is
/// `first_frame`, fused from frames read with the equalization `gains` (empty
/// without equalization). The sensor saturation point is the lowest gain, in
/// camera-linear units, since a fused pixel cannot say which frame it came
/// from. `None` for a TIFF or JPEG source, classified by extension without
/// opening the file, and for a monochrome RAW source.
pub fn highlight_clip(
    first_frame: &Path,
    gains: &[u32],
) -> Result<Option<HighlightClip>, RawError> {
    if !has_extension(first_frame, RAW_EXTENSIONS) {
        return Ok(None);
    }
    panic_boundary(first_frame, || {
        let image = reference_image(first_frame)?;
        if image.is_monochrome() {
            return Ok(None);
        }
        let saturation = gains
            .iter()
            .min()
            .map_or(1.0, |&gain| f64::from(gain) / f64::from(UNIT_GAIN));
        Ok(Some(HighlightClip::new(
            LookTransform::from_image(&image),
            saturation,
        )))
    })
}

/// The clip a document narrows with: [`highlight_clip`] for a three-channel
/// `F32` document, `None` for anything else, for a source whose clip cannot be
/// built (missing, moved or unreadable) and when there is no source. A
/// 16-bit document opens no file.
pub fn document_clip(
    first_frame: Option<&Path>,
    gains: &[u32],
    format: SampleFormat,
    samples_per_pixel: u32,
) -> Option<HighlightClip> {
    if format != SampleFormat::F32 || samples_per_pixel != 3 {
        return None;
    }
    highlight_clip(first_frame?, gains).ok().flatten()
}

/// Narrows an `f32` document band to `out`, resized to `band`'s length: with
/// `clip` the highlights clip in camera space, without it each sample clamps
/// onto the 16-bit scale. `clip` implies an interleaved RGB band.
pub(crate) fn narrow_document_band(clip: Option<&HighlightClip>, band: &[f32], out: &mut Vec<u16>) {
    out.resize(band.len(), 0);
    match clip {
        Some(clip) => clip.narrow_band(band, out),
        None => {
            for (narrowed, &sample) in out.iter_mut().zip(band) {
                *narrowed = <u16 as Sample>::narrow(sample);
            }
        }
    }
}

/// One of a camera's XYZ-to-camera matrices with the DNG light-source code of
/// the illuminant it was measured under.
#[derive(Debug, Clone, PartialEq)]
pub struct DngMatrix {
    /// DNG `CalibrationIlluminant` code.
    pub illuminant: u16,
    /// Row-major XYZ-to-camera matrix.
    pub xyz_to_camera: [f32; 9],
    /// Row-major `CameraCalibration` of the slot this matrix came from, when
    /// the file has one.
    pub calibration: Option<[f32; 9]>,
}

/// What a DNG needs to describe the camera space of a RAW stack's document:
/// the look transform whose inverse leads back to it, and the colour tags of
/// the first frame, the frame the look was taken from.
#[derive(Debug, Clone)]
pub struct DngColour {
    /// Camera-linear to look-space transform of the first frame.
    pub look: LookTransform,
    /// Camera make, cleaned to a short consistent name.
    pub make: String,
    /// Camera model, cleaned to a short consistent name.
    pub model: String,
    /// `make` and `model` joined: the DNG's unique camera model.
    pub unique_model: String,
    /// TIFF Orientation of the frame, `None` when the file carries none.
    pub orientation: Option<u16>,
    /// The camera's matrices with a known colour temperature, at most two,
    /// the lower colour temperature first.
    pub matrices: Vec<DngMatrix>,
    /// As-shot neutral: the reciprocal of the white-balance multipliers,
    /// normalised to green = 1.
    pub as_shot_neutral: [f64; 3],
    /// `AnalogBalance` of the first frame, when the file has one.
    pub analog_balance: Option<[f64; 3]>,
}

/// Correlated colour temperature in kelvin of the illuminants a camera
/// matrix is commonly measured under.
fn colour_temperature(illuminant: Illuminant) -> Option<u32> {
    Some(match illuminant {
        Illuminant::A => 2856,
        Illuminant::Tungsten => 2850,
        Illuminant::B => 4874,
        Illuminant::D50 => 5003,
        Illuminant::Daylight => 5500,
        Illuminant::D55 => 5503,
        Illuminant::D65 => 6504,
        Illuminant::C => 6774,
        Illuminant::D75 => 7504,
        _ => return None,
    })
}

/// A DNG's `CameraCalibration` matrices keyed by the `CalibrationIlluminant`
/// code of their slot, and its `AnalogBalance`. Empty for other formats.
#[derive(Default)]
struct Calibration {
    by_illuminant: Vec<(u16, [f32; 9])>,
    analog_balance: Option<[f64; 3]>,
}

fn calibration(path: &Path) -> Result<Calibration, RawError> {
    let source = RawSource::new(path).map_err(|source| RawError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let decoder = seam(path, || rawler::get_decoder(&source))?;
    let Some(root) = seam(path, || decoder.ifd(WellKnownIFD::Root))? else {
        return Ok(Calibration::default());
    };
    const TAG_CAMERA_CALIBRATION_1: u16 = 50723;
    const TAG_CAMERA_CALIBRATION_2: u16 = 50724;
    const TAG_ANALOG_BALANCE: u16 = 50727;
    const TAG_CALIBRATION_ILLUMINANT_1: u16 = 50778;
    const TAG_CALIBRATION_ILLUMINANT_2: u16 = 50779;
    let slots = [
        (TAG_CALIBRATION_ILLUMINANT_1, TAG_CAMERA_CALIBRATION_1),
        (TAG_CALIBRATION_ILLUMINANT_2, TAG_CAMERA_CALIBRATION_2),
    ];
    let by_illuminant = slots
        .into_iter()
        .filter_map(|(illuminant_tag, calibration_tag)| {
            let illuminant =
                u16::try_from(root.get_entry(illuminant_tag)?.value.force_u32(0)).ok()?;
            let values = values_f32(root.get_entry(calibration_tag))?;
            Some((illuminant, values.try_into().ok()?))
        })
        .collect();
    let analog_balance = values_f32(root.get_entry(TAG_ANALOG_BALANCE))
        .and_then(|values| <[f32; 3]>::try_from(values).ok())
        .map(|values| values.map(f64::from))
        .filter(|values| values.iter().all(|v| v.is_finite() && *v > 0.0));
    Ok(Calibration {
        by_illuminant,
        analog_balance,
    })
}

/// The DNG colour data of the camera that took the file at `path`, read from
/// the same header as the stack's look transform, so look and tags cannot
/// disagree.
///
/// A monochrome sensor, a camera with no 3x3 matrix of known colour
/// temperature and a file without usable as-shot multipliers are refused
/// with [`RawError::Unsupported`].
pub fn dng_colour(path: &Path) -> Result<DngColour, RawError> {
    panic_boundary(path, || {
        let image = reference_image(path)?;
        let refuse = |detail: &str| RawError::Unsupported {
            path: path.to_path_buf(),
            make: image.clean_make.clone(),
            model: image.clean_model.clone(),
            detail: detail.to_string(),
        };
        if image.is_monochrome() {
            return Err(refuse("a monochrome sensor has no camera colour space"));
        }
        let wb = image.wb_coeffs;
        if !wb[..3].iter().all(|c| c.is_finite() && *c > 0.0) {
            return Err(refuse("the file carries no as-shot white balance"));
        }
        let mut matrices: Vec<(u32, DngMatrix)> = image
            .color_matrix
            .iter()
            .filter_map(|(&illuminant, flat)| {
                Some((
                    colour_temperature(illuminant)?,
                    DngMatrix {
                        illuminant: illuminant as u16,
                        xyz_to_camera: flat.as_slice().try_into().ok()?,
                        calibration: None,
                    },
                ))
            })
            .collect();
        matrices.sort_by_key(|(kelvin, _)| *kelvin);
        let Some(coolest) = matrices.first().cloned() else {
            return Err(refuse("the file carries no colour matrix"));
        };
        let mut chosen = vec![coolest.1];
        if matrices.len() > 1 {
            chosen.extend(matrices.pop().map(|(_, matrix)| matrix));
        }
        let calibration = calibration(path)?;
        for matrix in &mut chosen {
            matrix.calibration = calibration
                .by_illuminant
                .iter()
                .find(|(illuminant, _)| *illuminant == matrix.illuminant)
                .map(|(_, calibration)| *calibration);
        }
        Ok(DngColour {
            look: LookTransform::from_image(&image),
            make: image.clean_make.clone(),
            model: image.clean_model.clone(),
            unique_model: format!("{} {}", image.clean_make, image.clean_model),
            orientation: Some(image.orientation.to_u16()).filter(|&o| o != 0),
            matrices: chosen,
            as_shot_neutral: [0, 1, 2].map(|c| f64::from(wb[1]) / f64::from(wb[c])),
            analog_balance: calibration.analog_balance,
        })
    })
}

fn open_frame(path: &Path) -> Result<RawFrame, RawError> {
    if path
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("dng"))
    {
        return open_dng(path);
    }
    open_dummy(path)
}

fn open_dng(path: &Path) -> Result<RawFrame, RawError> {
    panic_boundary(path, || open_dng_inner(path))
}

fn open_dng_inner(path: &Path) -> Result<RawFrame, RawError> {
    let source = RawSource::new(path).map_err(|source| RawError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let decoder = seam(path, || rawler::get_decoder(&source))?;
    let params = RawDecodeParams::default();
    let raw =
        seam(path, || decoder.ifd(WellKnownIFD::Raw))?.ok_or_else(|| RawError::Unsupported {
            path: path.to_path_buf(),
            make: String::new(),
            model: String::new(),
            detail: "decoder exposes no raw header".to_string(),
        })?;
    let width = raw
        .get_entry(256_u16)
        .map(|entry| entry.value.force_u32(0))
        .ok_or_else(|| missing_mandatory_tag(path, "ImageWidth"))?;
    let height = raw
        .get_entry(257_u16)
        .map(|entry| entry.value.force_u32(0))
        .ok_or_else(|| missing_mandatory_tag(path, "ImageLength"))?;
    let general = seam(path, || decoder.raw_metadata(&source, &params))?;
    let capture_time_original = general.exif.date_time_original.clone();
    let capture_time = capture_time_original
        .as_deref()
        .and_then(parse_exif_datetime)
        .and_then(|time| u64::try_from(time.epoch_seconds).ok())
        .and_then(|seconds| {
            std::time::UNIX_EPOCH.checked_add(std::time::Duration::from_secs(seconds))
        });
    let active_area = values_u32(raw.get_entry(50829_u16));
    let (active_x, active_y, active_width, active_height) = match active_area.as_deref() {
        None => (0, 0, width, height),
        Some([top, left, bottom, right]) if bottom >= top && right >= left => {
            (*left, *top, right - left, bottom - top)
        }
        _ => {
            return Err(RawError::Decode {
                path: path.to_path_buf(),
                detail: "invalid ActiveArea".to_string(),
            });
        }
    };
    if active_x.checked_add(active_width) > Some(width)
        || active_y.checked_add(active_height) > Some(height)
    {
        return Err(RawError::Decode {
            path: path.to_path_buf(),
            detail: "ActiveArea is outside image bounds".to_string(),
        });
    }
    let default_crop_x = raw
        .get_entry(50719_u16)
        .map(|entry| entry.value.force_u32(0))
        .unwrap_or(0);
    let default_crop_y = raw
        .get_entry(50719_u16)
        .map(|entry| entry.value.force_u32(1))
        .unwrap_or(0);
    let output_width = raw
        .get_entry(50720_u16)
        .map(|entry| entry.value.force_u32(0))
        .unwrap_or(active_width);
    let output_height = raw
        .get_entry(50720_u16)
        .map(|entry| entry.value.force_u32(1))
        .unwrap_or(active_height);
    let crop_x = active_x
        .checked_add(default_crop_x)
        .ok_or_else(|| RawError::Decode {
            path: path.to_path_buf(),
            detail: "DefaultCropOrigin overflows".to_string(),
        })?;
    let crop_y = active_y
        .checked_add(default_crop_y)
        .ok_or_else(|| RawError::Decode {
            path: path.to_path_buf(),
            detail: "DefaultCropOrigin overflows".to_string(),
        })?;
    if crop_x.checked_add(output_width) > Some(active_x + active_width)
        || crop_y.checked_add(output_height) > Some(active_y + active_height)
    {
        return Err(RawError::Decode {
            path: path.to_path_buf(),
            detail: "DefaultCrop is outside ActiveArea".to_string(),
        });
    }
    let metadata = RawMetadata {
        path: path.to_path_buf(),
        make: general.make,
        model: general.model,
        serial_number: general.exif.serial_number.clone(),
        capture_time_original,
        capture_time,
        raw_width: width,
        raw_height: height,
        output_width,
        output_height,
        crop_x,
        crop_y,
        storage_bits: raw.get_entry(258_u16).map(|entry| entry.value.force_u16(0)),
        decoder_bits: None,
        black_levels: values_f32(raw.get_entry(50714_u16)),
        white_levels: values_u32(raw.get_entry(50717_u16)),
        cfa: raw.get_entry(33422_u16).map(|entry| {
            shift_cfa(
                entry.value.get_data(),
                raw.get_entry(33421_u16)
                    .map(|dimensions| dimensions.value.force_u16(0))
                    .unwrap_or(0),
                raw.get_entry(33421_u16)
                    .map(|dimensions| dimensions.value.force_u16(1))
                    .unwrap_or(0),
                active_x,
                active_y,
            )
        }),
        cfa_width: raw
            .get_entry(33421_u16)
            .map(|entry| entry.value.force_u16(0)),
        cfa_height: raw
            .get_entry(33421_u16)
            .map(|entry| entry.value.force_u16(1)),
        color_matrix: values_f32(raw.get_entry(50721_u16)),
        exif: general.exif,
    };
    // From the tags alone, as rawler's DNG decoder decodes every tile on a
    // header read. It reads PhotometricInterpretation 32803 as a colour
    // filter array, 34892 as linear raw, and a four-entry CFAPattern as 2 x 2.
    let photometric = raw.get_entry(262_u16).map(|entry| entry.value.force_u16(0));
    let samples_per_pixel = raw.get_entry(277_u16).map(|entry| entry.value.force_u16(0));
    let rgb_bayer = metadata.cfa.as_deref().is_some_and(|cfa| {
        cfa.len() == 4 && cfa.iter().all(|&colour| colour <= 2) && (0..3).all(|c| cfa.contains(&c))
    });
    let binned_bytes_per_pixel = match (photometric, samples_per_pixel) {
        (Some(32803), Some(1)) if rgb_bayer => Some(BAYER_BINNED_PEAK_BYTES_PER_PIXEL),
        (Some(34892), Some(3)) => Some(LINEAR_BINNED_PEAK_BYTES_PER_PIXEL),
        _ => None,
    };
    let desc = raw_desc(&metadata);
    Ok(RawFrame {
        metadata,
        desc,
        mosaic: photometric == Some(32803),
        binned_bytes_per_pixel,
    })
}

fn open_dummy(path: &Path) -> Result<RawFrame, RawError> {
    panic_boundary(path, || open_dummy_inner(path))
}

fn open_dummy_inner(path: &Path) -> Result<RawFrame, RawError> {
    let source = RawSource::new(path).map_err(|source| RawError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let decoder = seam(path, || rawler::get_decoder(&source))?;
    let params = RawDecodeParams::default();
    let general = seam(path, || decoder.raw_metadata(&source, &params))?;
    let image = seam(path, || decoder.raw_image(&source, &params, true))?;
    if !matches!(image.data, RawImageData::Integer(ref data) if data.is_empty())
        && !matches!(image.data, RawImageData::Float(ref data) if data.is_empty())
    {
        return Err(RawError::Unsupported {
            path: path.to_path_buf(),
            make: general.make,
            model: general.model,
            detail: "dummy decoder retained pixel samples".to_string(),
        });
    }
    let mosaic = matches!(
        image.photometric,
        rawler::rawimage::RawPhotometricInterpretation::Cfa(_)
    );
    let (cfa, cfa_width, cfa_height) = match &image.photometric {
        rawler::rawimage::RawPhotometricInterpretation::Cfa(config) => (
            Some(config.cfa.flat_pattern()),
            Some(config.cfa.width as u16),
            Some(config.cfa.height as u16),
        ),
        _ => (None, None, None),
    };
    let (crop_x, crop_y, output_width, output_height) = image
        .crop_area
        .or(image.active_area)
        .map(|crop| {
            (
                crop.p.x as u32,
                crop.p.y as u32,
                crop.d.w as u32,
                crop.d.h as u32,
            )
        })
        .unwrap_or((0, 0, image.width as u32, image.height as u32));
    let capture_time_original = general.exif.date_time_original.clone();
    let capture_time = capture_time_original
        .as_deref()
        .and_then(parse_exif_datetime)
        .and_then(|time| u64::try_from(time.epoch_seconds).ok())
        .and_then(|seconds| {
            std::time::UNIX_EPOCH.checked_add(std::time::Duration::from_secs(seconds))
        });
    let metadata = RawMetadata {
        path: path.to_path_buf(),
        make: general.make,
        model: general.model,
        serial_number: general.exif.serial_number.clone(),
        capture_time_original,
        capture_time,
        raw_width: image.width as u32,
        raw_height: image.height as u32,
        output_width,
        output_height,
        crop_x,
        crop_y,
        storage_bits: None,
        decoder_bits: Some(image.bps),
        black_levels: Some(image.blacklevel.as_vec()),
        white_levels: Some(image.whitelevel.0.clone()),
        cfa,
        cfa_width,
        cfa_height,
        color_matrix: image
            .color_matrix_find_first([rawler::imgop::xyz::Illuminant::D65])
            .map(|(_, matrix)| matrix),
        exif: general.exif,
    };
    let binned_bytes_per_pixel = match binnable(path, &image) {
        Ok(Binning::Bayer(_)) => Some(BAYER_BINNED_PEAK_BYTES_PER_PIXEL),
        Ok(Binning::Linear) => Some(LINEAR_BINNED_PEAK_BYTES_PER_PIXEL),
        Err(_) => None,
    };
    let desc = raw_desc(&metadata);
    Ok(RawFrame {
        metadata,
        desc,
        mosaic,
        binned_bytes_per_pixel,
    })
}

fn raw_desc(metadata: &RawMetadata) -> FrameDesc {
    let format = metadata
        .path
        .extension()
        .and_then(|extension| extension.to_str())
        .map(|extension| extension.to_ascii_lowercase())
        .unwrap_or_else(|| "raw".to_string());
    FrameDesc {
        path: metadata.path.clone(),
        file_size: std::fs::metadata(&metadata.path)
            .map(|metadata| metadata.len())
            .unwrap_or(0),
        image_description: None,
        orientation: 1,
        width: metadata.output_width,
        height: metadata.output_height,
        samples_per_pixel: 3,
        strip_offsets: Vec::new(),
        strip_byte_counts: Vec::new(),
        raw_identity: Some(RawIdentity {
            make: metadata.make.clone(),
            model: metadata.model.clone(),
            serial_number: metadata.serial_number.clone(),
            capture_time_original: metadata.capture_time_original.clone(),
            raw_width: metadata.raw_width,
            raw_height: metadata.raw_height,
            black_levels: metadata.black_levels.clone(),
            white_levels: metadata.white_levels.clone(),
            cfa: metadata.cfa.clone(),
            cfa_width: metadata.cfa_width,
            cfa_height: metadata.cfa_height,
        }),
        layout_label: format!(
            "raw/{format}/output={}x{}",
            metadata.output_width, metadata.output_height
        ),
        layout_signature: vec![
            format!("raw/{format}"),
            format!(
                "output={}x{}",
                metadata.output_width, metadata.output_height
            ),
            format!("camera={}/{}", metadata.make, metadata.model),
            format!(
                "cfa={:?}/{}x{}",
                metadata.cfa,
                metadata.cfa_width.unwrap_or(0),
                metadata.cfa_height.unwrap_or(0)
            ),
        ],
    }
}

fn values_f32(entry: Option<&rawler::formats::tiff::Entry>) -> Option<Vec<f32>> {
    entry.map(|entry| {
        (0..entry.count())
            .map(|index| entry.value.force_f32(index as usize))
            .collect()
    })
}

fn values_u32(entry: Option<&rawler::formats::tiff::Entry>) -> Option<Vec<u32>> {
    entry.map(|entry| {
        (0..entry.count())
            .map(|index| entry.value.force_u32(index as usize))
            .collect()
    })
}

fn shift_cfa(pattern: &[u8], width: u16, height: u16, x: u32, y: u32) -> Vec<u8> {
    let width = usize::from(width);
    let height = usize::from(height);
    if width == 0 || height == 0 || pattern.len() != width * height {
        return pattern.to_vec();
    }
    (0..height)
        .flat_map(|row| {
            (0..width).map(move |column| {
                pattern[((row + y as usize) % height) * width + (column + x as usize) % width]
            })
        })
        .collect()
}

fn panic_boundary<T>(
    path: &Path,
    operation: impl FnOnce() -> Result<T, RawError>,
) -> Result<T, RawError> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(operation)).unwrap_or_else(|_| {
        Err(RawError::Panic {
            path: path.to_path_buf(),
        })
    })
}

fn missing_mandatory_tag(path: &Path, tag: &str) -> RawError {
    RawError::Decode {
        path: path.to_path_buf(),
        detail: format!("missing {tag}"),
    }
}

fn seam<T>(path: &Path, operation: impl FnOnce() -> rawler::Result<T>) -> Result<T, RawError> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(operation)) {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(rawler::RawlerError::Unsupported {
            what, model, make, ..
        })) if make.is_empty() && model.is_empty() => Err(RawError::Decode {
            path: path.to_path_buf(),
            detail: what,
        }),
        Ok(Err(rawler::RawlerError::Unsupported {
            what, model, make, ..
        })) => Err(RawError::Unsupported {
            path: path.to_path_buf(),
            make,
            model,
            detail: what,
        }),
        Ok(Err(error)) => Err(RawError::Decode {
            path: path.to_path_buf(),
            detail: error.to_string(),
        }),
        Err(_) => Err(RawError::Panic {
            path: path.to_path_buf(),
        }),
    }
}

#[cfg(test)]
#[path = "../../../tests/common/raw_dng.rs"]
mod raw_dng_fixture;

#[cfg(test)]
mod tests {
    use super::{
        FrameBytes, IDENTITY_MATRIX, LOOK_BAND_ROWS, LookTransform, RawError, RawPrecision,
        RawStack, SCRATCH_BLOCK, StoredFrame, WHITE, decode_pixels, largest_reservation,
        look_cached, look_in_bands, look_stored, panic_boundary, scratch_bytes, widen_cached,
        write_blocks, write_samples,
    };
    use crate::equalize::UNIT_GAIN;
    use crate::tile::{HostBudget, HostBudgetGate, HostSources, NoControl, Rect, Sample};
    use std::path::Path;

    #[test]
    fn write_blocks_reads_back_row_major_at_one_and_three_bytes_per_pixel() {
        let dir = tempfile::tempdir().expect("temp dir");
        let (width, height) = (150usize, 97usize);
        for pixel_bytes in [1, 3] {
            let rows: Vec<u8> = (0..width * height * pixel_bytes)
                .map(|i| (i * 7 % 251) as u8)
                .collect();
            let mut memory = Vec::new();
            write_blocks(&mut memory, &rows, width, pixel_bytes).expect("vector writes");
            assert_eq!(memory.len(), rows.len());
            let path = dir.path().join(format!("frame-{pixel_bytes}.u8"));
            std::fs::write(&path, &memory).expect("scratch writes");
            let frame = |bytes| StoredFrame {
                bytes,
                precision: RawPrecision::F16,
                pixel_bytes,
                width,
                height,
                means: [0.0; 3],
                monochrome: false,
            };
            for stored in [
                frame(FrameBytes::File { path, file: None }),
                frame(FrameBytes::Memory(memory.into_boxed_slice())),
            ] {
                for (x, y, w, h) in [(0, 0, 150, 97), (63, 1, 70, 65), (128, 64, 22, 33)] {
                    let rect = Rect {
                        x,
                        y,
                        width: w,
                        height: h,
                    };
                    let line = w as usize * pixel_bytes;
                    let mut got = vec![0u8; line * h as usize];
                    stored
                        .read_runs(rect, |row, column, bytes| {
                            let start = row * line + column * pixel_bytes;
                            got[start..start + bytes.len()].copy_from_slice(bytes);
                        })
                        .expect("runs read");
                    let want: Vec<u8> = (y as usize..(y + h) as usize)
                        .flat_map(|row| {
                            let start = (row * width + x as usize) * pixel_bytes;
                            rows[start..start + line].iter().copied()
                        })
                        .collect();
                    assert_eq!(got, want, "{pixel_bytes} bytes per pixel, rect {rect:?}");
                }
            }
        }
    }

    /// A tile body that looks a tall rect inside its permit, with a second
    /// worker free to take a band and a sibling job queued for the gate: a
    /// worker that fans the bands out over its pool and waits for the other
    /// worker's band runs that sibling meanwhile, and the sibling waits for
    /// the permit the same worker holds.
    #[test]
    fn a_look_inside_a_permit_does_not_wait_on_its_pool() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, mpsc};
        use std::time::{Duration, Instant};

        fn wait_for(flag: &AtomicBool, cap: Duration) {
            let begun = Instant::now();
            while !flag.load(Ordering::SeqCst) && begun.elapsed() < cap {
                std::thread::sleep(Duration::from_millis(1));
            }
        }

        let gate = Arc::new(HostBudgetGate::new(
            HostBudget::explicit(1),
            1,
            0,
            1,
            HostSources::default(),
        ));
        assert_eq!(gate.initial_limit(), 1);
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(2)
            .build()
            .unwrap();
        let (parked_tx, parked) = mpsc::channel();
        let (looked_tx, looked) = mpsc::channel();
        let (sibling_tx, sibling_done) = mpsc::channel();
        let free = Arc::new(AtomicBool::new(false));
        let second_band = Arc::new(AtomicBool::new(false));
        let sibling_started = Arc::new(AtomicBool::new(false));
        let cap = Duration::from_secs(3);

        // One worker is parked until the look starts, so the other takes the
        // look and the sibling stays queued.
        pool.spawn({
            let free = free.clone();
            move || {
                parked_tx.send(()).unwrap();
                wait_for(&free, cap);
            }
        });
        parked.recv().unwrap();
        pool.spawn({
            let (gate, free) = (gate.clone(), free.clone());
            let (second_band, sibling_started) = (second_band.clone(), sibling_started.clone());
            move || {
                let _permit = gate.acquire(&NoControl);
                let rect = Rect {
                    x: 0,
                    y: 0,
                    width: 1,
                    height: 2 * LOOK_BAND_ROWS as u32,
                };
                let mut out = vec![0u16; rect.height as usize * 3];
                look_in_bands(rect, &mut out, |band, _| {
                    if band.y == rect.y {
                        free.store(true, Ordering::SeqCst);
                        // Time for the freed worker to take the second band.
                        wait_for(&second_band, Duration::from_millis(300));
                    } else {
                        second_band.store(true, Ordering::SeqCst);
                        wait_for(&sibling_started, cap);
                    }
                    Ok(())
                })
                .unwrap();
                looked_tx.send(()).unwrap();
            }
        });
        pool.spawn({
            let gate = gate.clone();
            move || {
                sibling_started.store(true, Ordering::SeqCst);
                let _permit = gate.acquire(&NoControl);
                sibling_tx.send(()).unwrap();
            }
        });

        let hang = Duration::from_secs(5);
        let looked = looked.recv_timeout(hang).is_ok();
        free.store(true, Ordering::SeqCst);
        assert!(looked, "the look waited on its pool inside its permit");
        assert!(
            sibling_done.recv_timeout(hang).is_ok(),
            "the sibling job never got the permit"
        );
        assert_eq!(gate.peak_in_flight(), 1, "the gate admitted one at a time");
    }

    /// A frame whose sample at (x, y) is `[x, y, x + y]`, exact in half precision.
    fn coordinate_samples(width: usize, height: usize) -> Vec<[f32; 3]> {
        (0..height)
            .flat_map(|y| (0..width).map(move |x| [x as f32, y as f32, (x + y) as f32]))
            .collect()
    }

    /// The same frame twice: in a scratch file under `dir`, and in memory.
    fn stored_frames(
        dir: &Path,
        width: usize,
        height: usize,
        samples: &[[f32; 3]],
        precision: RawPrecision,
    ) -> (StoredFrame, StoredFrame) {
        let path = dir.join(format!("frame.{precision}"));
        let mut file = std::fs::File::create(&path).expect("scratch file");
        write_samples(&mut file, samples, width, precision).expect("scratch writes");
        let mut memory = Vec::new();
        write_samples(&mut memory, samples, width, precision).expect("vector writes");
        let frame = |bytes| StoredFrame {
            bytes,
            precision,
            pixel_bytes: precision.pixel_bytes(),
            width,
            height,
            means: [0.0; 3],
            monochrome: false,
        };
        (
            frame(FrameBytes::File { path, file: None }),
            frame(FrameBytes::Memory(memory.into_boxed_slice())),
        )
    }

    fn read_rect(frame: &StoredFrame, rect: Rect) -> Vec<[f32; 3]> {
        let columns = rect.width as usize;
        let mut pixels = vec![[f32::NAN; 3]; columns * rect.height as usize];
        let (mut halves, mut decoded) = (Vec::new(), Vec::new());
        frame
            .read_runs(rect, |row, column, bytes| {
                decode_pixels(bytes, frame.precision, &mut halves, &mut decoded);
                for (slot, pixel) in pixels[row * columns + column..]
                    .iter_mut()
                    .zip(decoded.chunks_exact(3))
                {
                    *slot = [pixel[0], pixel[1], pixel[2]];
                }
            })
            .expect("the frame reads");
        pixels
    }

    /// Scalar oracle: one `to_f32` per channel.
    fn reference_decode(bytes: &[u8]) -> impl Iterator<Item = [f32; 3]> + '_ {
        bytes.chunks_exact(6).map(|pixel| {
            std::array::from_fn(|channel| {
                let bytes = pixel[channel * 2..(channel + 1) * 2]
                    .try_into()
                    .expect("a channel is two bytes");
                half::f16::from_ne_bytes(bytes).to_f32()
            })
        })
    }

    /// Per-pixel scalar oracle for `look_row`.
    fn reference_look_row<S: Sample>(
        pixels: impl Iterator<Item = [f32; 3]>,
        look: &LookTransform,
        scale: f32,
        target: &mut [S],
    ) {
        for (pixel, target) in pixels.zip(target.chunks_exact_mut(3)) {
            let looked = look.forward_f32(pixel.map(|value| value * scale));
            for (sample, value) in target.iter_mut().zip(looked) {
                *sample = S::narrow(value * WHITE);
            }
        }
    }

    fn reference_stored<S: Sample>(
        frame: &StoredFrame,
        rect: Rect,
        look: &LookTransform,
        scale: f32,
        out: &mut [S],
    ) {
        let row_len = rect.width as usize * 3;
        frame
            .read_runs(rect, |row, column, bytes| {
                let target = &mut out[row * row_len + column * 3..]
                    [..bytes.len() / frame.precision.pixel_bytes() * 3];
                reference_look_row(reference_decode(bytes), look, scale, target);
            })
            .expect("the frame reads");
    }

    #[test]
    fn f16_widening_matches_half_for_every_pattern() {
        // Two extra values make the count a multiple of three; the slice
        // starts at an odd address.
        let patterns: Vec<u16> = (0..=u16::MAX).chain([0x7e01, 0xfc01]).collect();
        let mut backing = vec![0u8; patterns.len() * 2 + 1];
        for (slot, bits) in backing[1..].chunks_exact_mut(2).zip(&patterns) {
            slot.copy_from_slice(&half::f16::from_bits(*bits).to_ne_bytes());
        }
        let (mut halves, mut widened) = (Vec::new(), Vec::new());
        decode_pixels(&backing[1..], RawPrecision::F16, &mut halves, &mut widened);
        assert_eq!(widened.len(), patterns.len());
        for (bits, got) in patterns.iter().zip(&widened) {
            let want = half::f16::from_bits(*bits).to_f32();
            assert_eq!(got.to_bits(), want.to_bits(), "pattern {bits:#06x}");
        }
    }

    /// Frame samples that carry every f16 pattern in every channel (the
    /// strides are odd, so each channel is a permutation of the patterns).
    fn pattern_samples(width: usize, height: usize) -> Vec<[f32; 3]> {
        (0..width * height)
            .map(|pixel| {
                [20_001usize, 30_011, 40_013]
                    .map(|stride| half::f16::from_bits((pixel * stride % 65_536) as u16).to_f32())
            })
            .collect()
    }

    fn assert_same_bits<S: Sample>(got: &[S], want: &[S], message: &str) {
        assert_eq!(got.len(), want.len(), "{message}");
        if let Some(at) = got
            .iter()
            .zip(want)
            .position(|(g, w)| g.widen().to_bits() != w.widen().to_bits())
        {
            panic!(
                "{message}: sample {at} is {} want {}",
                got[at].widen(),
                want[at].widen()
            );
        }
    }

    fn check_look_stored<S: Sample>(
        frame: &StoredFrame,
        rect: Rect,
        look: &LookTransform,
        scale: f32,
        message: &str,
    ) {
        let len = rect.width as usize * rect.height as usize * 3;
        let mut got = vec![S::default(); len];
        look_stored(frame, rect, look, scale, &mut got).expect("the frame reads");
        let mut want = vec![S::default(); len];
        reference_stored(frame, rect, look, scale, &mut want);
        assert_same_bits(&got, &want, message);
    }

    fn check_look_cached<S: Sample>(
        samples: &[[f32; 3]],
        stride: usize,
        rect: Rect,
        look: &LookTransform,
        scale: f32,
        message: &str,
    ) {
        let len = rect.width as usize * rect.height as usize * 3;
        let mut got = vec![S::default(); len];
        look_cached(
            samples,
            stride,
            rect,
            Some(RawPrecision::F16),
            look,
            scale,
            &mut got,
        );
        let mut want = vec![S::default(); len];
        let row_len = rect.width as usize * 3;
        for (row, y) in (rect.y..rect.y + rect.height).enumerate() {
            let start = y as usize * stride + rect.x as usize;
            reference_look_row(
                samples[start..start + rect.width as usize].iter().copied(),
                look,
                scale,
                &mut want[row * row_len..(row + 1) * row_len],
            );
        }
        assert_same_bits(&got, &want, message);
    }

    #[test]
    fn raw_look_row_matches_reference() {
        let dir = tempfile::tempdir().expect("temp dir");
        let camera = LookTransform::new(
            [2.1, 1.0, 1.5, f32::NAN],
            [[0.9, -0.2, 0.1], [-0.3, 1.1, 0.2], [0.05, 0.1, 0.8]],
        );
        let grey = LookTransform::new([f32::NAN; 4], IDENTITY_MATRIX);
        let looks = [("camera", &camera), ("grey", &grey)];
        let gains = [0, UNIT_GAIN / 3, UNIT_GAIN, UNIT_GAIN * 3 / 2, u32::MAX];
        for (width, height) in [(300usize, 260usize), (70, 45)] {
            let samples = pattern_samples(width, height);
            let stores = stored_frames(dir.path(), width, height, &samples, RawPrecision::F16);
            let (w, h) = (width as u32, height as u32);
            let rects = [
                (0, 0, 64, 40),
                (0, 0, w, h),
                (17, 3, 40, 30),
                (60, 10, 10, 30),
                (3, 60, 20, 10),
                (w - 1, h - 1, 1, 1),
                (w - 33, h - 20, 33, 20),
            ]
            .into_iter()
            .filter(|&(x, y, width, height)| x + width <= w && y + height <= h)
            .collect::<Vec<_>>();
            for (store, frame) in [("file", &stores.0), ("memory", &stores.1)] {
                for (name, look) in looks {
                    for gain in gains {
                        let scale = gain as f32 / UNIT_GAIN as f32;
                        for &(x, y, width, height) in &rects {
                            let rect = Rect {
                                x,
                                y,
                                width,
                                height,
                            };
                            let message = format!(
                                "{w}x{h} {store} {name} gain {gain} rect ({x},{y}) {width}x{height}"
                            );
                            check_look_stored::<u16>(frame, rect, look, scale, &message);
                            check_look_stored::<f32>(frame, rect, look, scale, &message);
                            if store == "memory" {
                                let message = format!("cached {message}");
                                check_look_cached::<u16>(
                                    &samples, w as usize, rect, look, scale, &message,
                                );
                                check_look_cached::<f32>(
                                    &samples, w as usize, rect, look, scale, &message,
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    #[ignore = "measurement: prints the look time over a 5120 x 2880 rect on the cached and stored half-precision paths"]
    fn raw_look_view_rect_time() {
        let (width, height) = (5120usize, 2880usize);
        // Camera-linear values spread over [0, 0.5), so the look lands mostly
        // inside [0, 1] and only a few samples reach the super-white branch.
        let samples: Vec<[f32; 3]> = (0..width * height)
            .map(|pixel| {
                [20_001usize, 30_011, 40_013].map(|stride| (pixel * stride % 2048) as f32 / 4096.0)
            })
            .collect();
        let mut memory = Vec::new();
        write_samples(&mut memory, &samples, width, RawPrecision::F16).expect("vector writes");
        let stored = StoredFrame {
            bytes: FrameBytes::Memory(memory.into_boxed_slice()),
            precision: RawPrecision::F16,
            pixel_bytes: RawPrecision::F16.pixel_bytes(),
            width,
            height,
            means: [0.0; 3],
            monochrome: false,
        };
        let look = LookTransform::new(
            [2.1, 1.0, 1.5, f32::NAN],
            [[0.9, -0.2, 0.1], [-0.3, 1.1, 0.2], [0.05, 0.1, 0.8]],
        );
        let rect = Rect {
            x: 0,
            y: 0,
            width: width as u32,
            height: height as u32,
        };
        // Filled, so the timed read does not pay for first-touch page faults.
        let mut out = vec![1u16; width * height * 3];
        let limit_ms: f64 = std::env::var("FOCUSFORGE_LOOK_LIMIT_MS")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(50.0);

        let start = std::time::Instant::now();
        look_cached(
            &samples,
            width,
            rect,
            Some(RawPrecision::F16),
            &look,
            1.0,
            &mut out,
        );
        let cached_ms = start.elapsed().as_secs_f64() * 1e3;
        out.fill(1);
        let start = std::time::Instant::now();
        look_stored(&stored, rect, &look, 1.0, &mut out).expect("the frame reads");
        let stored_ms = start.elapsed().as_secs_f64() * 1e3;

        println!(
            "look over {width}x{height}: cached f16 {cached_ms:.1} ms, stored f16 {stored_ms:.1} ms, limit {limit_ms} ms"
        );
        assert!(cached_ms <= limit_ms, "cached path {cached_ms:.1} ms");
        assert!(stored_ms <= limit_ms, "stored path {stored_ms:.1} ms");
    }

    #[test]
    fn scratch_file_is_block_major() {
        let dir = tempfile::tempdir().expect("temp dir");
        for (width, height) in [(128, 64), (130, 64), (150, 70), (129, 131), (40, 30)] {
            let (on_disk, in_memory) = stored_frames(
                dir.path(),
                width,
                height,
                &coordinate_samples(width, height),
                RawPrecision::F16,
            );
            let (FrameBytes::File { path, .. }, FrameBytes::Memory(memory)) =
                (&on_disk.bytes, &in_memory.bytes)
            else {
                panic!("the twins are file-backed and in memory");
            };
            let file = std::fs::read(path).expect("scratch reads back");
            assert_eq!(file.len(), width * height * 6, "{width}x{height}");
            // Blocks in row-major block order, rows then columns inside a block.
            let mut order: Vec<(usize, usize)> = (0..height)
                .flat_map(|y| (0..width).map(move |x| (x, y)))
                .collect();
            order.sort_by_key(|&(x, y)| (y / SCRATCH_BLOCK, x / SCRATCH_BLOCK, y, x));
            let expected: Vec<u8> = order
                .iter()
                .flat_map(|&(x, y)| {
                    [x as f32, y as f32, (x + y) as f32]
                        .into_iter()
                        .flat_map(|value| half::f16::from_f32(value).to_ne_bytes())
                })
                .collect();
            assert!(file == expected, "{width}x{height} layout differs");
            assert!(file[..] == memory[..], "{width}x{height} twins differ");
        }
    }

    /// Every class of `f32` a store write rounds, each value once, then
    /// pseudo-random bit patterns: NaNs with payloads, infinities, subnormals
    /// of both widths, values past the half range and the exact halfway
    /// points between neighbouring halves.
    fn rounding_samples(pixels: usize) -> Vec<[f32; 3]> {
        let halfway = |bits: u16| {
            let low = half::f16::from_bits(bits).to_f64();
            let high = half::f16::from_bits(bits + 1).to_f64();
            ((low + high) / 2.0) as f32
        };
        let mut special = vec![
            f32::NAN,
            -f32::NAN,
            f32::from_bits(0x7f80_0001),
            f32::from_bits(0x7fa0_1234),
            f32::from_bits(0x7fc0_4321),
            f32::from_bits(0xffbf_ffff),
            f32::INFINITY,
            f32::NEG_INFINITY,
            f32::from_bits(1),
            -f32::from_bits(1),
            f32::MIN_POSITIVE / 2.0,
            f32::MIN_POSITIVE,
            5.960_464_5e-8,
            2.980_232_2e-8,
            3.0e-5,
            6.097_555e-5,
            65_504.0,
            65_519.99,
            65_520.0,
            1.0e6,
            -1.0e6,
            f32::MAX,
            f32::MIN,
            0.0,
            -0.0,
        ];
        for bits in [
            0x0000, 0x0001, 0x03ff, 0x0400, 0x3bff, 0x3c00, 0x3c01, 0x7bfe,
        ] {
            special.push(halfway(bits));
            special.push(-halfway(bits));
        }
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        let values: Vec<f32> = (0..pixels * 3)
            .map(|i| {
                state = state
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                special
                    .get(i)
                    .copied()
                    .unwrap_or(f32::from_bits((state >> 32) as u32))
            })
            .collect();
        values
            .chunks_exact(3)
            .map(|pixel| [pixel[0], pixel[1], pixel[2]])
            .collect()
    }

    #[test]
    fn raw_store_write_matches_per_sample_rounding() {
        let dir = tempfile::tempdir().expect("temp dir");
        for (width, height) in [(40, 30), (129, 131), (150, 70)] {
            let samples = rounding_samples(width * height);
            let mut order: Vec<usize> = (0..width * height).collect();
            order.sort_by_key(|&i| {
                let (x, y) = (i % width, i / width);
                (y / SCRATCH_BLOCK, x / SCRATCH_BLOCK, y, x)
            });
            for precision in [RawPrecision::F16, RawPrecision::F32] {
                let expected: Vec<u8> = order
                    .iter()
                    .flat_map(|&i| samples[i])
                    .flat_map(|value| match precision {
                        RawPrecision::F16 => half::f16::from_f32(value).to_ne_bytes().to_vec(),
                        RawPrecision::F32 => value.to_ne_bytes().to_vec(),
                    })
                    .collect();
                let (on_disk, in_memory) =
                    stored_frames(dir.path(), width, height, &samples, precision);
                let (FrameBytes::File { path, .. }, FrameBytes::Memory(memory)) =
                    (&on_disk.bytes, &in_memory.bytes)
                else {
                    panic!("the twins are file-backed and in memory");
                };
                let file = std::fs::read(path).expect("scratch reads back");
                let what = format!("{width}x{height} {precision}");
                assert!(
                    file == expected,
                    "{what}: the file differs from per-sample rounding"
                );
                assert!(
                    memory[..] == expected[..],
                    "{what}: memory differs from per-sample rounding"
                );
            }
        }
    }

    /// Held scratch handles and concurrent develops share the descriptors
    /// above the reserve; at the usual default limits neither is narrowed.
    #[test]
    fn raw_descriptor_bounds_follow_the_soft_limit() {
        use super::{
            DESCRIPTOR_RESERVE, HELD_SCRATCH_FILES, descriptor_bounds, develop_threads,
            open_file_limit,
        };

        for soft in [16u64, 48, 49, 129, 256, 1024] {
            let (develop, held) = descriptor_bounds(Some(soft));
            let room = usize::try_from(soft.saturating_sub(DESCRIPTOR_RESERVE)).unwrap();
            assert!(develop >= 1, "soft {soft}: a develop always runs");
            assert!(
                held + develop <= room.max(1),
                "soft {soft}: held {held} + develop {develop} exceed room {room}"
            );
            if soft >= 256 {
                assert_eq!(held, HELD_SCRATCH_FILES, "soft {soft}");
                assert!(develop >= 128, "soft {soft}: develop ceiling {develop}");
            }
        }
        assert_eq!(descriptor_bounds(None), (usize::MAX, HELD_SCRATCH_FILES));

        // Under this process's own limit, when it is a usual default or
        // above, the develop count is the budget's and the cores'.
        if open_file_limit().is_none_or(|soft| soft >= 256) {
            for workers in [4, 128] {
                for (budget, required, frames) in [(1 << 30, 1 << 20, 1000), (10, 1, 100)] {
                    assert_eq!(
                        develop_threads(workers, budget, required, frames),
                        workers
                            .min(usize::try_from(budget / required).unwrap())
                            .min(frames)
                            .max(1),
                        "{workers} workers, budget {budget}"
                    );
                }
            }
        }
    }

    /// A scratch frame reads through the handle it holds: with its path
    /// unlinked, every read and the read-ahead still see its bytes. Once the
    /// process holds as many handles as the cap allows, a frame stays
    /// path-only.
    #[cfg(unix)]
    #[test]
    fn raw_scratch_frame_reads_without_reopening() {
        use super::{
            HELD_SCRATCH_FILES, HeldFile, LinearFrame, ReadAhead, advice_files, read_ahead,
        };
        use std::sync::atomic::AtomicU64;

        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures/panasonic-lx7-rw2/frame.rw2");
        let mut stack =
            RawStack::open_files(std::slice::from_ref(&fixture)).expect("fixture opens");
        let (width, height) = (150, 70);
        stack.frames[0].desc.width = width;
        stack.frames[0].desc.height = height;
        let developed = LinearFrame {
            width,
            height,
            samples: coordinate_samples(width as usize, height as usize),
            means: [0.0; 3],
            monochrome: false,
        };
        let dir = tempfile::tempdir().expect("temp dir");
        let in_memory = stack
            .store_frame(0, &developed, None)
            .expect("the frame stores in memory");
        let lattice = |frame: &StoredFrame, rect| {
            let mut runs = Vec::new();
            frame
                .read_lattice(rect, 3, |row, column, bytes| {
                    runs.push((row, column, bytes.to_vec()));
                })
                .map(|()| runs)
        };
        let rects = [
            Rect {
                x: 0,
                y: 0,
                width: 64,
                height: 64,
            },
            Rect {
                x: 17,
                y: 5,
                width: 120,
                height: 60,
            },
            Rect {
                x: 80,
                y: 60,
                width: 70,
                height: 10,
            },
        ];

        let held = stack
            .store_frame(0, &developed, Some(dir.path()))
            .expect("the frame stores to scratch");
        let FrameBytes::File { path, .. } = &held.bytes else {
            panic!("a scratch frame is file-backed");
        };
        std::fs::remove_file(path).expect("the scratch file unlinks");
        for rect in rects {
            assert_eq!(
                read_rect(&held, rect),
                read_rect(&in_memory, rect),
                "runs of {rect:?}"
            );
            assert_eq!(
                lattice(&held, rect).expect("the lattice reads"),
                lattice(&in_memory, rect).expect("the lattice reads"),
                "lattice of {rect:?}"
            );
            let files = advice_files(std::iter::once(&held), rect);
            let advised: usize = files
                .iter()
                .flat_map(|(_, _, ranges)| ranges)
                .map(|range| range.len())
                .sum();
            assert_eq!(
                read_ahead(&ReadAhead { files, ticket: 1 }, &AtomicU64::new(1)),
                advised as u64,
                "read-ahead of {rect:?}"
            );
        }

        // A handle a parallel test releases between the fill and the store
        // goes to that frame, which is kept while the fill repeats.
        let (mut holds, mut kept) = (Vec::new(), Vec::new());
        let past_cap = (0..HELD_SCRATCH_FILES)
            .find_map(|_| {
                while let Some(hold) = HeldFile::hold(tempfile::tempfile().expect("temp file")) {
                    holds.push(hold);
                }
                let frame = stack
                    .store_frame(0, &developed, Some(dir.path()))
                    .expect("the frame stores to scratch");
                if matches!(frame.bytes, FrameBytes::File { file: None, .. }) {
                    Some(frame)
                } else {
                    kept.push(frame);
                    None
                }
            })
            .expect("a frame past the held-handle count holds no handle");
        let FrameBytes::File { path, .. } = &past_cap.bytes else {
            panic!("a scratch frame is file-backed");
        };
        assert_eq!(
            read_rect(&past_cap, rects[1]),
            read_rect(&in_memory, rects[1]),
            "a path-only frame reads"
        );
        std::fs::remove_file(path).expect("the scratch file unlinks");
        assert!(
            matches!(
                past_cap.read_runs(rects[1], |_, _, _| {}),
                Err(RawError::Scratch { .. })
            ),
            "a path-only frame opens its path per read"
        );
    }

    #[test]
    fn advised_ranges_cover_every_read_of_the_rect() {
        use super::read_spans;

        let dir = tempfile::tempdir().expect("temp dir");
        let rects = |width: usize, height: usize| {
            let (w, h) = (width as u32, height as u32);
            vec![
                Rect {
                    x: 0,
                    y: 0,
                    width: w,
                    height: h,
                },
                Rect {
                    x: w - 1,
                    y: h - 1,
                    width: 1,
                    height: 1,
                },
                Rect {
                    x: 3,
                    y: 0,
                    width: w - 3,
                    height: 1,
                },
                Rect {
                    x: 60,
                    y: 63,
                    width: 10.min(w - 60),
                    height: 2.min(h - 63),
                },
                Rect {
                    x: 1,
                    y: 65.min(h - 2),
                    width: w - 2,
                    height: 1,
                },
            ]
        };
        for precision in [RawPrecision::F16, RawPrecision::F32] {
            for (width, height) in [(130, 64), (150, 70), (129, 131)] {
                let (frame, _) = stored_frames(
                    dir.path(),
                    width,
                    height,
                    &coordinate_samples(width, height),
                    precision,
                );
                let pixel_bytes = precision.pixel_bytes();
                for rect in rects(width, height) {
                    let advised: Vec<_> = frame.block_row_ranges(rect).collect();
                    let (first, last) = (
                        rect.y as usize / SCRATCH_BLOCK,
                        (rect.y + rect.height - 1) as usize / SCRATCH_BLOCK,
                    );
                    let columns = (rect.x as usize / SCRATCH_BLOCK * SCRATCH_BLOCK)
                        ..((rect.x + rect.width) as usize)
                            .next_multiple_of(SCRATCH_BLOCK)
                            .min(width);
                    let spanned: usize = (first..=last)
                        .map(|row| {
                            SCRATCH_BLOCK.min(height - row * SCRATCH_BLOCK)
                                * columns.len()
                                * pixel_bytes
                        })
                        .sum();
                    let label = format!("{precision} {width}x{height} {rect:?}");
                    assert_eq!(
                        advised.iter().map(|range| range.len()).sum::<usize>(),
                        spanned,
                        "{label}: the advice is the spanned blocks"
                    );
                    read_spans::take();
                    frame.read_runs(rect, |_, _, _| {}).expect("runs read");
                    frame
                        .read_lattice(rect, 3, |_, _, _| {})
                        .expect("lattice reads");
                    let read = read_spans::take();
                    assert!(!read.is_empty(), "{label}: the reads were seen");
                    for span in read {
                        assert!(
                            advised
                                .iter()
                                .any(|range| range.start <= span.start && span.end <= range.end),
                            "{label}: {span:?} lies outside {advised:?}"
                        );
                    }
                }
            }
        }
    }

    /// The advice for a rect reaches one block row past it each way, clipped
    /// to the frame, and never names a block row twice.
    #[test]
    fn an_advice_pads_one_block_row_each_side_and_stays_inside_the_frame() {
        let dir = tempfile::tempdir().expect("temp dir");
        let (width, height) = (129, 131);
        let (frame, _) = stored_frames(
            dir.path(),
            width,
            height,
            &coordinate_samples(width, height),
            RawPrecision::F16,
        );
        let row_bytes = width * RawPrecision::F16.pixel_bytes();
        // Block rows: lines 0..64, 64..128 and 128..131.
        let block_rows = [
            0..64 * row_bytes,
            64 * row_bytes..128 * row_bytes,
            128 * row_bytes..131 * row_bytes,
        ];
        let rect = |y: u32| Rect {
            x: 0,
            y,
            width: width as u32,
            height: 1,
        };
        for (y, expected) in [
            (0, vec![0, 1]),
            (63, vec![0, 1]),
            (70, vec![0, 1, 2]),
            (130, vec![1, 2]),
        ] {
            let want: Vec<_> = expected
                .iter()
                .map(|&row| block_rows[row].clone())
                .collect();
            assert_eq!(frame.advice_ranges(rect(y)), want, "a rect at line {y}");
        }
    }

    /// The read-ahead brings a range in as positioned reads of at most one
    /// chunk each, in file order, whatever the platform.
    #[test]
    fn the_read_ahead_reads_in_bounded_chunks_in_order() {
        use super::{READ_AHEAD_CHUNK, ReadAhead, advice_files, read_ahead, read_chunks};
        use std::sync::atomic::AtomicU64;

        let dir = tempfile::tempdir().expect("temp dir");
        let (width, height) = (2048, 128);
        let (frame, _) = stored_frames(
            dir.path(),
            width,
            height,
            &coordinate_samples(width, height),
            RawPrecision::F32,
        );
        let rect = Rect {
            x: 0,
            y: 0,
            width: width as u32,
            height: 1,
        };
        let files = advice_files(std::iter::once(&frame), rect);
        let ranges = files[0].2.clone();
        assert!(
            ranges.iter().any(|range| range.len() > READ_AHEAD_CHUNK),
            "a range longer than one chunk"
        );
        let wanted: usize = ranges.iter().map(|range| range.len()).sum();

        read_chunks::take();
        let read = read_ahead(&ReadAhead { files, ticket: 1 }, &AtomicU64::new(1));
        let chunks = read_chunks::take();

        assert_eq!(read, wanted as u64, "every byte is read");
        assert!(
            chunks.iter().all(|chunk| chunk.len() <= READ_AHEAD_CHUNK),
            "no read is longer than one chunk: {chunks:?}"
        );
        let expected: Vec<_> = ranges
            .iter()
            .flat_map(|range| {
                range
                    .clone()
                    .step_by(READ_AHEAD_CHUNK)
                    .map(|start| start..(start + READ_AHEAD_CHUNK).min(range.end))
            })
            .collect();
        assert_eq!(chunks, expected, "the chunks tile the ranges in order");
    }

    /// A newer ticket seen after a chunk stops the worker before the next one.
    #[test]
    fn a_newer_ticket_stops_the_read_ahead_after_the_chunk_in_flight() {
        use super::{READ_AHEAD_CHUNK, ReadAhead, advice_files, read_ahead, read_chunks};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicU64, Ordering};

        let dir = tempfile::tempdir().expect("temp dir");
        let (width, height) = (2048, 128);
        let (frame, _) = stored_frames(
            dir.path(),
            width,
            height,
            &coordinate_samples(width, height),
            RawPrecision::F32,
        );
        let rect = Rect {
            x: 0,
            y: 0,
            width: width as u32,
            height: 1,
        };
        let files = advice_files(std::iter::once(&frame), rect);
        let newer = Arc::new(AtomicU64::new(1));

        read_chunks::take();
        let bump = Arc::clone(&newer);
        read_chunks::after_each(move |_| bump.store(2, Ordering::SeqCst));
        let read = read_ahead(&ReadAhead { files, ticket: 1 }, &newer);
        let chunks = read_chunks::take();

        assert_eq!(chunks.len(), 1, "the worker stops after its first chunk");
        assert_eq!(chunks[0], 0..READ_AHEAD_CHUNK);
        assert_eq!(read, READ_AHEAD_CHUNK as u64);
    }

    /// The advice names only the block columns the rect touches and one more
    /// each side, per block row, as one contiguous range of the file.
    #[test]
    fn an_advice_covers_only_the_block_columns_of_the_rect() {
        let dir = tempfile::tempdir().expect("temp dir");
        let (width, height) = (640, 128);
        let (frame, _) = stored_frames(
            dir.path(),
            width,
            height,
            &coordinate_samples(width, height),
            RawPrecision::F16,
        );
        let pixel_bytes = RawPrecision::F16.pixel_bytes();
        let block = SCRATCH_BLOCK;
        // Block columns 3 and 4 of ten, in the second block row.
        let rect = Rect {
            x: 3 * block as u32 + 5,
            y: block as u32 + 2,
            width: block as u32 + 10,
            height: 4,
        };
        let ranges = frame.advice_ranges(rect);

        // The first block row is padded in; the third does not exist.
        assert_eq!(ranges.len(), 2);
        for (row, range) in ranges.iter().enumerate() {
            assert_eq!(
                range.len(),
                4 * block * block * pixel_bytes,
                "block row {row}: block columns 2 to 5"
            );
            let first = row * block * width + 2 * block * block;
            assert_eq!(range.start, first * pixel_bytes, "block row {row} start");
        }
    }

    /// One advice carries every frame ahead of a step: all of them are read,
    /// the nearest first, under one ticket, and a newer ticket stops it.
    #[test]
    fn one_advice_reads_every_frame_ahead_of_the_step() {
        use super::{ReadAhead, ReadAheadWorker, advice_files, read_ahead};
        use std::sync::atomic::{AtomicU64, Ordering};

        let dir = tempfile::tempdir().expect("temp dir");
        let (width, height) = (150, 70);
        let frames: Vec<_> = (0..2)
            .map(|index| {
                let sub = dir.path().join(index.to_string());
                std::fs::create_dir(&sub).expect("a directory");
                stored_frames(
                    &sub,
                    width,
                    height,
                    &coordinate_samples(width, height),
                    RawPrecision::F16,
                )
                .0
            })
            .collect();
        let rect = Rect {
            x: 3,
            y: 2,
            width: 20,
            height: 4,
        };
        let files = || advice_files(frames.iter(), rect);
        let wanted: u64 = files()
            .iter()
            .flat_map(|(_, _, ranges)| ranges)
            .map(|range| range.len() as u64)
            .sum();
        assert_eq!(files().len(), 2, "both frames ahead are advised");
        assert!(wanted > 0);

        let job = |ticket| ReadAhead {
            files: files(),
            ticket,
        };
        assert_eq!(
            read_ahead(&job(1), &AtomicU64::new(1)),
            wanted,
            "every frame is read"
        );
        assert_eq!(
            read_ahead(&job(1), &AtomicU64::new(2)),
            0,
            "a newer advice stops it"
        );

        let worker = ReadAheadWorker::default();
        worker.submit(files());
        let begun = std::time::Instant::now();
        while worker.bytes_read.load(Ordering::SeqCst) < wanted {
            assert!(
                begun.elapsed() < std::time::Duration::from_secs(30),
                "the worker read {} of {wanted} bytes",
                worker.bytes_read.load(Ordering::SeqCst)
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(worker.bytes_read.load(Ordering::SeqCst), wanted);
        assert_eq!(
            worker.newer.load(Ordering::SeqCst),
            1,
            "one ticket per step"
        );
    }

    /// A stack's advice returns at once and is served by its read-ahead
    /// worker, whatever the platform.
    #[test]
    fn a_stacks_advice_is_served_by_the_read_ahead_worker() {
        use crate::io::{DevelopStore, FrameReader};
        use std::sync::atomic::{AtomicUsize, Ordering};

        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures/panasonic-lx7-rw2/frame.rw2");
        let stack = RawStack::open_files(std::slice::from_ref(&fixture)).expect("fixture opens");
        let root = tempfile::tempdir().expect("temp dir");
        FrameReader::develop_once(
            &stack,
            root.path(),
            DevelopStore::ScratchFile,
            crate::tile::HostBudget::explicit(u64::MAX),
            1,
            &|| false,
            &AtomicUsize::new(0),
        )
        .expect("the frame develops into the store");
        let (width, height) = stack.dimensions();
        let rect = Rect {
            x: 0,
            y: 0,
            width,
            height,
        };

        FrameReader::advise_read(&stack, &[0], rect);

        let begun = std::time::Instant::now();
        while stack.read_ahead.bytes_read.load(Ordering::SeqCst) == 0 {
            assert!(
                begun.elapsed() < std::time::Duration::from_secs(10),
                "the read-ahead worker advised nothing"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(
            stack.read_ahead.newer.load(Ordering::SeqCst),
            1,
            "one ticket for one advice"
        );
    }

    #[test]
    fn scratch_reads_match_in_memory() {
        let dir = tempfile::tempdir().expect("temp dir");
        let starts = [0usize, 1, 17, 63, 64, 65, 127];
        let lengths = [1usize, 2, 64, 65, 130];
        for (width, height) in [(150, 70), (129, 131), (40, 30)] {
            let (on_disk, in_memory) = stored_frames(
                dir.path(),
                width,
                height,
                &coordinate_samples(width, height),
                RawPrecision::F16,
            );
            let reference = coordinate_samples(width, height);
            let mut rects = vec![(width - 1, height - 1, 1, 1)];
            for &y0 in &starts {
                for &x0 in &starts {
                    for &rows in &lengths {
                        for &columns in &lengths {
                            if x0 + columns <= width && y0 + rows <= height {
                                rects.push((x0, y0, columns, rows));
                            }
                        }
                    }
                }
            }
            for (x0, y0, columns, rows) in rects {
                let rect = Rect {
                    x: x0 as u32,
                    y: y0 as u32,
                    width: columns as u32,
                    height: rows as u32,
                };
                let want: Vec<[f32; 3]> = (y0..y0 + rows)
                    .flat_map(|y| {
                        reference[y * width + x0..y * width + x0 + columns]
                            .iter()
                            .map(|pixel| pixel.map(|v| half::f16::from_f32(v).to_f32()))
                    })
                    .collect();
                let message = format!("{width}x{height} rect at ({x0},{y0}) {columns}x{rows}");
                assert!(read_rect(&on_disk, rect) == want, "file-backed {message}");
                assert!(read_rect(&in_memory, rect) == want, "in-memory {message}");
            }
        }
    }

    #[test]
    fn scratch_space_needed_overflow_is_an_error() {
        use RawPrecision::F16;
        let widest = u64::from(u32::MAX);
        assert_eq!(scratch_bytes(1, u32::MAX, u32::MAX, F16), None);
        assert_eq!(scratch_bytes(2, u32::MAX, u32::MAX, F16), None);
        assert_eq!(
            scratch_bytes(1, u32::MAX, 715_827_882, F16),
            Some(widest * 715_827_882 * 6)
        );
        assert_eq!(scratch_bytes(1, u32::MAX, 715_827_883, F16), None);
        let frames = (u64::MAX / 6) as usize;
        assert_eq!(scratch_bytes(frames, 1, 1, F16), Some(frames as u64 * 6));
        assert_eq!(scratch_bytes(frames + 1, 1, 1, F16), None);
    }

    /// Samples no half-precision value holds exactly, so the two widths differ.
    fn fractional_samples(width: usize, height: usize) -> Vec<[f32; 3]> {
        (0..width * height)
            .map(|pixel| {
                let base = pixel as f32 * 0.1 + 1.0 / 3.0;
                [base, base * 1.7 + 0.001, 1.0 - base * 1e-6]
            })
            .collect()
    }

    #[test]
    fn raw_store_round_trips_both_sample_widths() {
        let dir = tempfile::tempdir().expect("temp dir");
        for (width, height) in [(64usize, 64usize), (65, 130), (1, 1)] {
            let samples = fractional_samples(width, height);
            for precision in [RawPrecision::F16, RawPrecision::F32] {
                let stores = stored_frames(dir.path(), width, height, &samples, precision);
                let whole = Rect {
                    x: 0,
                    y: 0,
                    width: width as u32,
                    height: height as u32,
                };
                let corner = Rect {
                    x: width as u32 - 1,
                    y: height as u32 - 1,
                    width: 1,
                    height: 1,
                };
                for (store, frame) in [("file", &stores.0), ("memory", &stores.1)] {
                    for rect in [whole, corner] {
                        let want: Vec<[f32; 3]> = (rect.y..rect.y + rect.height)
                            .flat_map(|y| {
                                let first = y as usize * width + rect.x as usize;
                                samples[first..first + rect.width as usize].iter().copied()
                            })
                            .map(|pixel| match precision {
                                RawPrecision::F16 => pixel.map(|v| half::f16::from_f32(v).to_f32()),
                                RawPrecision::F32 => pixel,
                            })
                            .collect();
                        let got = read_rect(frame, rect);
                        assert!(
                            got.iter()
                                .flatten()
                                .map(|v| v.to_bits())
                                .eq(want.iter().flatten().map(|v| v.to_bits())),
                            "{width}x{height} {precision} {store} rect {rect:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn raw_cached_reads_round_like_the_half_store() {
        // Values around 1.0 (a half step is 2^-11 below it, 2^-10 above) and
        // in the subnormal range, with the ties between neighbours.
        let flat = [
            1.0f32,
            1.0 + f32::EPSILON,
            1.0 - f32::EPSILON / 2.0,
            1.0 + 2f32.powi(-11),
            1.0 + 3.0 * 2f32.powi(-11),
            1.0 - 2f32.powi(-12),
            1.0 - 3.0 * 2f32.powi(-12),
            0.0,
            2f32.powi(-24),
            2f32.powi(-25),
            1.5 * 2f32.powi(-24),
            2.5 * 2f32.powi(-24),
            1e-7,
            6.1e-5,
            2f32.powi(-14),
            0.3,
        ];
        let samples: Vec<[f32; 3]> = flat.chunks_exact(3).map(|c| [c[0], c[1], c[2]]).collect();
        let flat = samples.as_flattened();
        let mut stored = Vec::new();
        write_samples(&mut stored, &samples, samples.len(), RawPrecision::F16)
            .expect("vector writes");
        let (mut halves, mut widened) = (Vec::new(), Vec::new());
        decode_pixels(&stored, RawPrecision::F16, &mut halves, &mut widened);

        let mut rounded = Vec::new();
        let cached = widen_cached(Some(RawPrecision::F16), flat, &mut rounded);
        assert_eq!(
            cached.iter().map(|v| v.to_bits()).collect::<Vec<_>>(),
            widened.iter().map(|v| v.to_bits()).collect::<Vec<_>>(),
            "a cached half read equals a stored half read"
        );
        assert_ne!(cached, flat, "the samples hold values half cannot keep");
        for unrounded in [None, Some(RawPrecision::F32)] {
            assert_eq!(widen_cached(unrounded, flat, &mut rounded), flat);
        }
    }

    #[test]
    fn raw_scratch_estimate_follows_the_sample_width() {
        use RawPrecision::{F16, F32};
        assert_eq!(scratch_bytes(3, 1001, 777, F16), Some(3 * 1001 * 777 * 6));
        assert_eq!(
            scratch_bytes(3, 1001, 777, F32),
            scratch_bytes(3, 1001, 777, F16).map(|bytes| bytes * 2)
        );
        assert_eq!(scratch_bytes(1, u32::MAX, 715_827_882, F32), None);

        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures/panasonic-lx7-rw2/frame.rw2");
        let open = |precision| {
            RawStack::open_files(std::slice::from_ref(&fixture))
                .expect("the fixture opens")
                .with_precision(Some(precision))
        };
        let (half, full) = (open(F16), open(F32));
        let (half_bytes, full_bytes) = (
            crate::io::FrameReader::develop_scratch_bytes(&half).expect("sizes"),
            crate::io::FrameReader::develop_scratch_bytes(&full).expect("sizes"),
        );
        assert_eq!(full_bytes, half_bytes * 2);
        // A budget that holds the half store plus one decode reservation but
        // not the full one.
        let (_, required) = largest_reservation(&half.frames).expect("a reservation");
        let budget = crate::tile::HostBudget::explicit(half_bytes + required);
        let store = |stack: &RawStack| {
            crate::io::FrameReader::develop_store(stack, budget, 1, 0)
                .expect("sizing succeeds")
                .expect("a RAW stack develops once")
        };
        assert!(matches!(store(&half), crate::io::DevelopStore::Memory));
        assert!(matches!(store(&full), crate::io::DevelopStore::ScratchFile));
    }

    #[test]
    fn a_header_answer_reuses_the_files_first_read() {
        use super::{develop, header_cached, header_reads, read_reference_image, reference_image};
        use std::io::Write;

        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures/panasonic-lx7-rw2/frame.rw2");
        let dir = tempfile::tempdir().expect("temp dir");
        let copy = |name: &str| {
            let path = dir.path().join(name);
            std::fs::copy(&fixture, &path).expect("the fixture copies");
            path
        };
        let look = |image: &rawler::rawimage::RawImage| LookTransform::from_image(image);

        let first = copy("first.rw2");
        let fresh = look(&read_reference_image(&first).expect("a fresh read"));
        assert_eq!(header_reads::of(&first), 1);
        let answered = reference_image(&first).expect("the first answer");
        assert_eq!(
            header_reads::of(&first),
            2,
            "the first answer reads the file"
        );
        let again = reference_image(&first).expect("the second answer");
        assert_eq!(
            header_reads::of(&first),
            2,
            "the second answer reads nothing"
        );
        assert_eq!(look(&answered), fresh);
        assert_eq!(look(&again), fresh);

        let second = copy("second.rw2");
        develop(&second).expect("the fixture develops");
        let reads = header_reads::of(&second);
        let developed = reference_image(&second).expect("a header after develop");
        assert_eq!(header_reads::of(&second), reads, "develop filled the cache");
        assert_eq!(look(&developed), fresh);

        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&first)
            .expect("the copy opens");
        file.write_all(&[0]).expect("a byte appends");
        drop(file);
        let _ = reference_image(&first);
        assert_eq!(header_reads::of(&first), 3, "a changed file is read again");

        let missing = dir.path().join("missing.rw2");
        for _ in 0..2 {
            assert!(matches!(
                reference_image(&missing),
                Err(RawError::Io { .. })
            ));
        }
        assert_eq!(
            header_reads::of(&missing),
            2,
            "a failed read is not remembered"
        );
        assert!(!header_cached(&missing));
    }

    #[test]
    fn caught_decoder_panic_does_not_poison_the_next_open() {
        let path = Path::new("decoder-panic.raw");
        let error = panic_boundary(path, || -> Result<(), RawError> { panic!("decoder panic") })
            .expect_err("decoder panic is named");
        assert!(matches!(error, RawError::Panic { .. }));
        assert!(panic_boundary(path, || Ok(())).is_ok());
    }

    /// `develop`'s planes averaged over each 2 x 2 cell, on the binned grid.
    fn box_average(full: &super::LinearFrame, width: u32, height: u32) -> Vec<[f32; 3]> {
        let row = full.width as usize;
        (0..height as usize)
            .flat_map(|y| (0..width as usize).map(move |x| (x, y)))
            .map(|(x, y)| {
                let at = |dx, dy| full.samples[(2 * y + dy) * row + 2 * x + dx];
                let cell = [at(0, 0), at(1, 0), at(0, 1), at(1, 1)];
                std::array::from_fn(|c| cell.iter().map(|p| p[c]).sum::<f32>() / 4.0)
            })
            .collect()
    }

    #[test]
    fn binned_read_matches_the_box_average_of_the_full_develop() {
        use super::raw_dng_fixture::{DngSpec, write_dng};
        use super::{binned_read_plan, develop, develop_binned, read_binned};

        // RGGB 12-bit, no crop, each CFA colour flat.
        let mut flat = DngSpec::new(12, 64, 4095, [0, 1, 1, 2], Vec::new());
        (flat.width, flat.height) = (24, 16);
        flat.samples = (0..16)
            .flat_map(|y| (0..24).map(move |x| [1000, 2000, 2000, 3000][(y % 2) * 2 + x % 2]))
            .collect();
        // GRBG 14-bit, an even-origin default crop, a ramp of 3 codes per
        // column and 1 per row.
        let mut ramp = DngSpec::new(14, 128, 16383, [1, 0, 2, 1], Vec::new());
        (ramp.width, ramp.height) = (40, 30);
        ramp.crop = Some([2, 4, 34, 22]);
        ramp.samples = (0..30u16)
            .flat_map(|y| (0..40u16).map(move |x| 2000 + 3 * x + y))
            .collect();

        for (spec, tolerance, border, size) in [(flat, 1e-6, 0, (12, 8)), (ramp, 1e-3, 2, (17, 11))]
        {
            let file = write_dng(&spec, false);
            let binned = develop_binned(file.path()).expect("a Bayer DNG bins");
            assert_eq!((binned.width, binned.height), size);
            let full = develop(file.path()).expect("the DNG develops");
            let expected = box_average(&full, binned.width, binned.height);
            for y in border..size.1 as usize - border {
                for x in border..size.0 as usize - border {
                    let at = y * size.0 as usize + x;
                    for (c, (got, want)) in binned.samples[at].iter().zip(expected[at]).enumerate()
                    {
                        assert!(
                            (got - want).abs() <= tolerance,
                            "{:?} ({x}, {y}) channel {c}: {got} against {want}",
                            spec.cfa
                        );
                    }
                }
            }
            let read = read_binned(file.path()).expect("a binnable Bayer DNG reads binned");
            assert_eq!((read.width, read.height), size);
            assert_eq!(read.samples.len(), (size.0 * size.1 * 3) as usize);
            let plan = binned_read_plan(file.path()).expect("a Bayer DNG plans a binned read");
            assert_eq!((plan.width / 2, plan.height / 2), size);
            let file_size = std::fs::metadata(file.path()).expect("DNG size").len();
            let raw_pixels = u64::from(spec.width * spec.height);
            assert_eq!(plan.peak_bytes, raw_pixels * 7 + file_size);
        }

        let mut mono = DngSpec::new(12, 64, 4095, [0, 1, 1, 2], vec![1000; 64]);
        mono.monochrome = true;
        let file = write_dng(&mono, false);
        assert!(matches!(
            read_binned(file.path()),
            Err(RawError::Unsupported { .. })
        ));
    }

    /// A LinearRaw DNG as rawler writes it: 16-bit RGB in 256 x 256
    /// lossless-JPEG tiles, one black and one white level per channel and a
    /// default crop.
    fn lossless_linear_dng(
        (width, height): (usize, usize),
        black: [u16; 3],
        white: [u32; 3],
        crop: rawler::imgop::Rect,
        samples: Vec<u16>,
    ) -> tempfile::NamedTempFile {
        use rawler::dng::writer::DngWriter;
        use rawler::dng::{CropMode, DNG_VERSION_V1_4, DngCompression, DngPhotometricConversion};
        use rawler::rawimage::{BlackLevel, RawPhotometricInterpretation, WhiteLevel};

        let mut camera = rawler::decoders::Camera::new();
        camera.make = "FocusForge Test".to_string();
        camera.model = "Synthetic Linear".to_string();
        camera.clean_make = camera.make.clone();
        camera.clean_model = camera.model.clone();
        let mut image = rawler::RawImage::new(
            camera,
            rawler::pixarray::PixU16::new_with(samples, width * 3, height),
            3,
            [1.0; 4],
            RawPhotometricInterpretation::LinearRaw,
            Some(BlackLevel::new(&black, 1, 1, 3)),
            Some(WhiteLevel::new(white)),
            false,
        );
        image.bps = 16;
        image.crop_area = Some(crop);
        image.color_matrix.insert(
            rawler::imgop::xyz::Illuminant::D65,
            vec![0.9, 0.1, 0.0, 0.05, 0.9, 0.05, 0.0, 0.2, 0.8],
        );
        let mut file = tempfile::Builder::new()
            .suffix(".dng")
            .tempfile()
            .expect("temporary DNG");
        let mut dng = DngWriter::new(file.as_file_mut(), DNG_VERSION_V1_4).expect("DNG writer");
        dng.load_base_tags(&image).expect("camera tags");
        let mut raw = dng.subframe_on_root(0);
        raw.raw_image(
            &image,
            CropMode::Best,
            DngCompression::Lossless,
            DngPhotometricConversion::Original,
            1,
        )
        .expect("lossless LinearRaw frame");
        raw.finalize().expect("raw IFD");
        dng.close().expect("DNG written");
        file
    }

    #[test]
    fn linear_binned_read_matches_the_box_average_of_the_full_develop() {
        use super::raw_dng_fixture::{DngSpec, write_dng};
        use super::{binned_read_plan, develop, develop_binned, read_binned};
        use rawler::imgop::{Dim2, Point, Rect};

        // Samples run below each channel's black, so the clip applies
        // before the average.
        let ramp = |width: usize, height: usize| -> Vec<u16> {
            (0..height)
                .flat_map(|y| (0..width * 3).map(move |i| (i / 3, y, i % 3)))
                .map(|(x, y, c)| ((x * 13 + y * 29 + c * 7) % 4000 + 50) as u16)
                .collect()
        };
        // Two tile columns, an even-origin default crop.
        let tiled = lossless_linear_dng(
            (300, 20),
            [100, 200, 300],
            [60000, 61000, 62000],
            Rect::new(Point::new(2, 4), Dim2::new(290, 12)),
            ramp(300, 20),
        );
        // An uncompressed strip, odd width and height, no crop.
        let mut strip = DngSpec::linear(3, 150, 65535, ramp(11, 7));
        (strip.width, strip.height) = (11, 7);
        let strip = write_dng(&strip, false);
        // No BlackLevel tag: the header reads one default level beside three
        // white levels, the decoded frame three zero levels.
        let mut unblacked = DngSpec::linear(3, 0, 65535, ramp(10, 6));
        (
            unblacked.width,
            unblacked.height,
            unblacked.omit_black_level,
        ) = (10, 6, true);
        let unblacked = write_dng(&unblacked, false);

        for (file, size, raw_pixels) in [
            (tiled, (145, 6), 300 * 20),
            (strip, (5, 3), 11 * 7),
            (unblacked, (5, 3), 10 * 6),
        ] {
            // The plan and the read come first, on a header no develop cached.
            let plan = binned_read_plan(file.path()).expect("a LinearRaw DNG plans a binned read");
            assert_eq!((plan.width / 2, plan.height / 2), size);
            let file_size = std::fs::metadata(file.path()).expect("DNG size").len();
            assert_eq!(plan.peak_bytes, raw_pixels * 9 + file_size);
            let read = read_binned(file.path()).expect("a LinearRaw DNG reads binned");
            assert_eq!((read.width, read.height), size);
            assert_eq!(read.samples.len(), (size.0 * size.1 * 3) as usize);
            let binned = develop_binned(file.path()).expect("a LinearRaw DNG bins");
            assert_eq!((binned.width, binned.height), size);
            let full = develop(file.path()).expect("the DNG develops");
            let expected = box_average(&full, binned.width, binned.height);
            for (at, (got, want)) in binned.samples.iter().zip(&expected).enumerate() {
                for c in 0..3 {
                    assert!(
                        (got[c] - want[c]).abs() <= 1e-6,
                        "{size:?} pixel {at} channel {c}: {} against {}",
                        got[c],
                        want[c]
                    );
                }
            }
        }
    }

    #[test]
    fn linear_binned_read_refuses_what_it_cannot_reduce() {
        use super::raw_dng_fixture::{DngSpec, write_dng};
        use super::read_binned;

        let mut one_sample = DngSpec::linear(1, 64, 65535, vec![1000; 64]);
        one_sample.model = "Synthetic Linear Gray".to_string();
        let mut mono = DngSpec::new(12, 64, 4095, [0, 1, 1, 2], vec![1000; 64]);
        mono.monochrome = true;
        let four_colour = DngSpec::new(12, 64, 4095, [0, 1, 2, 3], vec![1000; 64]);
        for (name, spec) in [
            ("one-sample LinearRaw", one_sample),
            ("monochrome", mono),
            ("four-colour CFA", four_colour),
        ] {
            let file = write_dng(&spec, false);
            let refused = read_binned(file.path());
            assert!(
                matches!(refused, Err(RawError::Unsupported { .. })),
                "{name}: {refused:?}"
            );
        }

        let truncated = write_dng(&DngSpec::linear(3, 64, 65535, vec![1000; 192]), true);
        let failed = read_binned(truncated.path());
        assert!(
            matches!(failed, Err(RawError::Decode { .. })),
            "truncated strip: {failed:?}"
        );
    }

    #[test]
    fn binned_read_plan_of_a_dng_decodes_no_pixels() {
        use super::raw_dng_fixture::{DngSpec, write_dng};
        use super::{binned_read_plan, header_reads, read_binned};

        // A truncated payload fails any pixel decode, so a plan that succeeds
        // on it read the tags alone.
        let linear = write_dng(&DngSpec::linear(3, 64, 65535, vec![1000; 192]), true);
        let bayer = write_dng(
            &DngSpec::new(12, 64, 4095, [0, 1, 1, 2], vec![1000; 64]),
            true,
        );
        for (name, file, per_pixel) in [("linear", &linear, 9), ("Bayer", &bayer, 7)] {
            let plan = binned_read_plan(file.path())
                .unwrap_or_else(|error| panic!("{name}: plan from tags: {error:?}"));
            assert_eq!((plan.width, plan.height), (8, 8), "{name}");
            let file_size = std::fs::metadata(file.path()).expect("DNG size").len();
            assert_eq!(plan.peak_bytes, 64 * per_pixel + file_size, "{name}");
            assert_eq!(header_reads::of(file.path()), 0, "{name}: no header read");
        }
        let one_sample = write_dng(&DngSpec::linear(1, 64, 65535, vec![1000; 64]), true);
        let refused = binned_read_plan(one_sample.path());
        assert!(
            matches!(refused, Err(RawError::Unsupported { .. })),
            "one-sample LinearRaw: {refused:?}"
        );

        // The read decodes the tiles once, in its own develop.
        let whole = write_dng(&DngSpec::linear(3, 64, 65535, vec![1000; 192]), false);
        read_binned(whole.path()).expect("a LinearRaw DNG reads binned");
        assert_eq!(
            header_reads::of(whole.path()),
            0,
            "read_binned: no header read"
        );
    }
}
