// SPDX-License-Identifier: GPL-3.0-only

//! 8-bit JPEG frames (greyscale or 3-component) widened to the 16-bit sample
//! range. A JPEG has no random access, so a whole frame is decoded once into
//! a bounded cache and tiles are cut from it, with the EXIF Orientation
//! applied per tile.

use std::fs::File;
use std::io::{BufRead, BufReader, Cursor, ErrorKind, Seek};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use zune_jpeg::JpegDecoder;
use zune_jpeg::zune_core::bytestream::ZCursor;
use zune_jpeg::zune_core::colorspace::ColorSpace;
use zune_jpeg::zune_core::options::DecoderOptions;

use super::frame_cache::{CacheFault, DecodedFrame, FrameCache, TileFault, check_tile};
use super::orientation::Orientation;
use super::raw::{
    DecodedStore, FrameBytes, HeldFile, RawError, RawPrecision, SCRATCH_BLOCK, StoredFrame,
    develop_threads, for_each_frame, write_blocks,
};
use super::tiff::header::exif_orientation;
use super::tiff::segment::widen_8bit;
use super::{DevelopStore, FrameDesc, FrameError, FrameReader, cache_refusal_message};
use crate::algorithm::{AlgorithmError, TileReader};
use crate::tile::{HostBudget, MemoryBound, Rect, ScratchDir, TileError};
use crate::timing::measurement_scope;

/// Default bound for decoded JPEG frames and one decode reservation.
const DEFAULT_JPEG_CACHE_BYTES: u64 = 1024 * 1024 * 1024;

/// Failures while opening or reading a JPEG frame set.
#[derive(Debug, thiserror::Error)]
pub enum JpegError {
    /// No paths were supplied for the frame set.
    #[error("no JPEG frames were supplied")]
    NoFrames,
    /// The source file could not be read.
    #[error("{}: JPEG I/O failed: {source}", path.display())]
    Io {
        /// File that could not be read.
        path: PathBuf,
        /// Underlying I/O failure.
        #[source]
        source: std::io::Error,
    },
    /// The file is not a well-formed JPEG header.
    #[error("{}: not a readable JPEG: {detail}", path.display())]
    Malformed {
        /// File that was refused.
        path: PathBuf,
        /// What is wrong with it.
        detail: &'static str,
    },
    /// The file uses a JPEG feature this reader does not decode.
    #[error("{}: unsupported JPEG {field} {found}", path.display())]
    Unsupported {
        /// File that was refused.
        path: PathBuf,
        /// Header field that holds the unsupported value.
        field: &'static str,
        /// The value found.
        found: String,
    },
    /// The decoder rejected the file.
    #[error("{}: JPEG decode failed: {detail}", path.display())]
    Decode {
        /// File that failed.
        path: PathBuf,
        /// Decoder error text.
        detail: String,
    },
    /// A frame does not share the first frame's geometry or components.
    #[error("{}: JPEG {property} {found} differs from first frame {first}", path.display())]
    FrameMismatch {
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
    #[error("JPEG frame {index} is outside the opened set ({count} frames)")]
    FrameIndex {
        /// Requested frame index.
        index: usize,
        /// Number of opened frames.
        count: usize,
    },
    /// A tile rectangle is outside the frame.
    #[error("{}: tile {requested:?} is outside frame {frame:?}", path.display())]
    OutOfBounds {
        /// Source file.
        path: PathBuf,
        /// Requested rectangle.
        requested: Rect,
        /// Upright frame dimensions.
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
    /// The cache cannot hold one decoded frame and its decode reservation.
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
    /// JPEG geometry overflows a byte count.
    #[error("{}: JPEG geometry overflows cache accounting", path.display())]
    BudgetOverflow {
        /// Source file.
        path: PathBuf,
    },
}

#[derive(Debug)]
struct JpegFrame {
    desc: FrameDesc,
    /// Width and height as stored, before the orientation turns the frame.
    stored: (u32, u32),
    orientation: Orientation,
    /// Peak bytes of one decode: the file, the 8-bit samples and the widened
    /// frame.
    required: u64,
    /// Whole-file decodes since the stack opened.
    decodes: AtomicU64,
}

/// A JPEG frame set decoded on demand into a bounded cache, or read from the
/// store [`FrameReader::develop_once`] decodes every frame into.
#[derive(Debug)]
pub struct JpegStack {
    frames: Vec<JpegFrame>,
    cache: FrameCache,
    /// What limited the cache capacity.
    cache_bound: MemoryBound,
    /// Every frame's 8-bit samples as stored, one byte per sample.
    store: OnceLock<DecodedStore>,
}

impl JpegStack {
    /// The indices of the decoded frames the cache currently retains,
    /// ascending.
    #[cfg(feature = "test-algorithms")]
    pub fn resident_frames(&self) -> Vec<usize> {
        self.cache.resident()
    }

    /// Opens one or more JPEG files, reading their headers only.
    pub fn open_files(paths: &[PathBuf]) -> Result<Self, JpegError> {
        Self::open_files_with_budget(paths, DEFAULT_JPEG_CACHE_BYTES)
    }

    /// Opens one or more JPEG files with a fixed byte limit on decoded-frame
    /// retention.
    pub fn open_files_with_budget(paths: &[PathBuf], cache_bytes: u64) -> Result<Self, JpegError> {
        Self::open_files_bounded(paths, cache_bytes, MemoryBound::Limit { divisor: 1 })
    }

    /// Opens one or more JPEG files; `cache_bound` says what limited
    /// `cache_bytes`, for the refusal text.
    pub fn open_files_bounded(
        paths: &[PathBuf],
        cache_bytes: u64,
        cache_bound: MemoryBound,
    ) -> Result<Self, JpegError> {
        if paths.is_empty() {
            return Err(JpegError::NoFrames);
        }
        let mut frames: Vec<JpegFrame> = Vec::with_capacity(paths.len());
        for path in paths {
            let frame = open_frame(path)?;
            if let Some(first) = frames.first() {
                let (first_desc, desc) = (&first.desc, &frame.desc);
                let mismatch = |property, first: String, found: String| {
                    Err(JpegError::FrameMismatch {
                        path: path.clone(),
                        property,
                        first,
                        found,
                    })
                };
                if (desc.width, desc.height) != (first_desc.width, first_desc.height) {
                    return mismatch(
                        "dimensions",
                        format!("{}x{}", first_desc.width, first_desc.height),
                        format!("{}x{}", desc.width, desc.height),
                    );
                }
                if desc.samples_per_pixel != first_desc.samples_per_pixel {
                    return mismatch(
                        "components",
                        first_desc.samples_per_pixel.to_string(),
                        desc.samples_per_pixel.to_string(),
                    );
                }
            }
            frames.push(frame);
        }
        Ok(Self {
            frames,
            cache: FrameCache::new(cache_bytes),
            cache_bound,
            store: OnceLock::new(),
        })
    }
}

impl FrameReader for JpegStack {
    fn len(&self) -> usize {
        self.frames.len()
    }

    fn dimensions(&self) -> (u32, u32) {
        let desc = &self.frames[0].desc;
        (desc.width, desc.height)
    }

    fn frame(&self, index: usize) -> &FrameDesc {
        &self.frames[index].desc
    }

    fn develop_counts(&self) -> Option<Vec<u64>> {
        Some(
            self.frames
                .iter()
                .map(|frame| frame.decodes.load(Ordering::Relaxed))
                .collect(),
        )
    }

    fn develop_scratch_bytes(&self) -> Result<u64, AlgorithmError> {
        Ok(self.store_bytes().map_err(FrameError::from)?)
    }

    fn develop_store(
        &self,
        budget: HostBudget,
        workers: usize,
        tile_share: u64,
    ) -> Result<Option<DevelopStore>, AlgorithmError> {
        let required = self.largest_reservation().required;
        let threads = develop_threads(workers, budget.bytes(), required, self.frames.len());
        let frames = self.store_bytes().map_err(FrameError::from)?;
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

    /// Decodes every frame once, in parallel, into `store`: scratch files in
    /// a directory under `scratch_root` that lives as long as this reader, or
    /// buffers owned by it. At most `workers` decodes overlap, and no more
    /// than `budget` holds decode reservations for. `developed` gains one as
    /// each frame lands in its store. The frames are published together, and
    /// a reader that already has a store keeps it.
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
        let largest = self.largest_reservation();
        let budget_bytes = budget.bytes();
        if budget_bytes < largest.required {
            return Err(FrameError::from(JpegError::CacheTooSmall {
                path: largest.desc.path.clone(),
                bound: budget_bytes,
                required: largest.required,
                bounded_by: budget.memory_bound(),
            })
            .into());
        }
        let threads = develop_threads(workers, budget_bytes, largest.required, self.frames.len());
        let dir = match store {
            DevelopStore::Memory => None,
            DevelopStore::ScratchFile => Some(
                ScratchDir::create_in(scratch_root)
                    .map_err(|error| FrameError::from(scratch_error(scratch_root, error)))?,
            ),
        };
        let dir_path = dir.as_ref().map(ScratchDir::path);
        let slots: Vec<OnceLock<StoredFrame>> =
            self.frames.iter().map(|_| OnceLock::new()).collect();
        for_each_frame(slots.len(), threads, cancelled, |index| {
            let stored = self
                .store_frame(index, dir_path)
                .map_err(FrameError::from)?;
            slots[index]
                .set(stored)
                .expect("each frame is taken by one worker");
            developed.fetch_add(1, Ordering::Relaxed);
            Ok(())
        })?;
        let frames = slots
            .into_iter()
            .map(|slot| {
                slot.into_inner()
                    .expect("a pass that succeeded stored every frame")
            })
            .collect();
        let _ = self.store.set(DecodedStore { frames, _dir: dir });
        Ok(threads)
    }
}

impl TileReader for JpegStack {
    fn read_plain(&self, frame: usize, rect: Rect, out: &mut [u16]) -> Result<(), AlgorithmError> {
        Ok(self.read_tile(frame, rect, out).map_err(FrameError::from)?)
    }
}

impl JpegStack {
    fn read_tile(&self, index: usize, rect: Rect, out: &mut [u16]) -> Result<(), JpegError> {
        let frame = self.frames.get(index).ok_or(JpegError::FrameIndex {
            index,
            count: self.frames.len(),
        })?;
        let path = &frame.desc.path;
        let spp = frame.desc.samples_per_pixel as usize;
        let tile_fault = |fault| tile_error(path, fault);
        check_tile(rect, (frame.desc.width, frame.desc.height), spp, out.len())
            .map_err(tile_fault)?;
        if let Some(store) = self.store.get() {
            return read_stored(frame, &store.frames[index], rect, out);
        }
        let decoded = self
            .cache
            .get_or_decode(index, frame.required, || decode(frame))
            .map_err(|fault| match fault {
                CacheFault::Decode(error) => error,
                CacheFault::TooSmall { bound, required } => JpegError::CacheTooSmall {
                    path: path.clone(),
                    bound,
                    required,
                    bounded_by: self.cache_bound,
                },
                CacheFault::Overflow => JpegError::BudgetOverflow { path: path.clone() },
            })?;
        if frame.orientation == Orientation::Upright {
            return decoded.copy_tile(rect, out).map_err(tile_fault);
        }
        let whole = Rect::new(0, 0, decoded.width, decoded.height);
        frame
            .orientation
            .fill_upright(&decoded.samples, whole, rect, frame.stored, spp, out);
        Ok(())
    }
}

impl JpegStack {
    /// The frame with the largest decode reservation.
    fn largest_reservation(&self) -> &JpegFrame {
        self.frames
            .iter()
            .max_by_key(|frame| frame.required)
            .expect("a JPEG stack holds at least one frame")
    }

    /// Bytes every frame's 8-bit samples occupy in the store.
    fn store_bytes(&self) -> Result<u64, JpegError> {
        self.frames.iter().try_fold(0u64, |total, frame| {
            let (width, height) = frame.stored;
            u64::from(width)
                .checked_mul(u64::from(height))
                .and_then(|pixels| pixels.checked_mul(u64::from(frame.desc.samples_per_pixel)))
                .and_then(|bytes| total.checked_add(bytes))
                .ok_or_else(|| JpegError::BudgetOverflow {
                    path: frame.desc.path.clone(),
                })
        })
    }

    /// Decodes frame `index` and writes its samples to `<dir>/<index>.u8`,
    /// or to an owned buffer when `dir` is `None`.
    fn store_frame(&self, index: usize, dir: Option<&Path>) -> Result<StoredFrame, JpegError> {
        let frame = &self.frames[index];
        let samples = decode_samples(frame)?;
        let spp = frame.desc.samples_per_pixel as usize;
        let (width, height) = (frame.stored.0 as usize, frame.stored.1 as usize);
        let bytes = match dir {
            Some(dir) => {
                let path = dir.join(format!("{index}.u8"));
                let fault = |source| JpegError::Io {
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
                write_blocks(&mut file, &samples, width, spp).map_err(fault)?;
                FrameBytes::File {
                    file: HeldFile::hold(file),
                    path,
                }
            }
            None => {
                let mut buffer = Vec::with_capacity(samples.len());
                write_blocks(&mut buffer, &samples, width, spp)
                    .expect("writing to a vector cannot fail");
                FrameBytes::Memory(buffer.into_boxed_slice())
            }
        };
        Ok(StoredFrame {
            bytes,
            precision: RawPrecision::default(),
            pixel_bytes: spp,
            width,
            height,
            means: [0.0; 3],
            monochrome: false,
        })
    }
}

/// Reads `rect` of `frame`, upright, from its `stored` samples into `out`,
/// widened as a decode widens them.
fn read_stored(
    frame: &JpegFrame,
    stored: &StoredFrame,
    rect: Rect,
    out: &mut [u16],
) -> Result<(), JpegError> {
    let spp = frame.desc.samples_per_pixel as usize;
    let read_fault = |error| match error {
        RawError::Scratch { path, source } => JpegError::Io { path, source },
        other => JpegError::Io {
            path: frame.desc.path.clone(),
            source: std::io::Error::other(other),
        },
    };
    if frame.orientation == Orientation::Upright {
        let line = rect.width as usize * spp;
        return stored
            .read_runs(rect, |row, column, bytes| {
                let start = row * line + column * spp;
                for (sample, &code) in out[start..start + bytes.len()].iter_mut().zip(bytes) {
                    *sample = widen_8bit(code);
                }
            })
            .map_err(read_fault);
    }
    let source = frame
        .orientation
        .stored_rect(rect, frame.stored.0, frame.stored.1);
    let mut widened = [0u16; SCRATCH_BLOCK * 3];
    stored
        .read_runs(source, |row, column, bytes| {
            let run = &mut widened[..bytes.len()];
            for (sample, &code) in run.iter_mut().zip(bytes) {
                *sample = widen_8bit(code);
            }
            let run_rect = Rect::new(
                source.x + column as u32,
                source.y + row as u32,
                (bytes.len() / spp) as u32,
                1,
            );
            frame
                .orientation
                .fill_upright(run, run_rect, rect, frame.stored, spp, out);
        })
        .map_err(read_fault)
}

/// A scratch directory `root` could not hold, as a JPEG I/O failure.
fn scratch_error(root: &Path, error: TileError) -> JpegError {
    match error {
        TileError::Scratch { path, source } => JpegError::Io { path, source },
        other => JpegError::Io {
            path: root.to_path_buf(),
            source: std::io::Error::other(other),
        },
    }
}

fn tile_error(path: &Path, fault: TileFault) -> JpegError {
    match fault {
        TileFault::OutOfBounds { requested, frame } => JpegError::OutOfBounds {
            path: path.to_path_buf(),
            requested,
            frame,
        },
        TileFault::BufferSize { expected, got } => JpegError::BufferSize {
            path: path.to_path_buf(),
            expected,
            got,
        },
    }
}

/// The header facts the reader needs, read without decoding the scan.
struct Header {
    width: u32,
    height: u32,
    components: u8,
    orientation: Orientation,
    /// The first APP1 `Exif` segment's TIFF-structured payload.
    exif: Option<Vec<u8>>,
    file_size: u64,
}

fn open_frame(path: &Path) -> Result<JpegFrame, JpegError> {
    let header = read_header(path)?;
    let components = u64::from(header.components);
    let stored_samples = u64::from(header.width) * u64::from(header.height) * components;
    let required = stored_samples
        .checked_mul(3)
        .and_then(|decode_and_widen| decode_and_widen.checked_add(header.file_size))
        .ok_or_else(|| JpegError::BudgetOverflow {
            path: path.to_path_buf(),
        })?;
    let (width, height) = header.orientation.upright_dims(header.width, header.height);
    let layout_signature = vec![
        "JPEG".to_string(),
        format!("{width}x{height}"),
        "bits=8".to_string(),
        format!("samples={}", header.components),
    ];
    Ok(JpegFrame {
        desc: FrameDesc {
            path: path.to_path_buf(),
            file_size: header.file_size,
            image_description: None,
            orientation: header.orientation.exif(),
            width,
            height,
            samples_per_pixel: u32::from(header.components),
            strip_offsets: Vec::new(),
            strip_byte_counts: Vec::new(),
            raw_identity: None,
            layout_label: "JPEG".to_string(),
            layout_signature,
        },
        stored: (header.width, header.height),
        orientation: header.orientation,
        required,
        decodes: AtomicU64::new(0),
    })
}

fn read_header(path: &Path) -> Result<Header, JpegError> {
    let io_error = |source| JpegError::Io {
        path: path.to_path_buf(),
        source,
    };
    let file = File::open(path).map_err(io_error)?;
    let file_size = file.metadata().map_err(io_error)?.len();
    parse_header(BufReader::new(file), file_size, path)
}

/// The header of the JPEG stream `reader`, `file_size` bytes long; errors name
/// `path`.
fn parse_header<R: BufRead + Seek>(
    mut reader: R,
    file_size: u64,
    path: &Path,
) -> Result<Header, JpegError> {
    let io_error = |source| JpegError::Io {
        path: path.to_path_buf(),
        source,
    };
    let malformed = |detail| JpegError::Malformed {
        path: path.to_path_buf(),
        detail,
    };
    let unsupported = |field, found: String| JpegError::Unsupported {
        path: path.to_path_buf(),
        field,
        found,
    };
    let read = |reader: &mut R, buffer: &mut [u8]| {
        reader.read_exact(buffer).map_err(|source| {
            if source.kind() == ErrorKind::UnexpectedEof {
                malformed("the header ends early")
            } else {
                io_error(source)
            }
        })
    };

    let mut start = [0; 2];
    read(&mut reader, &mut start)?;
    if start != [0xff, 0xd8] {
        return Err(malformed("no start-of-image marker"));
    }
    let mut frame_header = None;
    let mut exif = None;
    loop {
        let mut byte = [0];
        read(&mut reader, &mut byte)?;
        if byte[0] != 0xff {
            return Err(malformed("expected a marker"));
        }
        while byte[0] == 0xff {
            read(&mut reader, &mut byte)?;
        }
        let marker = byte[0];
        match marker {
            0x00 => return Err(malformed("stuffed byte outside scan data")),
            0x01 | 0xd0..=0xd8 => continue,
            0xd9 | 0xda => break,
            _ => {}
        }
        let mut length = [0; 2];
        read(&mut reader, &mut length)?;
        let payload_len = usize::from(u16::from_be_bytes(length))
            .checked_sub(2)
            .ok_or_else(|| malformed("segment length below 2"))?;
        let is_frame_header =
            matches!(marker, 0xc0..=0xcf) && ![0xc4, 0xc8, 0xcc].contains(&marker);
        let is_exif_candidate = marker == 0xe1 && exif.is_none() && payload_len >= 6;
        if !(is_frame_header && frame_header.is_none() || is_exif_candidate) {
            reader.seek_relative(payload_len as i64).map_err(io_error)?;
            continue;
        }
        let mut payload = vec![0; payload_len];
        read(&mut reader, &mut payload)?;
        if is_exif_candidate {
            if let Some(blob) = payload.strip_prefix(b"Exif\0\0") {
                exif = Some(blob.to_vec());
            }
        } else {
            frame_header = Some((marker, payload));
        }
    }
    let (marker, payload) =
        frame_header.ok_or_else(|| malformed("no frame header before the scan"))?;
    if payload.len() < 6 {
        return Err(malformed("frame header is too short"));
    }
    if !matches!(marker, 0xc0..=0xc2) {
        return Err(unsupported(
            "coding process",
            format!("SOF{}", marker - 0xc0),
        ));
    }
    let (precision, components) = (payload[0], payload[5]);
    if precision != 8 {
        return Err(unsupported("sample precision", precision.to_string()));
    }
    if !matches!(components, 1 | 3) {
        return Err(unsupported("components", components.to_string()));
    }
    let height = u32::from(u16::from_be_bytes([payload[1], payload[2]]));
    let width = u32::from(u16::from_be_bytes([payload[3], payload[4]]));
    if width == 0 || height == 0 {
        return Err(unsupported("dimensions", format!("{width}x{height}")));
    }
    let orientation = exif
        .as_deref()
        .and_then(exif_orientation)
        .map_or(Orientation::Upright, Orientation::from_exif);
    Ok(Header {
        width,
        height,
        components,
        orientation,
        exif,
        file_size,
    })
}

/// The TIFF-structured payload of a JPEG's first APP1 `Exif` segment, read
/// from the header without decoding the scan; `None` when the file has none.
pub(crate) fn read_exif(path: &Path) -> Result<Option<Vec<u8>>, JpegError> {
    read_header(path).map(|header| header.exif)
}

/// [`read_exif`] over a JPEG held in memory, such as a RAW frame's preview;
/// errors name `path`.
pub(crate) fn read_exif_bytes(bytes: &[u8], path: &Path) -> Result<Option<Vec<u8>>, JpegError> {
    parse_header(Cursor::new(bytes), bytes.len() as u64, path).map(|header| header.exif)
}

fn decode(frame: &JpegFrame) -> Result<DecodedFrame, JpegError> {
    let (width, height) = frame.stored;
    Ok(DecodedFrame {
        width,
        height,
        samples_per_pixel: frame.desc.samples_per_pixel as usize,
        samples: decode_samples(frame)?.into_iter().map(widen_8bit).collect(),
    })
}

/// `frame`'s 8-bit samples as stored, row-major and interleaved; counted in
/// the frame's decodes.
fn decode_samples(frame: &JpegFrame) -> Result<Vec<u8>, JpegError> {
    let _scope = measurement_scope("jpeg_decode");
    frame.decodes.fetch_add(1, Ordering::Relaxed);
    let path = &frame.desc.path;
    let decode_error = |detail: String| JpegError::Decode {
        path: path.clone(),
        detail,
    };
    let bytes = std::fs::read(path).map_err(|source| JpegError::Io {
        path: path.clone(),
        source,
    })?;
    let components = frame.desc.samples_per_pixel as usize;
    let colorspace = if components == 1 {
        ColorSpace::Luma
    } else {
        ColorSpace::RGB
    };
    // Strict mode refuses a truncated scan instead of padding it with grey;
    // the cache bound, not the decoder's default size limit, caps the frame.
    let options = DecoderOptions::default()
        .jpeg_set_out_colorspace(colorspace)
        .set_strict_mode(true)
        .set_max_width(usize::from(u16::MAX))
        .set_max_height(usize::from(u16::MAX));
    let mut decoder = JpegDecoder::new_with_options(ZCursor::new(&bytes), options);
    let pixels = decoder
        .decode()
        .map_err(|error| decode_error(error.to_string()))?;
    let (width, height) = frame.stored;
    let info = decoder.info().expect("headers are decoded after decode");
    if (u32::from(info.width), u32::from(info.height)) != (width, height)
        || pixels.len() != width as usize * height as usize * components
    {
        return Err(decode_error(
            "decoded geometry differs from the file header".to_string(),
        ));
    }
    Ok(pixels)
}
